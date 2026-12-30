//! One directory's entries, with the metadata a working-tree scan needs.
//!
//! A scan stats every file, so on macOS it asks for a whole directory's names
//! and attributes at once (`getattrlistbulk`, what `find` and `ls` use)
//! instead of one `stat` per file, which is most of the cost of a scan on a
//! large tree. Elsewhere, and for a directory whose filesystem cannot answer
//! that way, the entries come without metadata and the caller stats them.

use std::ffi::OsString;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

/// A file's stat-cache columns and executable bit, exactly as
/// `commit::file_stat_for_cache` and the mode bits of its metadata say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStat {
    pub size: i64,
    pub mtime_ns: Option<i64>,
    pub ctime_ns: i64,
    pub executable: bool,
    /// The permission bits, `0o7777`.
    pub mode: u32,
    /// How many names the file has.
    pub links: u64,
    /// BSD file flags (`chflags`); zero where there are none.
    pub flags: u32,
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub name: OsString,
    /// Of the entry itself: a symlink is a symlink wherever it points.
    pub kind: EntryKind,
    /// Only for [`EntryKind::File`], and only when the listing carried it.
    pub stat: Option<FileStat>,
}

/// The entries of `dir` (without `.` and `..`), in no particular order.
pub(crate) fn list(dir: &Path) -> io::Result<Vec<Entry>> {
    #[cfg(target_os = "macos")]
    if let Some(entries) = macos::list(dir)? {
        return Ok(entries);
    }
    list_names(dir)
}

/// [`list`] without metadata.
pub(crate) fn list_names(dir: &Path) -> io::Result<Vec<Entry>> {
    std::fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            let file_type = entry.file_type()?;
            Ok(Entry {
                name: entry.file_name(),
                kind: if file_type.is_dir() {
                    EntryKind::Directory
                } else if file_type.is_symlink() {
                    EntryKind::Symlink
                } else if file_type.is_file() {
                    EntryKind::File
                } else {
                    EntryKind::Other
                },
                stat: None,
            })
        })
        .collect()
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Entry, EntryKind, FileStat};
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    // `u64`s because the kernel aligns entries to eight bytes.
    const BUFFER_WORDS: usize = 16 * 1024;

    thread_local! {
        static BUFFER: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    /// `None` when this directory can't be listed this way.
    pub(super) fn list(dir: &Path) -> io::Result<Option<Vec<Entry>>> {
        let fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(dir)?;
        BUFFER.with(|buffer| {
            let mut buffer = buffer.borrow_mut();
            buffer.resize(BUFFER_WORDS, 0);
            let mut entries = Vec::new();
            loop {
                // SAFETY: an all-zero `attrlist` is valid.
                let mut wanted: libc::attrlist = unsafe { std::mem::zeroed() };
                wanted.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
                wanted.commonattr = libc::ATTR_CMN_RETURNED_ATTRS
                    | ATTR_CMN_ERROR
                    | libc::ATTR_CMN_NAME
                    | libc::ATTR_CMN_OBJTYPE
                    | libc::ATTR_CMN_MODTIME
                    | libc::ATTR_CMN_CHGTIME
                    | libc::ATTR_CMN_ACCESSMASK
                    | libc::ATTR_CMN_FLAGS;
                wanted.fileattr = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH;
                // SAFETY: `fd` is an open directory, `wanted` and the buffer
                // are valid for the call, and the size is the buffer's.
                let count = unsafe {
                    libc::getattrlistbulk(
                        fd.as_raw_fd(),
                        std::ptr::from_mut(&mut wanted).cast(),
                        buffer.as_mut_ptr().cast(),
                        BUFFER_WORDS * 8,
                        0,
                    )
                };
                if count < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    // Not supported here, or a name too long for the buffer:
                    // the plain listing has the last word.
                    return Ok(None);
                }
                if count == 0 {
                    return Ok(Some(entries));
                }
                // SAFETY: any bytes are valid as `u8`, and this is the buffer.
                let bytes = unsafe {
                    std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), BUFFER_WORDS * 8)
                };
                if !read_entries(bytes, count as usize, &mut entries) {
                    return Ok(None);
                }
            }
        })
    }

    /// Append `count` packed entries; `false` if one isn't as requested.
    fn read_entries(bytes: &[u8], count: usize, entries: &mut Vec<Entry>) -> bool {
        let mut rest = bytes;
        for _ in 0..count {
            let Some(length) = Fields(rest).u32() else {
                return false;
            };
            let Some(entry) = rest.get(..length as usize) else {
                return false;
            };
            match read_entry(entry) {
                Some(entry) => entries.push(entry),
                None => return false,
            }
            rest = &rest[length as usize..];
        }
        true
    }

    /// One entry: its length, which attributes follow, then the attributes in
    /// the order of their bits.
    fn read_entry(entry: &[u8]) -> Option<Entry> {
        let mut fields = Fields(entry);
        fields.u32()?;
        let common = fields.u32()?;
        let (_volume, _directory) = (fields.u32()?, fields.u32()?);
        let file = fields.u32()?;
        let _fork = fields.u32()?;

        if common & ATTR_CMN_ERROR != 0 && fields.u32()? != 0 {
            return None;
        }
        let required = libc::ATTR_CMN_NAME | libc::ATTR_CMN_OBJTYPE;
        if common & required != required {
            return None;
        }
        // A name is stored after the attributes, at an offset from here, with
        // its terminating NUL.
        let at = entry.len() - fields.0.len();
        let (offset, length) = (fields.u32()? as i32, fields.u32()? as usize);
        let start = at.checked_add_signed(offset as isize)?;
        let name = entry.get(start..start.checked_add(length.checked_sub(1)?)?)?;

        let kind = match fields.u32()? {
            VREG => EntryKind::File,
            VDIR => EntryKind::Directory,
            VLNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        let stat = if kind == EntryKind::File {
            let required = libc::ATTR_CMN_MODTIME
                | libc::ATTR_CMN_CHGTIME
                | libc::ATTR_CMN_ACCESSMASK
                | libc::ATTR_CMN_FLAGS;
            let of_files = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH;
            if common & required != required || file & of_files != of_files {
                return None;
            }
            let (mtime_s, mtime_n) = (fields.i64()?, fields.i64()?);
            let (ctime_s, ctime_n) = (fields.i64()?, fields.i64()?);
            let mode = fields.u32()?;
            let flags = fields.u32()?;
            let links = u64::from(fields.u32()?);
            let size = fields.i64()?;
            let nanos = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
            Some(FileStat {
                size,
                mtime_ns: (mtime_s >= 0).then(|| nanos(mtime_s, mtime_n)),
                ctime_ns: nanos(ctime_s, ctime_n),
                executable: mode & 0o111 != 0,
                mode: mode & 0o7777,
                links,
                flags,
            })
        } else {
            None
        };
        Some(Entry {
            name: OsStr::from_bytes(name).to_os_string(),
            kind,
            stat,
        })
    }

    // Not in `libc`: the entry's error, packed before its name.
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;

    // `enum vtype` (sys/vnode.h).
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    /// Attributes are packed to four bytes, whatever their own alignment.
    struct Fields<'a>(&'a [u8]);

    impl Fields<'_> {
        fn u32(&mut self) -> Option<u32> {
            let (field, rest) = self.0.split_first_chunk()?;
            self.0 = rest;
            Some(u32::from_ne_bytes(*field))
        }

        fn i64(&mut self) -> Option<i64> {
            let (field, rest) = self.0.split_first_chunk()?;
            self.0 = rest;
            Some(i64::from_ne_bytes(*field))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn by_name(entries: Vec<Entry>) -> BTreeMap<OsString, (EntryKind, Option<FileStat>)> {
        let count = entries.len();
        let map: BTreeMap<_, _> = entries
            .into_iter()
            .map(|entry| (entry.name, (entry.kind, entry.stat)))
            .collect();
        assert_eq!(map.len(), count, "each entry is listed once");
        map
    }

    fn stat_of(path: &Path) -> FileStat {
        let md = fs::metadata(path).unwrap();
        let (size, mtime_ns, ctime_ns) = crate::commands::commit::file_stat_for_cache(&md);
        FileStat {
            size,
            mtime_ns,
            ctime_ns,
            executable: md.permissions().mode() & 0o111 != 0,
            mode: md.permissions().mode() & 0o7777,
            links: std::os::unix::fs::MetadataExt::nlink(&md),
            #[cfg(target_os = "macos")]
            flags: std::os::darwin::fs::MetadataExt::st_flags(&md),
            #[cfg(not(target_os = "macos"))]
            flags: 0,
        }
    }

    /// Every listing agrees with the plain one on names and kinds, and with
    /// `stat` on whatever metadata it carries.
    fn assert_agrees(dir: &Path) {
        let names = by_name(list_names(dir).unwrap());
        let listed = by_name(list(dir).unwrap());
        assert_eq!(
            names.keys().collect::<Vec<_>>(),
            listed.keys().collect::<Vec<_>>()
        );
        for (name, (kind, stat)) in &listed {
            assert_eq!(names[name].0, *kind, "{name:?}");
            if let Some(stat) = stat {
                assert_eq!(*stat, stat_of(&dir.join(name)), "{name:?}");
            }
            if cfg!(target_os = "macos") {
                assert_eq!(stat.is_some(), *kind == EntryKind::File, "{name:?}");
            }
        }
    }

    #[test]
    fn listings_agree_with_stat() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path();
        assert_agrees(dir);

        fs::write(dir.join("plain"), "hello").unwrap();
        fs::write(dir.join("empty"), "").unwrap();
        fs::write(dir.join("snowman \u{2603} \u{e9}"), "x").unwrap();
        fs::write(dir.join("n".repeat(255)), "long name").unwrap();
        for (i, mode) in [0o755, 0o644, 0o600, 0o111, 0o000].into_iter().enumerate() {
            let path = dir.join(format!("mode{i}"));
            fs::write(&path, "x").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/inside"), "not listed").unwrap();
        std::os::unix::fs::symlink("plain", dir.join("link")).unwrap();
        std::os::unix::fs::symlink("sub", dir.join("dirlink")).unwrap();
        std::os::unix::fs::symlink("nowhere", dir.join("dangling")).unwrap();
        fs::hard_link(dir.join("plain"), dir.join("hard")).unwrap();
        #[cfg(target_os = "macos")]
        {
            let hidden = std::ffi::CString::new(dir.join("empty").to_str().unwrap()).unwrap();
            // SAFETY: a valid path and flags.
            assert_eq!(
                unsafe { libc::chflags(hidden.as_ptr(), libc::UF_HIDDEN) },
                0
            );
        }
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("socket"));
        assert_agrees(dir);

        // Times on both sides of the epoch, and set backwards.
        for (i, seconds) in [1i64, 1_000_000_000, -5].into_iter().enumerate() {
            let path = dir.join(format!("time{i}"));
            fs::write(&path, "x").unwrap();
            let offset = std::time::Duration::from_secs(seconds.unsigned_abs());
            let time = if seconds >= 0 {
                std::time::UNIX_EPOCH + offset
            } else {
                std::time::UNIX_EPOCH - offset
            };
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(time))
                .unwrap();
        }
        assert_agrees(dir);
    }

    #[test]
    fn large_directories_take_several_reads() {
        let temp = tempfile::TempDir::new().unwrap();
        for i in 0..3000 {
            let name = format!("{i:04}-{}", "padding".repeat(i % 20));
            fs::write(temp.path().join(name), vec![b'x'; i % 7]).unwrap();
        }
        assert_agrees(temp.path());
    }

    /// The forgery guard rests on seeing the current ctime, so a write through
    /// a descriptor that stays open must show at once.
    #[test]
    fn writes_through_open_files_show_immediately() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("file");
        let mut file = fs::File::create(&path).unwrap();
        let mut last = None;
        for _ in 0..200 {
            file.write_all(b"more").unwrap();
            assert_agrees(temp.path());
            let now = stat_of(&path);
            assert_ne!(last, Some(now));
            last = Some(now);
        }
    }

    #[test]
    fn missing_directories_and_files_are_errors() {
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("file"), "x").unwrap();
        assert_eq!(
            list(&temp.path().join("absent")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(list(&temp.path().join("file")).is_err());
    }
}
