//! Which file or directory a path names, so two spellings of one entry can be
//! told from two entries.
//!
//! Never follows a symlink: a link is an entry of its own.

use std::path::Path;

/// What two spellings of one entry share and two entries never do.
pub(crate) type EntryId = (u64, u128);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    id: EntryId,
    links: u64,
    directory: bool,
}

/// The identity of the single-named non-directory at `path`. `None` for a
/// directory, a file with several hard links, nothing there, or a filesystem
/// that has no identities.
pub(crate) fn single_file(path: &Path) -> Option<EntryId> {
    entry(path)
        .filter(|entry| !entry.directory && entry.links == 1)
        .map(|entry| entry.id)
}

/// Whether `a` and `b` are one directory entry that is not a directory. With
/// a single link, two names reaching it are spellings of one name, not hard
/// links.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (single_file(a), single_file(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Whether `a` and `b` are the same real directory. Directories can't be
/// hard-linked, so one identity is one entry.
pub(crate) fn same_directory(a: &Path, b: &Path) -> bool {
    match (entry(a), entry(b)) {
        (Some(a), Some(b)) => a.directory && b.directory && a.id == b.id,
        _ => false,
    }
}

/// Whether two paths name one entry, a file or a directory.
pub(crate) fn same_entry(a: &Path, b: &Path) -> bool {
    same_file(a, b) || same_directory(a, b)
}

#[cfg(unix)]
fn entry(path: &Path) -> Option<Entry> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::symlink_metadata(path).ok()?;
    Some(Entry {
        id: (md.dev(), u128::from(md.ino())),
        links: md.nlink(),
        directory: md.is_dir(),
    })
}

#[cfg(windows)]
fn entry(path: &Path) -> Option<Entry> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    };

    // No access rights: only the metadata is read, so a file another program
    // holds open still answers. The flags open a directory, and a link itself.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .ok()?;
    let handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for the call and `info` is writable.
    unsafe { GetFileInformationByHandle(handle, &mut info) }.ok()?;
    let mut wide = FILE_ID_INFO::default();
    // SAFETY: as above, with the size of the buffer passed.
    let has_wide = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            std::ptr::from_mut(&mut wide).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .is_ok();
    let id = if has_wide {
        // ReFS (Dev Drives) needs all 128 bits.
        (
            wide.VolumeSerialNumber,
            u128::from_le_bytes(wide.FileId.Identifier),
        )
    } else {
        (
            u64::from(info.dwVolumeSerialNumber),
            u128::from(info.nFileIndexHigh) << 32 | u128::from(info.nFileIndexLow),
        )
    };
    let has = |attribute: u32| info.dwFileAttributes & attribute != 0;
    Some(Entry {
        id,
        links: u64::from(info.nNumberOfLinks),
        directory: has(FILE_ATTRIBUTE_DIRECTORY.0) && !has(FILE_ATTRIBUTE_REPARSE_POINT.0),
    })
}

#[cfg(not(any(unix, windows)))]
fn entry(_path: &Path) -> Option<Entry> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_spellings_from_entries() {
        let temp = tempfile::tempdir().unwrap();
        let at = |name: &str| temp.path().join(name);
        std::fs::write(at("one"), "same").unwrap();
        std::fs::write(at("two"), "same").unwrap();
        std::fs::create_dir(at("dir")).unwrap();
        assert!(same_file(&at("one"), &at("one")));
        assert!(!same_file(&at("one"), &at("two")));
        assert!(!same_file(&at("one"), &at("absent")));
        assert!(same_directory(&at("dir"), &at("dir")));
        assert!(!same_directory(&at("one"), &at("one")));
        assert!(single_file(&at("dir")).is_none());
        // Where names fold, another case is the same entry.
        assert_eq!(same_file(&at("one"), &at("ONE")), at("ONE").exists());
        assert_eq!(same_directory(&at("dir"), &at("DIR")), at("DIR").exists());
        // Two hard links are two entries.
        std::fs::hard_link(at("one"), at("link")).unwrap();
        assert!(!same_file(&at("one"), &at("link")));
        assert!(single_file(&at("one")).is_none());
    }
}
