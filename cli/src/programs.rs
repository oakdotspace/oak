//! Running a program the user named: an editor, a pager, a diff tool.

use std::ffi::OsStr;
use std::process::Command;

/// A command for `program`, found the way the user's shell finds it.
///
/// Windows itself only adds `.exe` to a bare name, while the tools people
/// name here are often scripts (`code` is `code.cmd`), so there the name is
/// looked up on `PATH` with each `PATHEXT` extension first.
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    #[cfg(windows)]
    if let Some(found) = windows_lookup(
        program,
        std::env::var_os("PATH").as_deref(),
        std::env::var("PATHEXT").ok().as_deref(),
    ) {
        return Command::new(found);
    }
    Command::new(program)
}

/// `name` on `path` with one of the extensions in `pathext`. `None` for a
/// name with a folder or an extension, which needs no lookup, and when
/// nothing matches. Never the current directory: a checkout must not be able
/// to supply the user's editor.
#[cfg(any(windows, test))]
fn windows_lookup(
    name: &OsStr,
    path: Option<&OsStr>,
    pathext: Option<&str>,
) -> Option<std::path::PathBuf> {
    let as_path = std::path::Path::new(name);
    if as_path.components().count() != 1 || as_path.extension().is_some() {
        return None;
    }
    let extensions: Vec<&str> = pathext
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .filter(|extension| extension.starts_with('.'))
        .collect();
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            extensions.iter().find_map(|extension| {
                let mut file = name.to_os_string();
                file.push(extension);
                Some(dir.join(file)).filter(|file| file.is_file())
            })
        })
}

#[cfg(test)]
mod tests {
    use super::windows_lookup;
    use std::ffi::OsStr;

    #[test]
    fn a_bare_name_is_found_with_an_extension() {
        let temp = tempfile::tempdir().unwrap();
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        // The extensionless twin is what Git Bash runs; Windows can't.
        std::fs::write(a.join("code"), "").unwrap();
        std::fs::write(b.join("code.cmd"), "").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        let find = |name: &str| windows_lookup(OsStr::new(name), Some(&path), Some(".exe;.cmd"));
        assert_eq!(find("code"), Some(b.join("code.cmd")));
        assert_eq!(find("code.cmd"), None);
        assert_eq!(find("./code"), None);
        assert_eq!(find("absent"), None);
        assert_eq!(windows_lookup(OsStr::new("code"), None, None), None);
    }
}
