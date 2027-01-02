# pacdog

A package manager for a self-built Linux system. It builds everything from source in a sandbox, like
Gentoo, and it's operated like pacman. Named for Daim, who is a very good dog. Den beste og lengste.

    pacdog -S grep          build and install grep and everything it needs
    pacdog -Syu             update the recipes, then upgrade everything
    pacdog -Rs grep         remove it again, with the dependencies nothing else needs
    pacdog -D --asdeps xz   mark it as a dependency, or with --asexplicit as wanted for itself
    pacdog -Qo /usr/bin/xz  which package a file belongs to
    pacdog -h               the rest

The recipes live in a repo of their own, `pacdog-recipes`. Its README explains how to write one.

## Trying it without risk

With `--root`, pacdog manages the system in some other directory and leaves the real one alone. It
doesn't need root for that:

    cargo build
    alias pd='target/debug/pacdog --root /tmp/play --repo ../pacdog-recipes'
    pd -S --print grep
    pd -S grep
    pd -Qk
    pd -Rs grep

Only the installed files go to that directory. Builds still use the compiler and libraries of the
running system, so what comes out is linked against those. `--buildroot DIR` makes them use the
system in `DIR` instead.

## Installing

    cargo static

This makes `target/x86_64-unknown-linux-musl/release/pacdog`, a single static binary that can't be
broken by a library upgrade. It needs Rust's musl target and `musl-gcc`. Those are in the recipes
`rust` and `musl`, and on Arch in the packages `rust-musl` and `musl`. Copy it to `/usr/bin`, and
`contrib/pacdog.toml` to `/etc`.

On a system that has it already, pacdog is a package like any other, and upgrades itself. Its recipe
builds the newest tag, so for a release: raise the version in `Cargo.toml`, tag that commit
`vVERSION`, push both, and run `pacdog-bump pacdog` in the recipe repo.

When it runs as root, builds run as the user `pacdog`, which has to exist.

At run time it needs `bash`, `tar` and the usual unpackers. `git` is optional if the recipes come as
a snapshot. `gpgv` is optional too: without it, sources are only checked against their sha256.

## Files

| Path | |
|---|---|
| `/etc/pacdog.toml` | settings; see `contrib/pacdog.toml` |
| `/etc/pacdog/hooks/*.toml` | commands to run when certain files change |
| `/var/lib/pacdog/local` | what's installed |
| `/var/cache/pacdog/packages` | built packages; go back to one with `pacdog -U` |
| `/var/cache/pacdog/sources` | downloads |
| `/var/tmp/pacdog/build` | build directories and `build.log` |

## Things to know

- **Config files** listed in a recipe's `backup` are never overwritten after you've edited them. The
  new version is put next to it as `.pacnew`, and removal leaves yours as `.pacsave`.
- **Library upgrades:** if a library's soname changes, everything linked to it is rebuilt in the same
  run. The old library stays until the last user has been rebuilt.
- **Interruptions:** if pacdog is killed halfway through installing a package, the next run repairs
  that first. Finished packages stay in the cache, so nothing is built twice.
- **Held packages:** the toolchain is only upgraded by name, for example `pacdog -S glibc`.

## New upstream versions

`pacdog-bump` finds new versions with nvchecker, downloads them, checks upstream's signature, and
commits the new version and checksum to the recipe repo, one commit per package. It works on a clone
of the recipes, not on the ones that `-Sy` fetches, and it never pushes.

    pacdog-bump --repo ../pacdog-recipes --print    which installed packages are outdated
    pacdog-bump --repo ../pacdog-recipes --build    update those that still build
    pacdog-bump --repo ../pacdog-recipes zlib       one package, installed or not
    pacdog-bump --repo ../pacdog-recipes zlib=1.4   a version you pick
    pacdog-bump --repo ../pacdog-recipes --all      every recipe

Recipes of packages that aren't installed can therefore be old. `pacdog -S` looks for newer versions
of what it's about to install, and tells you before it asks to go on. It installs the recipe's
version either way.

Both remember each answer for a day. `pacdog-bump --refresh` and `pacdog -Syy` ask again.

It needs `nvchecker`, `git` and `gpgv`. To get a list every week in `/var/log/pacdog-updates.log`,
without changing anything:

    systemctl enable --now pacdog-updates.timer

## Code

- `crates/pacdog-core`: everything that matters. It never prints, asks or exits.
- `crates/pacdog`: the command line. Daim is in `daim.rs`.
- `crates/pacdog-bump`: the version updater.
- `tests/`: runs the real programs on temporary roots, never on the running system.

`cargo test` runs it all. `cargo test -- --ignored` also compares version ordering with pacman's.
