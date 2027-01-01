//! Turns a recipe into a package: unpack the sources, run `build` in the sandbox, check what it
//! installed, and pack that up.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, chown};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::{FlockOperation, flock};

use crate::archive::{self, Package};
use crate::config::Config;
use crate::crates;
use crate::db::Db;
use crate::elf;
use crate::error::{Error, IoContext, Result};
use crate::event::{Event, Events};
use crate::fsutil::{create_dirs, remove_any};
use crate::gomods;
use crate::meta::{PkgInfo, now};
use crate::recipe::{Origin, Recipe, Source, Vendored};
use crate::root::Root;
use crate::sandbox::{Bind, Sandbox, User};
use crate::staging::Staged;
use crate::types::PkgName;

/// How many lines of the log to show when a build fails.
const TAIL: usize = 30;

pub struct Builder<'a> {
    pub root: &'a Root,
    pub config: &'a Config,
    /// The system builds see as `/`.
    pub buildroot: PathBuf,
    /// The commit the recipes are at.
    pub recipe_rev: Option<String>,
}

impl<'a> Builder<'a> {
    pub fn new(root: &'a Root, config: &'a Config, recipe_rev: Option<String>) -> Self {
        let buildroot = config.build.root.clone();
        Builder {
            root,
            config,
            buildroot: buildroot.unwrap_or_else(|| "/".into()),
            recipe_rev,
        }
    }

    /// Arch keeps the scripts that come with Perl, like pod2man, in a directory of their own.
    fn search_path(&self) -> &'static str {
        if self.buildroot.join("usr/bin/core_perl").is_dir() {
            "/usr/bin:/usr/sbin:/usr/bin/core_perl"
        } else {
            "/usr/bin:/usr/sbin"
        }
    }

    /// Whether builds use what's installed in the root being managed, rather than some other
    /// system's compiler and libraries.
    pub fn is_self_hosted(&self) -> bool {
        fs::canonicalize(&self.buildroot).is_ok_and(|b| b == self.root.base())
    }

    /// The package for `recipe` if it has been built before with the same options.
    pub fn cached(&self, recipe: &Recipe) -> Result<Option<Package>> {
        let name = archive::file_name(&recipe.name, &recipe.evr());
        let path = self.root.packages().join(name);
        if !path.exists() {
            return Ok(None);
        }
        let options = self.config.options_for(recipe)?;
        // A package that can't be read gets replaced by building it again.
        Ok(Package::open(&path)
            .ok()
            .filter(|p| p.info.evr() == recipe.evr() && !p.info.options_differ(&options)))
    }

    /// Build dependencies that aren't installed in the build root. If pacdog doesn't manage the
    /// build root there's no way to tell, and nothing is reported.
    pub fn missing_deps(&self, recipe: &Recipe) -> Result<BTreeSet<PkgName>> {
        let buildroot = Root::new(&self.buildroot)?;
        // Set by the tests. Their packages are made up, so the running system never has them.
        let ignore_host = env::var_os("PACDOG_TEST_IGNORE_HOST").is_some();
        let is_host = self.buildroot == Path::new("/");
        if !buildroot.local_db().exists() || (ignore_host && is_host) {
            return Ok(BTreeSet::new());
        }
        let installed = Db::new(&buildroot).installed()?;
        let options = self.config.options_for(recipe)?;
        let mut missing = recipe.runtime_deps(&options);
        missing.extend(recipe.build_deps(&options));
        missing.retain(|dep| {
            !self.config.build.provided.contains(dep)
                && !installed.values().any(|m| m.pkg.answers_to(dep))
        });
        Ok(missing)
    }

    /// Builds `recipe` from sources that have already been fetched, given in recipe order.
    pub fn build(
        &self,
        recipe: &Recipe,
        sources: &[PathBuf],
        events: &mut Events,
    ) -> Result<Package> {
        let evr = recipe.evr();
        events(Event::Building {
            name: &recipe.name,
            evr: &evr,
        });
        let options = self.config.options_for(recipe)?;
        let job = Job::prepare(self, recipe, sources, &options)?;

        let workdir = job.unpack(sources, events)?;
        job.script("build", &workdir, events)?;
        if recipe.runs_tests(&options) {
            job.script("check", &workdir, events)?;
        }

        let build_paths = [Path::new("/build"), &job.dir];
        let staged = Staged::check(&job.pkg(), &build_paths, recipe)?;
        if self.config.build.strip && recipe.strip {
            job.strip(&staged, events)?;
        }
        let files = staged.file_list(&job.pkg(), recipe)?;
        let (sonames_provided, sonames_needed) = staged.sonames();
        let info = PkgInfo {
            name: recipe.name.clone(),
            version: recipe.version.clone(),
            release: recipe.release,
            epoch: recipe.epoch,
            summary: recipe.summary.clone(),
            url: recipe.url.clone(),
            license: recipe.license.clone(),
            size: staged.size(&job.pkg())?,
            built: now(),
            recipe_rev: self.recipe_rev.clone(),
            deps: recipe.runtime_deps(&options).into_iter().collect(),
            provides: recipe.provides.clone(),
            conflicts: recipe.conflicts.clone(),
            backup: recipe.backup.clone(),
            sonames_provided,
            sonames_needed,
            options,
        };
        let path = archive::create(&self.root.packages(), &job.pkg(), &info, &files)?;
        job.finish()?;
        events(Event::Packaged {
            name: &recipe.name,
            path: &path,
        });
        Ok(Package { path, info, files })
    }

    /// The unprivileged user for builds, when running as root.
    pub fn build_user(&self) -> Result<Option<User>> {
        if !rustix::process::geteuid().is_root() {
            return Ok(None);
        }
        let name = &self.config.build.user;
        let path = Path::new("/etc/passwd");
        let passwd = fs::read_to_string(path).at("reading", path)?;
        let user = passwd.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            (fields.first() == Some(&name.as_str()))
                .then(|| Some((fields.get(2)?.parse().ok()?, fields.get(3)?.parse().ok()?)))?
        });
        match user {
            Some((0, _)) => Err(Error::other(format!(
                "the build user '{name}' can't be root"
            ))),
            Some(user) => Ok(Some(user)),
            None => Err(Error::other(format!(
                "builds run as the user '{name}', which doesn't exist. Create it with:\n  \
                 useradd --system --home-dir /var/empty --shell /usr/bin/false {name}"
            ))),
        }
    }
}

/// One build in progress and its directory: `src/`, `pkg/`, `tmp/` and `build.log`.
struct Job<'a> {
    builder: &'a Builder<'a>,
    recipe: &'a Recipe,
    dir: PathBuf,
    user: Option<User>,
    env: Vec<(String, OsString)>,
    binds: Vec<(PathBuf, PathBuf)>,
    _lock: File,
}

impl<'a> Job<'a> {
    fn prepare(
        builder: &'a Builder,
        recipe: &'a Recipe,
        sources: &[PathBuf],
        options: &BTreeMap<String, bool>,
    ) -> Result<Self> {
        let base = builder.root.build();
        create_dirs(&base)?;
        let lock_path = base.join(format!(".{}.lock", recipe.name));
        let lock = File::create(&lock_path).at("creating", &lock_path)?;
        if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
            let msg = format!("{} is already being built", recipe.name);
            return Err(Error::other(msg));
        }

        // Always start clean: leftovers from an earlier build cause baffling problems.
        let dir = base.join(recipe.name.as_str());
        remove_build_dir(&dir)?;
        let user = builder.build_user()?;
        create_dirs(&dir.join("root"))?;
        for name in ["src", "pkg", "tmp"] {
            let path = dir.join(name);
            create_dirs(&path)?;
            if let Some((uid, gid)) = user {
                chown(&path, Some(uid), Some(gid)).at("changing the owner of", &path)?;
            }
        }

        let mut job = Job {
            builder,
            recipe,
            dir,
            user,
            env: Vec::new(),
            binds: Vec::new(),
            _lock: lock,
        };
        if job.isolated() {
            let recipe_dir = fs::canonicalize(&recipe.dir).at("opening", &recipe.dir)?;
            job.binds.push((recipe_dir, "/build/recipe".into()));
            for (source, path) in recipe.sources.iter().zip(sources) {
                let inside = Path::new("/build/distfiles").join(&source.filename);
                job.binds.push((path.clone(), inside));
            }
        } else if builder.buildroot != Path::new("/") {
            let msg = "a build root other than / needs the sandbox (build.sandbox = true)";
            return Err(Error::other(msg));
        }
        job.env = job.environment(options);
        Ok(job)
    }

    fn isolated(&self) -> bool {
        self.builder.config.build.sandbox
    }

    fn pkg(&self) -> PathBuf {
        self.dir.join("pkg")
    }

    fn log(&self) -> PathBuf {
        self.dir.join("build.log")
    }

    /// Where the build sees one of its directories.
    fn inside(&self, name: &str) -> PathBuf {
        if self.isolated() {
            match name {
                "tmp" => "/tmp".into(),
                name => Path::new("/build").join(name),
            }
        } else if name == "recipe" {
            self.recipe.dir.clone()
        } else {
            self.dir.join(name)
        }
    }

    /// The whole environment of a build. Nothing else is passed on.
    fn environment(&self, options: &BTreeMap<String, bool>) -> Vec<(String, OsString)> {
        let build = &self.builder.config.build;
        let jobs = self.builder.config.jobs();
        let mut env: Vec<(String, OsString)> = [
            ("PATH", self.builder.search_path().into()),
            ("LC_ALL", "C.UTF-8".into()),
            ("TZ", "UTC".into()),
            ("TERM", "dumb".into()),
            ("HOME", self.inside("tmp").into()),
            ("TMPDIR", self.inside("tmp").into()),
            ("SRCDIR", self.inside("src").into()),
            ("PKGDIR", self.inside("pkg").into()),
            ("RECIPEDIR", self.inside("recipe").into()),
            ("NAME", self.recipe.name.as_str().into()),
            ("VERSION", self.recipe.version.as_str().into()),
            ("JOBS", jobs.to_string().into()),
            ("MAKEFLAGS", format!("-j{jobs}").into()),
            ("CFLAGS", (&build.cflags).into()),
            ("CXXFLAGS", (&build.cxxflags).into()),
            ("LDFLAGS", (&build.ldflags).into()),
        ]
        .map(|(k, v): (&str, OsString)| (k.to_owned(), v))
        .into();
        if self.recipe.modules.is_some() {
            let mut proxy = OsString::from("file://");
            proxy.push(self.inside("src").join("modules"));
            env.extend([
                ("GOPROXY".into(), proxy),
                // The checksum database is on the internet. go.sum still counts.
                ("GOSUMDB".into(), "off".into()),
                ("GOTOOLCHAIN".into(), "local".into()),
                ("GOFLAGS".into(), "-modcacherw -trimpath".into()),
            ]);
        }
        for (name, on) in options {
            let name = name.to_ascii_uppercase().replace('-', "_");
            let value = if *on { "1" } else { "0" };
            env.push((format!("PACDOG_OPT_{name}"), value.into()));
        }
        env
    }

    /// Unpacks or copies the sources into `src/`. Returns the directory to build in, as the build
    /// sees it: the one the first tarball made, or `src/` itself.
    fn unpack(&self, sources: &[PathBuf], events: &mut Events) -> Result<PathBuf> {
        let src = self.dir.join("src");
        let mut workdir = None;
        let mut crates: Vec<OsString> = Vec::new();
        let mut modules: Vec<OsString> = Vec::new();
        for (source, path) in self.recipe.sources.iter().zip(sources) {
            match (source.vendored, &source.origin) {
                (Some(Vendored::Crate), _) => {
                    let dir = source.filename.trim_end_matches(".crate");
                    crates.push(self.distfile(source, path).into());
                    crates.extend([dir.into(), source.sha256.to_string().into()]);
                    continue;
                }
                (Some(Vendored::Module), Origin::Url(url)) => {
                    modules.push(self.distfile(source, path).into());
                    modules.push(url.trim_start_matches(gomods::PROXY).into());
                    continue;
                }
                _ => {}
            }
            if !source.extract {
                let to = src.join(&source.filename);
                fs::copy(path, &to).at("copying", path)?;
                fs::set_permissions(&to, fs::Permissions::from_mode(0o644)).at("copying", &to)?;
                if let Some((uid, gid)) = self.user {
                    chown(&to, Some(uid), Some(gid)).at("changing the owner of", &to)?;
                }
                continue;
            }
            // Upstream tarballs are odd in many ways, and tar knows all of them. It runs in the
            // sandbox too, since it's handling files from the internet.
            let before = names(&src)?;
            let mut tar = Command::new("/usr/bin/tar");
            tar.args(["--no-same-owner", "-xf"])
                .arg(self.distfile(source, path));
            self.run(tar, &self.inside("src"), events)?;
            let made: Vec<OsString> = names(&src)?.difference(&before).cloned().collect();
            if let [only] = &made[..]
                && workdir.is_none()
                && src.join(only).is_dir()
            {
                workdir = Some(self.inside("src").join(only));
            }
        }
        for (script, args) in [(crates::UNPACK, crates), (gomods::UNPACK, modules)] {
            if !args.is_empty() {
                let mut bash = Command::new("/usr/bin/bash");
                bash.args(["-euc", script, "vendor"]).args(args);
                self.run(bash, &self.inside("src"), events)?;
            }
        }
        Ok(workdir.unwrap_or_else(|| self.inside("src")))
    }

    /// Where the build sees a downloaded file.
    fn distfile(&self, source: &Source, path: &Path) -> PathBuf {
        if self.isolated() {
            Path::new("/build/distfiles").join(&source.filename)
        } else {
            path.to_owned()
        }
    }

    fn script(&self, name: &str, workdir: &Path, events: &mut Events) -> Result<()> {
        let mut bash = Command::new("/usr/bin/bash");
        bash.args(["-eu", "-o", "pipefail"]);
        bash.arg(self.inside("recipe").join(name));
        self.run(bash, workdir, events)
    }

    fn strip(&self, staged: &Staged, events: &mut Events) -> Result<()> {
        let (linked, unlinked) = staged.strippable();
        for (flag, all) in [("--strip-unneeded", linked), ("--strip-debug", unlinked)] {
            let mut paths = Vec::new();
            for path in all {
                if !elf::has_attached_data(&self.pkg().join(path))? {
                    paths.push(path);
                }
            }
            for chunk in paths.chunks(200) {
                // strip needs to write, but many libraries are installed read-only.
                let modes: Vec<(PathBuf, fs::Permissions)> = chunk
                    .iter()
                    .map(|p| (self.pkg().join(p), staged.paths[*p].permissions()))
                    .collect();
                for (path, mode) in &modes {
                    let writable = fs::Permissions::from_mode(mode.mode() | 0o200);
                    fs::set_permissions(path, writable).at("changing", path)?;
                }
                let mut strip = Command::new("/usr/bin/strip");
                strip.args(["--preserve-dates", flag, "--"]);
                strip.args(chunk.iter().map(|p| p.as_path()));
                self.run(strip, &self.inside("pkg"), events)?;
                for (path, mode) in modes {
                    fs::set_permissions(&path, mode).at("changing", &path)?;
                }
            }
        }
        Ok(())
    }

    /// Runs one command of the build, sending its output to the log and to `events`.
    fn run(&self, mut command: Command, cwd: &Path, events: &mut Events) -> Result<()> {
        command.env_clear().envs(self.env.iter().cloned());
        let mountpoint = self.dir.join("root");
        if self.isolated() {
            let mut binds: Vec<Bind> = ["src", "pkg", "tmp"]
                .map(|name| Bind {
                    from: self.dir.join(name),
                    to: self.inside(name),
                    writable: true,
                })
                .into();
            binds.extend(self.binds.iter().map(|(from, to)| Bind {
                from: from.clone(),
                to: to.clone(),
                writable: false,
            }));
            let sandbox = Sandbox {
                buildroot: &self.builder.buildroot,
                mountpoint: &mountpoint,
                user: self.user,
                binds,
                cwd: cwd.to_owned(),
            };
            sandbox.apply(&mut command)?;
        } else {
            command.current_dir(cwd);
            if let Some((uid, gid)) = self.user {
                command.uid(uid).gid(gid);
                // SAFETY: setgroups is a plain system call. Rust runs this before switching user.
                unsafe {
                    command.pre_exec(|| match libc::setgroups(0, std::ptr::null()) {
                        0 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    });
                }
            }
        }

        let log_path = self.log();
        let mut log = File::options()
            .create(true)
            .append(true)
            .open(&log_path)
            .at("opening", &log_path)?;
        let program = PathBuf::from(command.get_program());
        let (mut reader, writer) = io::pipe().at("creating a pipe for", &program)?;
        command
            .stdin(Stdio::null())
            .stdout(writer.try_clone().at("creating a pipe for", &program)?)
            .stderr(writer);
        let child = command.spawn();
        drop(command); // closes our copy of the pipe, so reading ends when the child does

        let mut buffer = vec![0; 64 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    log.write_all(&buffer[..n]).at("writing", &log_path)?;
                    events(Event::Output(&buffer[..n]));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e).at("reading output of", &program),
            }
        }
        let status = child.and_then(|mut c| c.wait());
        match status {
            Ok(status) if status.success() => Ok(()),
            other => {
                let why = match other {
                    Ok(status) => status.to_string(),
                    Err(e) => format!("couldn't start {}: {e}", program.display()),
                };
                Err(Error::Build {
                    name: self.recipe.name.clone(),
                    why,
                    tail: tail(&log_path),
                    log: log_path,
                })
            }
        }
    }

    /// Cleans up after a successful build. After a failed one everything stays, for debugging.
    fn finish(&self) -> Result<()> {
        for name in ["src", "pkg", "tmp", "root"] {
            remove_build_dir(&self.dir.join(name))?;
        }
        Ok(())
    }
}

fn names(dir: &Path) -> Result<BTreeSet<OsString>> {
    fs::read_dir(dir)
        .and_then(|d| d.map(|e| e.map(|e| e.file_name())).collect())
        .at("reading", dir)
}

fn tail(log: &Path) -> String {
    let bytes = fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(TAIL)..].join("\n")
}

/// Deletes a build directory, even if the build left read-only directories in it.
fn remove_build_dir(dir: &Path) -> Result<()> {
    fn unlock(dir: &Path) -> io::Result<()> {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                unlock(&entry.path())?;
            }
        }
        Ok(())
    }
    if remove_any(dir).is_ok() {
        return Ok(());
    }
    unlock(dir).at("unlocking", dir)?;
    remove_any(dir)
}
