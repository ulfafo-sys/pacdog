//! Commands that run after a transaction, when files they care about have changed.
//!
//! `ldconfig` is built in. Others are files in `/etc/pacdog/hooks/`, such as `info.toml`:
//!
//! ```toml
//! description = "Updating the info index"
//! paths       = ["usr/share/info/*"]
//! command     = ["/usr/bin/bash", "-c", "cd /usr/share/info && ..."]
//! ```

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::ptr::null;

use serde::Deserialize;

use crate::error::{Error, IoContext, Result};
use crate::event::{Event, Events};
use crate::glob;
use crate::root::Root;
use crate::types::RelPath;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hook {
    description: String,
    /// Glob patterns. The hook runs if any changed path matches any of them.
    paths: Vec<String>,
    /// The program, by absolute path, and its arguments.
    command: Vec<String>,
}

/// Runs every hook that matches one of the changed paths. The files are already in place at this
/// point, so a hook that fails is a warning, not an error.
pub fn run(root: &Root, touched: &BTreeSet<RelPath>, events: &mut Events) {
    if touched.is_empty() {
        return;
    }
    let mut hooks = vec![Hook {
        description: "Updating the library cache".into(),
        paths: vec!["usr/lib/**.so*".into(), "etc/ld.so.conf*".into()],
        command: vec!["/usr/sbin/ldconfig".into()],
    }];
    match load(root) {
        Ok(more) => hooks.extend(more),
        Err(e) => events(Event::Warning(format!("skipping hooks: {e}"))),
    }
    for hook in hooks {
        let matches = |path| hook.paths.iter().any(|p| glob::matches(p, path));
        let Some(program) = hook.command.first() else {
            continue;
        };
        // While a system is being put together, the programs hooks need aren't there yet.
        let installed = RelPath::new(program.trim_start_matches('/'))
            .ok()
            .and_then(|p| root.resolve(&p).ok())
            .is_some_and(|p| root.path(&p).symlink_metadata().is_ok());
        if !installed || !touched.iter().any(matches) {
            continue;
        }
        events(Event::Hook {
            description: &hook.description,
        });
        if let Err(why) = run_in_root(root, &hook.command) {
            events(Event::Warning(format!(
                "{} failed: {why}",
                hook.description
            )));
        }
    }
}

fn load(root: &Root) -> Result<Vec<Hook>> {
    let dir = root.hooks();
    let entries = match fs::read_dir(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.at("reading", &dir)?,
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(entry.at("reading", &dir)?.path());
    }
    paths.retain(|p| p.extension().is_some_and(|e| e == "toml"));
    paths.sort();
    let mut hooks = Vec::new();
    for path in paths {
        let text = fs::read_to_string(&path).at("reading", &path)?;
        let hook: Hook = toml::from_str(&text).map_err(|e| Error::invalid(&path, e))?;
        if !hook.command.first().is_some_and(|c| c.starts_with('/')) {
            let msg = "the command has to start with an absolute path";
            return Err(Error::invalid(&path, msg));
        }
        hooks.push(hook);
    }
    Ok(hooks)
}

/// Runs a command inside the managed root, as its root user. When pacdog runs as a normal user on
/// a root of their own, that's the root of a user namespace.
///
/// A root that isn't running has an empty `/proc` and `/dev`, which many programs need, so the
/// command sees the ones from outside. Nobody else sees them there.
fn run_in_root(root: &Root, command: &[String]) -> Result<(), String> {
    let mut child = Command::new(&command[0]);
    child.args(&command[1..]);
    child.env_clear().env("PATH", "/usr/bin:/usr/sbin");
    child.env("LC_ALL", "C.UTF-8").current_dir("/");
    child.stdin(Stdio::null());

    let cstring = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|e| e.to_string());
    let base = cstring(root.base())?;
    let shared = [
        (c"/proc", cstring(&root.base().join("proc"))?),
        (c"/dev", cstring(&root.base().join("dev"))?),
    ];
    let is_system = root.is_system();
    let (uid, gid) = (rustix::process::geteuid(), rustix::process::getegid());
    let uid_map = format!("0 {} 1", uid.as_raw());
    let gid_map = format!("0 {} 1", gid.as_raw());
    // SAFETY: between fork and exec, this makes only plain system calls on prepared data.
    unsafe {
        child.pre_exec(move || {
            let check = |r: libc::c_int| match r {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            };
            let mut own_mounts = false;
            if !uid.is_root() {
                check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))?;
                own_mounts = true;
                for (file, data) in [
                    (c"/proc/self/setgroups", "deny"),
                    (c"/proc/self/uid_map", &uid_map),
                    (c"/proc/self/gid_map", &gid_map),
                ] {
                    let fd = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    check(fd)?;
                    check(libc::write(fd, data.as_ptr().cast(), data.len()) as libc::c_int)?;
                    libc::close(fd);
                }
            }
            if !is_system {
                // Where this isn't allowed, such as in some containers, go on without.
                own_mounts = own_mounts || libc::unshare(libc::CLONE_NEWNS) == 0;
                let private = libc::MS_REC | libc::MS_PRIVATE;
                if own_mounts && libc::mount(null(), c"/".as_ptr(), null(), private, null()) == 0 {
                    for (from, to) in &shared {
                        let bind = libc::MS_BIND | libc::MS_REC;
                        libc::mount(from.as_ptr(), to.as_ptr(), null(), bind, null());
                    }
                }
                check(libc::chroot(base.as_ptr()))?;
                check(libc::chdir(c"/".as_ptr()))?;
            }
            Ok(())
        });
    }
    let out = child.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!("{}\n{}", out.status, stderr.trim())
        .trim()
        .to_owned())
}
