//! Reads what a program or library links against.

use std::fs;
use std::path::Path;

use goblin::elf::Elf;
use goblin::elf::header::{ET_DYN, ET_EXEC};

use crate::error::{IoContext, Result};

#[derive(Debug, PartialEq)]
pub enum Object {
    /// A program or shared library.
    Linked {
        soname: Option<String>,
        needed: Vec<String>,
        rpaths: Vec<String>,
    },
    /// A static library, an object file or a kernel module.
    Unlinked,
}

/// Looks at one regular file. Returns `None` if it isn't an ELF file or a static library.
pub fn scan(path: &Path) -> Result<Option<Object>> {
    use std::io::Read;
    let mut magic = [0; 8];
    let mut file = fs::File::open(path).at("opening", path)?;
    let n = file.read(&mut magic).at("reading", path)?;
    if magic[..n].starts_with(b"!<arch>\n") {
        return Ok(Some(Object::Unlinked));
    }
    if !magic[..n].starts_with(b"\x7fELF") {
        return Ok(None);
    }
    let bytes = fs::read(path).at("reading", path)?;
    // Firmware and test data can look like ELF without being valid. That's no reason to fail.
    let Ok(elf) = Elf::parse(&bytes) else {
        return Ok(None);
    };
    if !matches!(elf.header.e_type, ET_EXEC | ET_DYN) {
        return Ok(Some(Object::Unlinked));
    }
    let split = |list: &[&str]| -> Vec<String> {
        list.iter()
            .flat_map(|p| p.split(':'))
            .map(Into::into)
            .collect()
    };
    let mut rpaths = split(&elf.rpaths);
    rpaths.extend(split(&elf.runpaths));
    Ok(Some(Object::Linked {
        soname: elf.soname.map(Into::into),
        needed: elf.libraries.iter().map(|l| l.to_string()).collect(),
        rpaths,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_binary() {
        let me = std::env::current_exe().unwrap();
        let Some(Object::Linked { needed, .. }) = scan(&me).unwrap() else {
            panic!("the test binary is an ELF program");
        };
        assert!(
            needed.iter().any(|l| l.starts_with("libc.so")),
            "{needed:?}"
        );
        assert_eq!(scan(Path::new("/proc/self/status")).unwrap(), None);
    }
}
