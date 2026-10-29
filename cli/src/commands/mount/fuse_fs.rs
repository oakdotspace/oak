//! Linux FUSE backend for `oak mount`.
//!
//! A thin adapter that maps the `fuser::Filesystem` trait onto the
//! backend-neutral [`MountCore`] (see `core.rs`), which owns the inode tree,
//! overlay, blob hydration, and reconciliation. This module only translates
//! between fuser's request/reply types and `MountCore`'s neutral shapes.
//!
//! macOS no longer uses FUSE — it mounts via FSKit (see the `fskit` module),
//! which needs no kernel extension. This backend is therefore Linux-only,
//! where `fuser` mounts through the `fusermount3` setuid helper and links no
//! libfuse into the shipped binary.

use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, SessionACL,
    TimeOrNow, WriteFlags,
};
use oak_core::{OakError, Result};

use super::core::{EntryKind, MountCore, NodeAttr, ReadSource};

const TTL: Duration = Duration::from_secs(1);

/// `MountCore` reports failures as raw errno values; fuser wants `Errno`.
fn errno(code: i32) -> Errno {
    Errno::from_i32(code)
}

/// fuser wrapper around the shared mount engine.
pub struct MountFs {
    core: MountCore,
}

impl MountFs {
    pub fn new(core: MountCore) -> Self {
        Self { core }
    }
}

fn to_file_attr(a: &NodeAttr) -> FileAttr {
    let kind = match a.kind {
        EntryKind::Dir => FileType::Directory,
        EntryKind::Symlink => FileType::Symlink,
        EntryKind::File => FileType::RegularFile,
    };
    let (size, blocks, nlink) = match a.kind {
        EntryKind::Dir => (0u64, 0u64, 2u32),
        _ => (a.size, a.size.div_ceil(512), 1),
    };
    FileAttr {
        ino: INodeNo(a.ino),
        size,
        blocks,
        atime: a.mtime,
        mtime: a.mtime,
        ctime: a.mtime,
        crtime: UNIX_EPOCH,
        kind,
        perm: a.perm,
        nlink,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl Filesystem for MountFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.core.reconcile_if_external_change();
        match self.core.lookup(parent.0, name) {
            Ok(attr) => reply.entry(&TTL, &to_file_attr(&attr), Generation(0)),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.core.reconcile_if_external_change();
        match self.core.attr(ino.0) {
            Ok(attr) => reply.attr(&TTL, &to_file_attr(&attr)),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        self.core.reconcile_if_external_change();
        let entries = match self.core.readdir(ino.0) {
            Ok(e) => e,
            Err(code) => {
                reply.error(errno(code));
                return;
            }
        };
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        for (i, e) in entries.into_iter().enumerate().skip(skip) {
            let kind = match e.kind {
                EntryKind::Dir => FileType::Directory,
                EntryKind::Symlink => FileType::Symlink,
                EntryKind::File => FileType::RegularFile,
            };
            // i+1 because offset is the *next* offset to use, not the current.
            if reply.add(INodeNo(e.ino), (i + 1) as u64, kind, &e.name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        // No per-fh state; hand back fh=0.
        //
        // FOPEN_DIRECT_IO: bypass the kernel page cache so every read()/write()
        // syscall maps 1:1 onto a FUSE read/write op with the exact offset and
        // bytes. Without it the kernel buffers writes in page-sized chunks and
        // flushes them back against a possibly-stale i_size, zero-padding
        // partial pages on writeback — which corrupted overlay files with
        // scattered NUL bytes. Our read/write handlers operate on whole files
        // anyway, so we gain nothing from page-cache buffering.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.core.reconcile_if_external_change();
        // Kernel offsets are a signed `loff_t`, so this never saturates in
        // practice; an out-of-range offset just reads as EOF.
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);

        let source = match self.core.read_source(ino.0) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(?e, ino = ino.0, "mount read failed");
                reply.error(Errno::EIO);
                return;
            }
        };

        match source {
            ReadSource::Dir => reply.error(Errno::EISDIR),
            ReadSource::Ready(content) => {
                reply.data(super::core::slice_range(&content, offset, size))
            }
            ReadSource::Fetch(hash) => {
                // Cache miss: hydrate from the remote WITHOUT blocking the
                // single FUSE dispatch thread. fuser services requests one at a
                // time on one thread, so a synchronous fetch here would stall
                // every other request behind a network round-trip. Spawning the
                // fetch onto the runtime frees the dispatch loop immediately;
                // `ReplyData` is `Send`, so we answer from the completion.
                let ctx = self.core.fetch_ctx();
                ctx.rt.clone().spawn(async move {
                    match ctx.hydrate(hash).await {
                        Ok(content) => reply.data(super::core::slice_range(&content, offset, size)),
                        Err(e) => {
                            // Restricted (permission-withheld) content maps to
                            // EACCES; the message in `e` carries the "ask an
                            // org admin" guidance.
                            tracing::warn!(%e, ino = ino.0, "mount read fetch failed");
                            reply.error(errno(super::core::hydrate_errno(&e)));
                        }
                    }
                });
            }
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let Ok(offset) = i64::try_from(offset) else {
            reply.error(errno(libc::EFBIG));
            return;
        };
        match self.core.write(ino.0, offset, data) {
            Ok(n) => reply.written(n),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let exec = (mode & 0o111) != 0;
        match self.core.create(parent.0, name, exec) {
            // FOPEN_DIRECT_IO on the freshly-created handle for the same reason
            // as `open` — keep file data off the kernel page cache.
            Ok(attr) => reply.created(
                &TTL,
                &to_file_attr(&attr),
                Generation(0),
                FileHandle(0),
                FopenFlags::FOPEN_DIRECT_IO,
            ),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        match self.core.mkdir(parent.0, name) {
            Ok(attr) => reply.entry(&TTL, &to_file_attr(&attr), Generation(0)),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.core.unlink(parent.0, name) {
            Ok(()) => reply.ok(),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.core.rmdir(parent.0, name) {
            Ok(()) => reply.ok(),
            Err(code) => reply.error(errno(code)),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        match self.core.rename(parent.0, name, newparent.0, newname) {
            Ok(()) => reply.ok(),
            Err(code) => reply.error(errno(code)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        // Only truncation (a `size` change) is honored; mode/uid/times are
        // read-only in this filesystem.
        if let Some(new_size) = size {
            match self.core.truncate(ino.0, new_size) {
                Ok(attr) => reply.attr(&TTL, &to_file_attr(&attr)),
                Err(code) => reply.error(errno(code)),
            }
            return;
        }
        match self.core.attr(ino.0) {
            Ok(attr) => reply.attr(&TTL, &to_file_attr(&attr)),
            Err(code) => reply.error(errno(code)),
        }
    }
}

/// Mount the FUSE filesystem on the given path and run until interrupted.
/// Blocks the caller's thread.
pub fn mount_fs(mount_point: &Path, fs: MountFs) -> Result<()> {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(format!("oak:{}", fs.core.mount_id())),
        MountOption::AutoUnmount,
        MountOption::DefaultPermissions,
    ];
    // fusermount3 only honors `auto_unmount` alongside `allow_other`, and
    // fuser refuses `AutoUnmount` with the default owner-only ACL. Older fuser
    // added `allow_other` implicitly and filtered to the owner in userspace;
    // `RootAndOwner` is the closest explicit equivalent (it also admits root).
    config.acl = SessionACL::RootAndOwner;
    fuser::mount(fs, mount_point, &config).map_err(OakError::Io)
}
