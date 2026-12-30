//! Runs build commands where they can't do damage: as an unprivileged user, without network, and
//! with a filesystem where only the build's own directories are writable.
//!
//! The command gets a new `/` made of read-only binds from the *build root* (the system that
//! provides the compiler), plus a private `/dev`, `/proc` and `/tmp`. Your home directory isn't in
//! there at all. It works both as root and, through a user namespace, as a normal user.

use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::null;

use libc::{c_int, c_ulong};

use crate::error::{Error, IoContext, Result};

/// Uid and gid.
pub type User = (u32, u32);

pub struct Sandbox<'a> {
    /// The system the command sees as `/`.
    pub buildroot: &'a Path,
    /// An empty directory to assemble the new root on. Nothing is written to it.
    pub mountpoint: &'a Path,
    /// Who to become when running as root.
    pub user: Option<User>,
    /// Directories and files to show inside.
    pub binds: Vec<Bind>,
    /// Working directory, as seen inside.
    pub cwd: PathBuf,
}

pub struct Bind {
    pub from: PathBuf,
    /// Absolute path inside the sandbox.
    pub to: PathBuf,
    pub writable: bool,
}

/// What a build may see of the build root. Not `home`, `root`, `run` or `var`.
const VISIBLE: [&str; 8] = ["usr", "bin", "sbin", "lib", "lib32", "lib64", "etc", "opt"];
const DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

impl Sandbox<'_> {
    /// Makes `command` run inside the sandbox once it's spawned.
    pub fn apply(&self, command: &mut Command) -> Result<()> {
        let plan = self.plan()?;
        // SAFETY: the closure runs between fork and exec, where only async-signal-safe calls are
        // allowed. `Plan::enter` makes raw system calls on data that was prepared in advance; it
        // doesn't allocate or take locks.
        unsafe { command.pre_exec(move || plan.enter()) };
        Ok(())
    }

    /// Works out every mount ahead of time.
    fn plan(&self) -> Result<Plan> {
        let mut steps = Vec::new();
        let inside = |path: &Path| -> Result<CString> {
            let relative = path.strip_prefix("/").unwrap_or(path);
            cstring(self.mountpoint.join(relative))
        };
        let dir = |path: &str| Ok::<_, Error>(Step::Dir(inside(path.as_ref())?));

        for name in VISIBLE {
            let from = self.buildroot.join(name);
            let Ok(meta) = fs::symlink_metadata(&from) else {
                continue;
            };
            let to = inside(name.as_ref())?;
            if meta.is_symlink() {
                let target = fs::read_link(&from).at("reading link", &from)?;
                steps.push(Step::Symlink(cstring(target)?, to));
            } else if meta.is_dir() {
                steps.push(Step::Dir(to.clone()));
                steps.push(Step::Bind(cstring(from)?, to.clone()));
                steps.push(Step::ReadOnly(to));
            }
        }

        for path in ["proc", "run", "var", "dev", "dev/pts", "dev/shm"] {
            steps.push(dir(path)?);
        }
        steps.push(Step::Symlink(c"/tmp".into(), inside("var/tmp".as_ref())?));
        for name in DEVICES {
            let to = inside(&Path::new("dev").join(name))?;
            steps.push(Step::File(to.clone()));
            steps.push(Step::Bind(cstring(Path::new("/dev").join(name))?, to));
        }
        for (target, name) in [
            (c"/proc/self/fd", "dev/fd"),
            (c"/proc/self/fd/0", "dev/stdin"),
            (c"/proc/self/fd/1", "dev/stdout"),
            (c"/proc/self/fd/2", "dev/stderr"),
            (c"pts/ptmx", "dev/ptmx"),
        ] {
            steps.push(Step::Symlink(target.into(), inside(name.as_ref())?));
        }
        steps.push(Step::Pts(inside("dev/pts".as_ref())?));
        steps.push(Step::Shm(inside("dev/shm".as_ref())?));

        for bind in &self.binds {
            let parents: Vec<&Path> = bind.to.ancestors().skip(1).collect();
            for parent in parents.into_iter().rev().filter(|p| p.parent().is_some()) {
                steps.push(Step::Dir(inside(parent)?));
            }
            let to = inside(&bind.to)?;
            steps.push(if bind.from.is_dir() {
                Step::Dir(to.clone())
            } else {
                Step::File(to.clone())
            });
            steps.push(Step::Bind(cstring(&bind.from)?, to.clone()));
            if !bind.writable {
                steps.push(Step::ReadOnly(to));
            }
        }

        let (uid, gid) = (rustix::process::geteuid(), rustix::process::getegid());
        let as_root = uid.is_root();
        if as_root && self.user.is_none_or(|(uid, _)| uid == 0) {
            return Err(Error::other("refusing to run a build as root"));
        }
        Ok(Plan {
            steps,
            root: cstring(self.mountpoint)?,
            proc: inside("proc".as_ref())?,
            cwd: cstring(&self.cwd)?,
            user: self.user.filter(|_| as_root),
            // A normal user first needs a namespace to be in charge of. It maps only themself.
            id_maps: (!as_root).then(|| {
                let map = |id: u32| format!("{id} {id} 1").into_bytes();
                (map(uid.as_raw()), map(gid.as_raw()))
            }),
        })
    }
}

/// Everything the child needs between fork and exec. No allocation after this point.
struct Plan {
    steps: Vec<Step>,
    root: CString,
    proc: CString,
    cwd: CString,
    user: Option<User>,
    id_maps: Option<(Vec<u8>, Vec<u8>)>,
}

enum Step {
    Dir(CString),
    File(CString),
    /// Target, then where the link goes.
    Symlink(CString, CString),
    Bind(CString, CString),
    ReadOnly(CString),
    Pts(CString),
    Shm(CString),
}

impl Plan {
    /// Runs in the child. On success it returns, and the command is executed.
    fn enter(&self) -> io::Result<()> {
        let mut namespaces = libc::CLONE_NEWNS
            | libc::CLONE_NEWPID
            | libc::CLONE_NEWNET
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWUTS;
        if self.id_maps.is_some() {
            namespaces |= libc::CLONE_NEWUSER;
        }
        // SAFETY (here and below): plain system calls on valid, NUL-terminated strings.
        step("creating namespaces", unsafe { libc::unshare(namespaces) })?;
        if let Some((uids, gids)) = &self.id_maps {
            write_file(c"/proc/self/setgroups", b"deny")?;
            write_file(c"/proc/self/uid_map", uids)?;
            write_file(c"/proc/self/gid_map", gids)?;
        }

        // Nothing mounted from here on is visible outside.
        let private = libc::MS_REC | libc::MS_PRIVATE;
        mount("making mounts private", None, c"/", None, private, None)?;
        let nosuid = libc::MS_NOSUID | libc::MS_NODEV;
        let mode = Some(c"mode=0755");
        mount(
            "mounting the new root",
            None,
            &self.root,
            Some(c"tmpfs"),
            nosuid,
            mode,
        )?;
        for s in &self.steps {
            s.run()?;
        }
        loopback_up();

        // Only children of this process are in the new PID namespace, so fork once more. This
        // process stays behind to pass on the exit code.
        match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error()),
            0 => {}
            child => wait_for(child),
        }

        self.mount_proc()?;
        self.switch_root()?;
        let read_only = libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY | nosuid;
        mount("locking the new root", None, c"/", None, read_only, None)?;

        if let Some((uid, gid)) = self.user {
            step("dropping groups", unsafe { libc::setgroups(0, null()) })?;
            step("switching group", unsafe { libc::setresgid(gid, gid, gid) })?;
            step("switching user", unsafe { libc::setresuid(uid, uid, uid) })?;
        }
        unsafe {
            // No setuid program can give privileges back, and nothing outlives pacdog.
            step(
                "setting no_new_privs",
                libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0),
            )?;
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            libc::umask(0o022);
            step(
                "entering the build directory",
                libc::chdir(self.cwd.as_ptr()),
            )
        }
    }

    fn mount_proc(&self) -> io::Result<()> {
        let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        let fresh = mount("", Some(c"proc"), &self.proc, Some(c"proc"), flags, None);
        // Not allowed inside some containers. The outer /proc is better than none.
        fresh.or_else(|_| {
            let bind = libc::MS_BIND | libc::MS_REC;
            mount(
                "mounting /proc",
                Some(c"/proc"),
                &self.proc,
                None,
                bind,
                None,
            )
        })
    }

    fn switch_root(&self) -> io::Result<()> {
        unsafe {
            step("entering the new root", libc::chdir(self.root.as_ptr()))?;
            // Stacks the old root on top of the new one, then drops it.
            if libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) == 0 {
                step(
                    "dropping the old root",
                    libc::umount2(c".".as_ptr(), libc::MNT_DETACH),
                )?;
            } else {
                // Not possible in some chroots. The build has no privileges to get back out.
                step("changing root", libc::chroot(c".".as_ptr()))?;
            }
            step("entering the new root", libc::chdir(c"/".as_ptr()))
        }
    }
}

impl Step {
    fn run(&self) -> io::Result<()> {
        match self {
            Step::Dir(path) => {
                let made = unsafe { libc::mkdir(path.as_ptr(), 0o755) };
                if made == -1 && errno() == libc::EEXIST {
                    return Ok(());
                }
                step("creating a directory", made)
            }
            Step::File(path) => unsafe {
                let flags = libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC;
                let fd = libc::open(path.as_ptr(), flags, 0o644);
                step("creating a file", fd)?;
                libc::close(fd);
                Ok(())
            },
            Step::Symlink(target, path) => step("creating a symlink", unsafe {
                libc::symlink(target.as_ptr(), path.as_ptr())
            }),
            Step::Bind(from, to) => {
                let flags = libc::MS_BIND | libc::MS_REC;
                mount("binding a directory", Some(from), to, None, flags, None)
            }
            Step::ReadOnly(path) => read_only(path),
            Step::Pts(path) => {
                let options = Some(c"newinstance,ptmxmode=0666,mode=0620");
                let flags = libc::MS_NOSUID | libc::MS_NOEXEC;
                mount(
                    "mounting /dev/pts",
                    Some(c"devpts"),
                    path,
                    Some(c"devpts"),
                    flags,
                    options,
                )
            }
            Step::Shm(path) => {
                let flags = libc::MS_NOSUID | libc::MS_NODEV;
                let mode = Some(c"mode=1777");
                mount(
                    "mounting /dev/shm",
                    Some(c"tmpfs"),
                    path,
                    Some(c"tmpfs"),
                    flags,
                    mode,
                )
            }
        }
    }
}

/// Makes a bind mount and everything under it read-only. Unlike a remount, this keeps the flags
/// the mounts already had, which a normal user isn't allowed to clear.
fn read_only(path: &CStr) -> io::Result<()> {
    #[repr(C)]
    struct MountAttr {
        set: u64,
        clear: u64,
        propagation: u64,
        userns_fd: u64,
    }
    const RDONLY: u64 = 0x1;
    const NOSUID: u64 = 0x2;
    const NODEV: u64 = 0x4;
    const AT_RECURSIVE: c_int = 0x8000;
    let attr = MountAttr {
        set: RDONLY | NOSUID | NODEV,
        clear: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: `attr` matches the kernel's struct mount_attr, and its size is passed along.
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            path.as_ptr(),
            AT_RECURSIVE,
            &attr as *const MountAttr,
            size_of::<MountAttr>(),
        )
    };
    step("making a mount read-only", result as c_int)
}

fn mount(
    what: &'static str,
    source: Option<&CStr>,
    target: &CStr,
    kind: Option<&CStr>,
    flags: c_ulong,
    data: Option<&CStr>,
) -> io::Result<()> {
    let ptr = |s: Option<&CStr>| s.map_or(null(), CStr::as_ptr);
    // SAFETY: every pointer is either null or a valid C string.
    let result = unsafe {
        libc::mount(
            ptr(source),
            target.as_ptr(),
            ptr(kind),
            flags,
            ptr(data).cast(),
        )
    };
    step(what, result)
}

/// Turns a system call's result into an `io::Result`. The parent only gets to see the errno, so
/// say what went wrong on stderr, which ends up in the build log.
fn step(what: &'static str, result: c_int) -> io::Result<()> {
    if result != -1 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !what.is_empty() {
        for part in ["pacdog sandbox: ", what, " failed\n"] {
            // SAFETY: writes a valid buffer to a file descriptor.
            unsafe { libc::write(2, part.as_ptr().cast(), part.len()) };
        }
    }
    Err(error)
}

fn errno() -> c_int {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn write_file(path: &CStr, data: &[u8]) -> io::Result<()> {
    // SAFETY: valid path and buffer, and the descriptor is closed again.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        step("mapping the user", fd)?;
        let written = libc::write(fd, data.as_ptr().cast(), data.len());
        let result = step("mapping the user", if written < 0 { -1 } else { 0 });
        libc::close(fd);
        result
    }
}

/// Some test suites talk to 127.0.0.1. If this fails, those tests will say so.
fn loopback_up() {
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        flags: i16,
        padding: [u8; 22],
    }
    let mut request = IfReq {
        name: *b"lo\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        flags: libc::IFF_UP as i16,
        padding: [0; 22],
    };
    // SAFETY: `IfReq` has the size and layout of the kernel's struct ifreq.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd != -1 {
            libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &mut request as *mut IfReq);
            libc::close(fd);
        }
    }
}

/// Waits for the sandboxed process and exits the way it did.
fn wait_for(child: libc::pid_t) -> ! {
    // SAFETY: plain system calls. `_exit` skips cleanup that belongs to the parent process.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
        // The parent waits for the exec to close this pipe, so don't hold on to it. The database
        // lock shouldn't be held from here either.
        libc::syscall(libc::SYS_close_range, 3, u32::MAX, 0);
        let mut status = 0;
        while libc::waitpid(child, &mut status, 0) == -1 {
            if errno() != libc::EINTR {
                libc::_exit(1);
            }
        }
        if libc::WIFSIGNALED(status) {
            libc::_exit(128 + libc::WTERMSIG(status));
        }
        libc::_exit(libc::WEXITSTATUS(status))
    }
}

fn cstring(path: impl AsRef<OsStr>) -> Result<CString> {
    CString::new(path.as_ref().as_bytes())
        .map_err(|_| Error::other("a path in the sandbox contains a NUL byte"))
}
