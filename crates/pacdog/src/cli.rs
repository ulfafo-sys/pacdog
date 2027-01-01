//! Command line parsing, in two passes. The first collects raw flags. The second decides what they
//! mean, because the same letter differs per operation: `-s` is search under `-S` and recursive
//! under `-R`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use pacdog_core::types::{PkgName, Reason};

pub const HELP: &str = "\
usage: pacdog <operation> [options] [targets]

operations:
  -S  build and install from recipes
        -y refresh the recipe repo   -u upgrade everything   -w fetch sources only
        -i show a recipe             -s search (regex)       -c clean the package cache
        -f build even if cached      --needed skip what's up to date
        --asdeps install as a dependency
        --overwrite GLOB replace files no package owns
  -R  remove
        -s also remove dependencies nothing else needs
        -c also remove packages that depend on it
        -n don't keep edited config files as .pacsave
  -Q  query installed packages
        -s search names and descriptions (regex)
        -i info   -l files   -o owner of a file   -k check files   -p read a package file
        -e explicitly installed   -d dependencies   -t not needed by anything   -m no recipe
  -D  change why packages are installed, which decides what -Rs removes
        --asexplicit keep it until it's removed by name
        --asdeps     keep it for as long as something needs it
  -U  install package files    (--needed, --asdeps, --overwrite as for -S)
  -B  build a package without installing it
        -f build even if cached      -l only check the recipes for mistakes

global options:
  --root DIR        manage the system in DIR instead of /
  --buildroot DIR   the system that builds see as / (default: the running one)
  --repo DIR        use the recipes in DIR
  --config FILE     default: <root>/etc/pacdog.toml
  --noconfirm       don't ask
  --print           show the plan and stop
  -q                print names only
  -v                more detail
  -h, --help        this text
  -V, --version     version, and a dog
";

#[derive(Debug, Default, PartialEq)]
pub struct Globals {
    pub root: Option<PathBuf>,
    pub buildroot: Option<PathBuf>,
    pub repo: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub noconfirm: bool,
    pub print: bool,
    pub quiet: bool,
    pub verbose: bool,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Sync(SyncOpts),
    /// `-Si`
    RecipeInfo(Vec<PkgName>),
    /// `-Ss`
    Search(Vec<String>),
    /// `-Sc`
    CleanCache,
    Remove(RemoveOpts),
    Query(QueryOpts),
    /// `-D`
    Mark(MarkOpts),
    /// `-U`
    InstallFiles(InstallFilesOpts),
    Build(BuildOpts),
    Help,
    Version,
}

#[derive(Debug, Default, PartialEq)]
pub struct SyncOpts {
    /// 0, 1 or 2: `-yy` refreshes even if nothing seems to have changed.
    pub refresh: u8,
    pub upgrade: bool,
    pub fetch_only: bool,
    pub force_build: bool,
    pub needed: bool,
    pub asdeps: bool,
    pub overwrite: Vec<String>,
    pub targets: Vec<PkgName>,
}

#[derive(Debug, Default, PartialEq)]
pub struct RemoveOpts {
    pub recursive: bool,
    pub cascade: bool,
    pub nosave: bool,
    pub targets: Vec<PkgName>,
}

#[derive(Debug, Default, PartialEq)]
pub struct QueryOpts {
    pub mode: QueryMode,
    pub explicit: bool,
    pub deps: bool,
    pub unrequired: bool,
    pub foreign: bool,
    /// Targets are package files rather than installed packages.
    pub package_file: bool,
    pub targets: Vec<OsString>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum QueryMode {
    #[default]
    List,
    /// The targets are regular expressions.
    Search,
    Info,
    Files,
    Owner,
    Check,
}

#[derive(Debug, PartialEq)]
pub struct MarkOpts {
    pub reason: Reason,
    pub targets: Vec<PkgName>,
}

#[derive(Debug, Default, PartialEq)]
pub struct InstallFilesOpts {
    pub needed: bool,
    pub asdeps: bool,
    pub overwrite: Vec<String>,
    pub targets: Vec<PathBuf>,
}

#[derive(Debug, Default, PartialEq)]
pub struct BuildOpts {
    pub force: bool,
    pub lint: bool,
    /// Package names, or paths to recipe directories.
    pub targets: Vec<OsString>,
}

/// Flags as typed, before anyone knows what they mean.
#[derive(Default)]
struct Raw {
    op: Option<char>,
    short: BTreeMap<char, u8>,
    long: BTreeSet<&'static str>,
    overwrite: Vec<String>,
    targets: Vec<OsString>,
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<(Globals, Command)> {
    use lexopt::prelude::*;

    let mut globals = Globals::default();
    let mut raw = Raw::default();
    let mut p = lexopt::Parser::from_args(args);
    while let Some(arg) = p.next()? {
        match arg {
            Short('h') | Long("help") => return Ok((globals, Command::Help)),
            Short('V') | Long("version") => return Ok((globals, Command::Version)),
            Short(c @ ('S' | 'R' | 'Q' | 'D' | 'U' | 'B')) => match raw.op.replace(c) {
                Some(old) if old != c => bail!("-{old} and -{c} can't be used together"),
                _ => {}
            },
            Short('q') => globals.quiet = true,
            Short('v') => globals.verbose = true,
            Short(c) if c.is_ascii_lowercase() => *raw.short.entry(c).or_default() += 1,
            Long("root") => globals.root = Some(p.value()?.into()),
            Long("buildroot") => globals.buildroot = Some(p.value()?.into()),
            Long("repo") => globals.repo = Some(p.value()?.into()),
            Long("config") => globals.config = Some(p.value()?.into()),
            Long("noconfirm") => globals.noconfirm = true,
            Long("print") => globals.print = true,
            Long("needed") => _ = raw.long.insert("needed"),
            Long("asdeps") => _ = raw.long.insert("asdeps"),
            Long("asexplicit") => _ = raw.long.insert("asexplicit"),
            Long("overwrite") => raw.overwrite.push(p.value()?.string()?),
            Value(v) => raw.targets.push(v),
            _ => return Err(arg.unexpected().into()),
        }
    }
    let command = raw.interpret()?;
    Ok((globals, command))
}

impl Raw {
    /// Uses up a flag. Whatever is left at the end doesn't apply to the operation.
    fn count(&mut self, c: char) -> u8 {
        self.short.remove(&c).unwrap_or(0)
    }

    fn flag(&mut self, c: char) -> bool {
        self.count(c) > 0
    }

    fn long(&mut self, name: &str) -> bool {
        self.long.remove(name)
    }

    fn interpret(mut self) -> Result<Command> {
        let op = self
            .op
            .ok_or_else(|| anyhow!("no operation given (try pacdog --help)"))?;
        let command = match op {
            'S' => self.sync()?,
            'R' => Command::Remove(RemoveOpts {
                recursive: self.flag('s'),
                cascade: self.flag('c'),
                nosave: self.flag('n'),
                targets: self.some_names()?,
            }),
            'Q' => self.query()?,
            'D' => Command::Mark(MarkOpts {
                reason: match (self.long("asexplicit"), self.long("asdeps")) {
                    (true, false) => Reason::Explicit,
                    (false, true) => Reason::Dependency,
                    (true, true) => bail!("--asexplicit and --asdeps can't be used together"),
                    (false, false) => bail!("-D needs --asexplicit or --asdeps"),
                },
                targets: self.some_names()?,
            }),
            'U' => Command::InstallFiles(InstallFilesOpts {
                needed: self.long("needed"),
                asdeps: self.long("asdeps"),
                overwrite: std::mem::take(&mut self.overwrite),
                targets: self.some_targets()?.into_iter().map(Into::into).collect(),
            }),
            _ => {
                let lint = self.flag('l');
                Command::Build(BuildOpts {
                    force: self.flag('f'),
                    lint,
                    targets: if lint {
                        std::mem::take(&mut self.targets)
                    } else {
                        self.some_targets()?
                    },
                })
            }
        };

        if let Some(c) = self.short.keys().next() {
            bail!("-{c} doesn't apply to -{op}");
        }
        let overwrite = (!self.overwrite.is_empty()).then_some("overwrite");
        if let Some(name) = self.long.first().copied().or(overwrite) {
            bail!("--{name} doesn't apply to this operation");
        }
        if let Some(target) = self.targets.first() {
            bail!("unexpected argument '{}'", target.display());
        }
        Ok(command)
    }

    fn sync(&mut self) -> Result<Command> {
        let modes: Vec<char> = "isc"
            .chars()
            .filter(|c| self.short.contains_key(c))
            .collect();
        if let [a, b, ..] = modes[..] {
            bail!("-{a} and -{b} can't be used together");
        }
        if self.flag('i') {
            return Ok(Command::RecipeInfo(self.some_names()?));
        }
        if self.flag('s') {
            return Ok(Command::Search(self.strings()?));
        }
        if self.flag('c') {
            return Ok(Command::CleanCache);
        }
        let opts = SyncOpts {
            refresh: self.count('y').min(2),
            upgrade: self.flag('u'),
            fetch_only: self.flag('w'),
            force_build: self.flag('f'),
            needed: self.long("needed"),
            asdeps: self.long("asdeps"),
            overwrite: std::mem::take(&mut self.overwrite),
            targets: self.names()?,
        };
        if opts.targets.is_empty() && opts.refresh == 0 && !opts.upgrade {
            bail!("no targets given");
        }
        Ok(Command::Sync(opts))
    }

    fn query(&mut self) -> Result<Command> {
        let modes = [
            ('s', QueryMode::Search),
            ('i', QueryMode::Info),
            ('l', QueryMode::Files),
            ('o', QueryMode::Owner),
            ('k', QueryMode::Check),
        ];
        let mut mode = QueryMode::List;
        for (c, m) in modes {
            if self.flag(c) {
                if mode != QueryMode::List {
                    bail!("only one of -s, -i, -l, -o and -k can be used at a time");
                }
                mode = m;
            }
        }
        let opts = QueryOpts {
            mode,
            explicit: self.flag('e'),
            deps: self.flag('d'),
            unrequired: self.flag('t'),
            foreign: self.flag('m'),
            package_file: self.flag('p'),
            targets: std::mem::take(&mut self.targets),
        };
        if opts.targets.is_empty() && (opts.package_file || mode == QueryMode::Owner) {
            bail!("no targets given");
        }
        if opts.package_file
            && matches!(
                mode,
                QueryMode::Search | QueryMode::Owner | QueryMode::Check
            )
        {
            bail!("-p only works with -i and -l");
        }
        Ok(Command::Query(opts))
    }

    fn some_targets(&mut self) -> Result<Vec<OsString>> {
        if self.targets.is_empty() {
            bail!("no targets given");
        }
        Ok(std::mem::take(&mut self.targets))
    }

    fn strings(&mut self) -> Result<Vec<String>> {
        std::mem::take(&mut self.targets)
            .into_iter()
            .map(|t| {
                t.into_string()
                    .map_err(|t| anyhow!("'{}' isn't valid UTF-8", t.display()))
            })
            .collect()
    }

    fn names(&mut self) -> Result<Vec<PkgName>> {
        let parse = |s: String| s.parse().map_err(|e: String| anyhow!(e));
        self.strings()?.into_iter().map(parse).collect()
    }

    fn some_names(&mut self) -> Result<Vec<PkgName>> {
        if self.targets.is_empty() {
            bail!("no targets given");
        }
        self.names()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(args: &str) -> Result<Command> {
        Ok(parse(args.split_whitespace().map(Into::into))?.1)
    }

    fn err(args: &str) -> String {
        cmd(args).unwrap_err().to_string()
    }

    #[test]
    fn syu() {
        let want = Command::Sync(SyncOpts {
            refresh: 1,
            upgrade: true,
            ..Default::default()
        });
        assert_eq!(cmd("-Syu --print").unwrap(), want);
        assert_eq!(cmd("-S -y -u").unwrap(), want);
        let (globals, _) = parse(["-Syu", "--print", "--root=/x"].map(Into::into)).unwrap();
        assert!(globals.print);
        assert_eq!(globals.root, Some("/x".into()));
    }

    #[test]
    fn same_letter_different_meaning() {
        assert_eq!(cmd("-Ss zl").unwrap(), Command::Search(vec!["zl".into()]));
        let Command::Remove(r) = cmd("-Rsc zlib").unwrap() else {
            panic!()
        };
        assert!(r.recursive && r.cascade && !r.nosave);
        let Command::Query(q) = cmd("-Qdt").unwrap() else {
            panic!()
        };
        assert!(q.deps && q.unrequired);
        let Command::Query(q) = cmd("-Qse ^py").unwrap() else {
            panic!()
        };
        assert!(q.mode == QueryMode::Search && q.explicit && q.targets == ["^py"]);
    }

    #[test]
    fn mark() {
        for (args, reason) in [
            ("-D --asexplicit zlib", Reason::Explicit),
            ("-D zlib --asdeps", Reason::Dependency),
        ] {
            let targets = vec!["zlib".parse().unwrap()];
            assert_eq!(
                cmd(args).unwrap(),
                Command::Mark(MarkOpts { reason, targets })
            );
        }
        assert!(err("-D zlib").contains("needs --asexplicit or --asdeps"));
        assert!(err("-D --asdeps --asexplicit zlib").contains("together"));
        assert!(err("-D --asdeps").contains("no targets"));
        assert!(err("-S --asexplicit zlib").contains("--asexplicit doesn't apply"));
    }

    #[test]
    fn mistakes() {
        assert!(err("").contains("no operation"));
        assert!(err("-S").contains("no targets"));
        assert!(err("-R").contains("no targets"));
        assert!(err("-SR x").contains("together"));
        assert!(err("-Rl x").contains("-l doesn't apply to -R"));
        assert!(err("-Qw").contains("-w doesn't apply to -Q"));
        assert!(err("-R --needed x").contains("--needed doesn't apply"));
        assert!(err("-R --overwrite x y").contains("--overwrite doesn't apply"));
        assert!(err("-Sis x").contains("together"));
        assert!(err("-S Bad").contains("may only contain"));
        assert!(err("-S --nope x").contains("--nope"));
        assert!(err("-Qip").contains("no targets"));
        assert!(err("-Qsl x").contains("only one of"));
        assert!(err("-Qsp x").contains("-p only works"));
        assert!(err("-Sc x").contains("unexpected argument"));
    }
}
