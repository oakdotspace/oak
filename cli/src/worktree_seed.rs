//! Fills a new worktree from the checkout it is made from, by cloning files
//! (APFS `clonefile`, Linux `FICLONE`) instead of writing each from the
//! database.
//!
//! The new worktree's database is a copy of the source's, so its HEAD is the
//! snapshot the source has checked out. [`seed`] makes the new folder hold
//! exactly that snapshot: files the source provably still has unchanged are
//! cloned, the rest are written by the ordinary materializer. The move to
//! the new branch's base then writes only what differs.
//!
//! **What counts as proof.** A source file is cloned only when HEAD tracks
//! it, its stat-cache row names HEAD's blob, and its size, mtime and ctime
//! match that row: the same test `oak status` trusts to call a file
//! unchanged. Everything else (ignored, untracked, modified, unusual
//! permissions, hard links, extended attributes, nested repositories) is
//! never cloned. Nothing here consults ignore rules: a path HEAD does not
//! track is not copied, whatever the reason.
//!
//! A folder that holds nothing else is cloned whole in one call; any other is
//! created and filled child by child. Afterwards every cloned path is checked
//! at both ends: the copy must have the row's size and mtime, the source must
//! still match the row (so its bytes did not change before the clone was
//! taken), and a path that appeared in a folder between the walk and its
//! clone is deleted from the copy. A copy that fails is deleted and left to
//! the materializer.

use std::collections::HashMap;
use std::path::Path;

use oak_core::{Manifest, Repository, Result, StatCacheEntry};

use crate::workdir_lock::WorkdirLock;

/// Make the new checkout at `target` (its `.oak` in place, no files yet) hold
/// the snapshot its database has checked out, cloning what it can from
/// `source`. `rows` is the source's stat cache.
///
/// `Ok(false)` means nothing was done because there is no such snapshot to
/// start from. After an error the folder may hold part of it: the caller
/// clears it.
pub(crate) fn seed(
    source: &Path,
    target: &Path,
    repo: &dyn Repository,
    rows: &HashMap<String, StatCacheEntry>,
) -> Result<bool> {
    let Some(snapshot) = checked_out_snapshot(repo)? else {
        return Ok(false);
    };
    let lock = WorkdirLock::acquire(&target.join(".oak"))?;
    // Killed while this runs, the folder holds part of the snapshot its refs
    // name: every later command there refuses until that is acknowledged.
    let update = crate::worktree_update::begin(
        &lock,
        repo,
        target,
        crate::worktree_update::Recovery::Clear,
        None,
    )?;
    let activity = crate::output::activity("Copying the checkout...");
    let mut cloned = clone::clone_unchanged(source, target, repo, &snapshot, rows)?;
    drop(activity);
    crate::worktree_update::CrashPoint::from_env().reached("seed:cloned");

    let rest = Manifest {
        hash: snapshot.hash.clone(),
        entries: snapshot
            .entries
            .iter()
            .filter(|entry| !cloned.contains_key(entry.path.as_str()))
            .cloned()
            .collect(),
    };
    if !rest.entries.is_empty() {
        crate::commands::switch::apply_skipping_withheld(repo, &rest, |missing_blobs, lost| {
            crate::materialize::apply_manifest(
                &lock,
                target,
                repo,
                &rest,
                crate::materialize::ApplyOpts {
                    delete: crate::materialize::DeleteScope::Nothing,
                    missing_blobs,
                    remove_missing_paths: Some(lost),
                    ..crate::materialize::ApplyOpts::default()
                },
            )
        })?;
    }
    let mut upserts: Vec<(String, StatCacheEntry)> = snapshot
        .entries
        .iter()
        .filter_map(|entry| Some((entry.path.clone(), cloned.remove(entry.path.as_str())??)))
        .collect();
    upserts.sort_by(|a, b| a.0.cmp(&b.0));
    repo.update_stat_cache(&upserts, &[])?;
    // One flush for the whole copy: file systems that clone order the
    // folder's entries and the extents they share ahead of it. It has to come
    // before the records that call the checkout finished, not by any moment:
    // a power loss can only take a checkout that holds nothing but HEAD.
    #[cfg(unix)]
    crate::atomic_file::sync_ordered(&std::fs::File::open(target)?)?;
    update.finish();
    Ok(true)
}

/// The snapshot of the checked-out branch, when it has one and HEAD is at it:
/// exactly the states in which the switch that follows may assume the tree
/// holds it.
fn checked_out_snapshot(repo: &dyn Repository) -> Result<Option<Manifest>> {
    let (Some(branch), Some(head)) = (repo.get_current_branch_name()?, repo.get_head()?) else {
        return Ok(None);
    };
    if repo.get_branch_head(&branch)?.as_ref() != Some(&head) {
        return Ok(None);
    }
    let Some(root) = crate::commands::commit::clean_worktree_root(repo)? else {
        return Ok(None);
    };
    let Some(commit) = repo.get_commit(&head)? else {
        return Ok(None);
    };
    if commit.manifest_hash != root {
        return Ok(None);
    }
    Ok(repo
        .get_manifest(&root)?
        .filter(|manifest| !manifest.entries.is_empty()))
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
mod clone {
    use super::*;

    pub(super) fn clone_unchanged<'m>(
        _source: &Path,
        _target: &Path,
        _repo: &dyn Repository,
        _snapshot: &'m Manifest,
        _rows: &HashMap<String, StatCacheEntry>,
    ) -> Result<HashMap<&'m str, Option<StatCacheEntry>>> {
        Ok(HashMap::new())
    }
}

#[cfg(any(target_vendor = "apple", target_os = "linux"))]
mod clone {
    use std::fs::{self, Metadata};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    use oak_core::{FileMode, ManifestEntry};
    use rayon::prelude::*;

    use super::*;
    use crate::commands::commit::file_stat_for_cache;
    use crate::dir_listing::{self, EntryKind, FileStat};

    /// Set when the file system turned out not to clone files here.
    type Unsupported = AtomicBool;

    /// The snapshot as folders, so a walk of the disk can look names up.
    #[derive(Default)]
    struct TrackedDir<'m> {
        files: HashMap<&'m str, &'m ManifestEntry>,
        dirs: HashMap<&'m str, TrackedDir<'m>>,
    }

    impl<'m> TrackedDir<'m> {
        fn insert(&mut self, entry: &'m ManifestEntry) {
            let mut dir = self;
            let mut rest = entry.path.as_str();
            while let Some((name, below)) = rest.split_once('/') {
                dir = dir.dirs.entry(name).or_default();
                rest = below;
            }
            dir.files.insert(rest, entry);
        }
    }

    /// What can be cloned of one folder.
    #[derive(Default)]
    struct DirPlan<'m> {
        /// Nothing else is in the folder, at any depth, so it can be cloned
        /// in one call.
        whole: bool,
        files: Vec<(&'m ManifestEntry, &'m StatCacheEntry)>,
        /// Cloned only along with a whole folder; otherwise the materializer
        /// makes them.
        links: Vec<&'m ManifestEntry>,
        dirs: Vec<(&'m str, DirPlan<'m>)>,
    }

    impl DirPlan<'_> {
        fn is_empty(&self) -> bool {
            self.files.is_empty() && self.links.is_empty() && self.dirs.is_empty()
        }
    }

    struct Context<'a, 'm> {
        repo: &'a dyn Repository,
        rows: &'m HashMap<String, StatCacheEntry>,
        /// The device and folder permissions a new folder in the target gets.
        dev: u64,
        dir_mode: u32,
        unsupported: Unsupported,
    }

    /// Clone into `target` the files of `snapshot` that `source` holds
    /// unchanged. Returns the paths now in place with their stat-cache rows
    /// (none for a symlink, which is never cached).
    pub(super) fn clone_unchanged<'m>(
        source: &Path,
        target: &Path,
        repo: &dyn Repository,
        snapshot: &'m Manifest,
        rows: &'m HashMap<String, StatCacheEntry>,
    ) -> Result<HashMap<&'m str, Option<StatCacheEntry>>> {
        let sparse = repo.get_metadata(oak_core::MetadataKey::SparsePaths)?;
        let cone = oak_core::SparseCone::from_metadata(sparse.as_deref());
        // Files the server withheld belong to the materializer, which knows
        // how to leave them out.
        let mut withheld = crate::commands::restricted::load_restricted_blobs(repo);
        withheld.extend(crate::commands::known_loss::load_known_lost_blobs(repo));
        let mut tracked = TrackedDir::default();
        for entry in &snapshot.entries {
            if cone.as_ref().is_none_or(|cone| cone.covers(&entry.path))
                && !withheld.contains(entry.blob_hash.as_str())
                && oak_core::validate_worktree_path(&entry.path).is_ok()
            {
                tracked.insert(entry);
            }
        }
        let made = fs::symlink_metadata(target.join(".oak"))?;
        let ctx = Context {
            repo,
            rows,
            dev: made.dev(),
            dir_mode: made.mode() & 0o7777,
            unsupported: Unsupported::new(false),
        };
        let mut plan = plan_dir(&ctx, &tracked, source)?;
        // The root already exists, and holds `.oak`.
        plan.whole = false;
        // Making files and folders is serialized inside the file system: more
        // threads than a few only wait on each other.
        match rayon::ThreadPoolBuilder::new().num_threads(6).build() {
            Ok(pool) => pool.install(|| fill_dir(&ctx, &plan, source, target)),
            Err(_) => fill_dir(&ctx, &plan, source, target),
        }
        let mut in_place = HashMap::new();
        for (path, row) in verify_dir(&ctx, &plan, source, target)? {
            in_place.insert(path, row);
        }
        Ok(in_place)
    }

    /// Read `dir` and everything tracked under it. A folder that can't be
    /// read has nothing to clone.
    fn plan_dir<'m>(
        ctx: &Context<'_, 'm>,
        tracked: &TrackedDir<'m>,
        dir: &Path,
    ) -> Result<DirPlan<'m>>
where {
        let mut plan = DirPlan::default();
        let Ok(md) = fs::symlink_metadata(dir) else {
            return Ok(plan);
        };
        let Ok(listing) = dir_listing::list(dir) else {
            return Ok(plan);
        };
        if !md.is_dir() || md.dev() != ctx.dev {
            return Ok(plan);
        }
        plan.whole = cfg!(target_vendor = "apple")
            && md.mode() & 0o7777 == ctx.dir_mode
            && plain(dir, flags(&md));
        let mut subdirs = Vec::new();
        for item in listing {
            let found = item
                .name
                .to_str()
                .filter(|name| *name != ".oak" && *name != ".git");
            let Some(name) = found else {
                plan.whole = false;
                continue;
            };
            if let Some((&name, below)) = tracked.dirs.get_key_value(name) {
                if item.kind == EntryKind::Directory {
                    subdirs.push((name, below));
                } else {
                    plan.whole = false;
                }
                continue;
            }
            let Some(&entry) = tracked.files.get(name) else {
                plan.whole = false;
                continue;
            };
            let path = dir.join(&item.name);
            if entry.mode == FileMode::Symlink {
                if link_matches(ctx, entry, &path) && plain_link(&path) {
                    plan.links.push(entry);
                } else {
                    plan.whole = false;
                }
                continue;
            }
            match ctx.rows.get(&entry.path) {
                Some(row) if row.blob_hash == entry.blob_hash => {
                    let unchanged = file_stat(&item, &path).is_some_and(|stat| {
                        source_matches(&stat, entry, row) && plain(&path, stat.flags)
                    });
                    if unchanged {
                        plan.files.push((entry, row));
                    } else {
                        plan.whole = false;
                    }
                }
                _ => plan.whole = false,
            }
        }
        let below: Vec<(&'m str, DirPlan<'m>)> = subdirs
            .into_par_iter()
            .map(|(name, below)| Ok((name, plan_dir(ctx, below, &dir.join(name))?)))
            .collect::<Result<_>>()?;
        for (name, sub) in below {
            plan.whole &= sub.whole;
            if !sub.is_empty() {
                plan.dirs.push((name, sub));
            }
        }
        // A folder with nothing tracked in it is not part of the snapshot.
        plan.whole &= !plan.is_empty();
        Ok(plan)
    }

    /// What a listing says about the file at `path`, or its lstat where the
    /// listing says nothing. `None` for anything but a regular file.
    fn file_stat(item: &dir_listing::Entry, path: &Path) -> Option<FileStat> {
        if item.kind != EntryKind::File {
            return None;
        }
        if item.stat.is_some() {
            return item.stat;
        }
        let md = fs::symlink_metadata(path).ok()?;
        let (size, mtime_ns, ctime_ns) = file_stat_for_cache(&md);
        md.is_file().then(|| FileStat {
            size,
            mtime_ns,
            ctime_ns,
            executable: md.mode() & 0o111 != 0,
            mode: md.mode() & 0o7777,
            links: md.nlink(),
            flags: flags(&md),
        })
    }

    #[cfg(target_vendor = "apple")]
    fn flags(md: &Metadata) -> u32 {
        std::os::darwin::fs::MetadataExt::st_flags(md)
    }

    #[cfg(target_os = "linux")]
    fn flags(_md: &Metadata) -> u32 {
        0
    }

    /// Whether the source's file is still the one the stat cache recorded, as
    /// the materializer would have made it.
    fn source_matches(stat: &FileStat, entry: &ManifestEntry, row: &StatCacheEntry) -> bool {
        copy_matches(stat, entry, row) && stat.ctime_ns == row.ctime_ns
    }

    fn copy_matches(stat: &FileStat, entry: &ManifestEntry, row: &StatCacheEntry) -> bool {
        let mode = match entry.mode {
            FileMode::Regular => 0o644,
            FileMode::Executable => 0o755,
            FileMode::Symlink => return false,
        };
        stat.links == 1
            && stat.mode == mode
            && stat.size == row.size
            && stat.mtime_ns == Some(row.mtime_ns)
    }

    fn link_matches(ctx: &Context<'_, '_>, entry: &ManifestEntry, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|md| md.is_symlink() && md.nlink() == 1)
            && fs::read_link(path).is_ok_and(|link| {
                ctx.repo
                    .worktree_hash(&entry.path, link.as_os_str().as_bytes())
                    .is_ok_and(|hash| hash == entry.blob_hash)
            })
    }

    /// Nothing about the file beyond its bytes and permissions would come
    /// along with a clone: no file flags (immutable, not downloaded), and no
    /// extended attributes but the one macOS itself puts on every new file.
    #[cfg(target_vendor = "apple")]
    fn plain(path: &Path, flags: u32) -> bool {
        flags == 0 && no_attributes(path)
    }

    #[cfg(target_vendor = "apple")]
    fn plain_link(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|md| plain(path, flags(&md)))
    }

    /// `FICLONE` copies bytes only.
    #[cfg(target_os = "linux")]
    fn plain(_path: &Path, _flags: u32) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn plain_link(_path: &Path) -> bool {
        true
    }

    #[cfg(target_vendor = "apple")]
    fn no_attributes(path: &Path) -> bool {
        let Some(path) = c_path(path) else {
            return false;
        };
        let mut names = [0u8; 128];
        // SAFETY: the path is NUL-terminated and the buffer's length is given.
        let len = unsafe {
            libc::listxattr(
                path.as_ptr(),
                names.as_mut_ptr().cast(),
                names.len(),
                libc::XATTR_NOFOLLOW,
            )
        };
        // Too many to fit the buffer is an error too: not plain.
        usize::try_from(len).is_ok_and(|len| {
            names[..len]
                .split(|byte| *byte == 0)
                .all(|name| name.is_empty() || name == b"com.apple.provenance")
        })
    }

    #[cfg(target_vendor = "apple")]
    fn c_path(path: &Path) -> Option<std::ffi::CString> {
        std::ffi::CString::new(path.as_os_str().as_bytes()).ok()
    }

    /// Clone what `plan` found in `from` into the existing folder `to`.
    /// Best-effort: [`verify_dir`] decides what arrived.
    fn fill_dir(ctx: &Context<'_, '_>, plan: &DirPlan<'_>, from: &Path, to: &Path) {
        plan.dirs.par_iter().for_each(|(name, sub)| {
            let (from, to) = (from.join(name), to.join(name));
            if sub.whole {
                if clone_dir(&from, &to) {
                    return;
                }
                // A failed call can leave part of the folder behind. It was
                // not there before: this call made it.
                let _ = fs::remove_dir_all(&to);
            }
            if fs::create_dir(&to).is_ok() {
                fill_dir(ctx, sub, &from, &to);
            }
        });
        plan.files.par_iter().for_each(|(entry, row)| {
            if !ctx.unsupported.load(Ordering::Relaxed) {
                let name = leaf(entry);
                clone_file(ctx, entry, row, &from.join(name), &to.join(name));
            }
        });
    }

    fn leaf(entry: &ManifestEntry) -> &str {
        entry.path.rsplit('/').next().unwrap_or(&entry.path)
    }

    #[cfg(target_vendor = "apple")]
    fn clone_dir(from: &Path, to: &Path) -> bool {
        if clones_disabled_for_test() {
            return false;
        }
        clonefile(from, to).is_ok()
    }

    #[cfg(target_os = "linux")]
    fn clone_dir(_from: &Path, _to: &Path) -> bool {
        false
    }

    #[cfg(target_vendor = "apple")]
    fn clonefile(from: &Path, to: &Path) -> std::io::Result<()> {
        // <sys/clonefile.h>: never through a symlink, and owned by the user
        // running this.
        const CLONE_NOFOLLOW: u32 = 0x0001;
        const CLONE_NOOWNERCOPY: u32 = 0x0002;
        let (Some(from), Some(to)) = (c_path(from), c_path(to)) else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        // SAFETY: both paths are valid NUL-terminated strings.
        let done = unsafe {
            libc::clonefile(
                from.as_ptr(),
                to.as_ptr(),
                CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
            )
        };
        if done == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    #[cfg(target_vendor = "apple")]
    fn clone_file(
        ctx: &Context<'_, '_>,
        _entry: &ManifestEntry,
        _row: &StatCacheEntry,
        from: &Path,
        to: &Path,
    ) {
        if clones_disabled_for_test() {
            ctx.unsupported.store(true, Ordering::Relaxed);
            return;
        }
        if let Err(error) = clonefile(from, to) {
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOTSUP) | Some(libc::EXDEV)
            ) {
                ctx.unsupported.store(true, Ordering::Relaxed);
            }
        }
    }

    /// `FICLONE` gives the copy the bytes; permissions and mtime are set to
    /// match, as `clonefile` does on macOS.
    #[cfg(target_os = "linux")]
    fn clone_file(
        ctx: &Context<'_, '_>,
        entry: &ManifestEntry,
        row: &StatCacheEntry,
        from: &Path,
        to: &Path,
    ) {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if clones_disabled_for_test() {
            ctx.unsupported.store(true, Ordering::Relaxed);
            return;
        }
        let copy = || -> std::io::Result<()> {
            let src = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(from)?;
            let dst = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(to)?;
            // SAFETY: both descriptors stay open for the call.
            if unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mode = match entry.mode {
                FileMode::Executable => 0o755,
                _ => 0o644,
            };
            dst.set_permissions(fs::Permissions::from_mode(mode))?;
            let mtime = u64::try_from(row.mtime_ns)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
            dst.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(mtime))
        };
        if let Err(error) = copy() {
            if matches!(
                error.raw_os_error(),
                Some(libc::EOPNOTSUPP) | Some(libc::EXDEV) | Some(libc::ENOTTY)
            ) {
                ctx.unsupported.store(true, Ordering::Relaxed);
            }
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(to);
            }
        }
    }

    /// Test seam: as if the file system could not clone.
    fn clones_disabled_for_test() -> bool {
        cfg!(debug_assertions) && std::env::var_os("OAK_TEST_NO_FILE_CLONES").is_some()
    }

    type InPlace<'m> = Vec<(&'m str, Option<StatCacheEntry>)>;

    /// Check the copy at `to` against `plan` and the source, deleting from it
    /// whatever is not proved. Errors only when something unwanted can't be
    /// deleted.
    fn verify_dir<'m>(
        ctx: &Context<'_, 'm>,
        plan: &DirPlan<'m>,
        from: &Path,
        to: &Path,
    ) -> Result<InPlace<'m>> {
        // One listing at each end instead of a look at every file by its path,
        // which for a new file is the slowest part of making it.
        let copies = dir_listing::list(to)?;
        // Clones of a whole folder bring whatever was in it at that moment.
        if plan.whole {
            let mut expected: std::collections::HashSet<&std::ffi::OsStr> = plan
                .files
                .iter()
                .map(|(entry, _)| leaf(entry).as_ref())
                .collect();
            expected.extend(
                plan.links
                    .iter()
                    .map(|entry| std::ffi::OsStr::new(leaf(entry))),
            );
            expected.extend(plan.dirs.iter().map(|(name, _)| std::ffi::OsStr::new(name)));
            for item in &copies {
                if !expected.contains(item.name.as_os_str()) {
                    delete(&to.join(&item.name))?;
                }
            }
        }
        let sources = match plan.files.is_empty() {
            true => Vec::new(),
            // Gone since: nothing of it is proved.
            false => dir_listing::list(from).unwrap_or_default(),
        };
        let (copies, sources) = (by_name(&copies), by_name(&sources));
        let mut in_place: InPlace<'m> = plan
            .files
            .par_iter()
            .with_min_len(64)
            .map(|(entry, row)| {
                let name = std::ffi::OsStr::new(leaf(entry));
                let Some(item) = copies.get(name) else {
                    return Ok(None);
                };
                let copy = to.join(name);
                let source_unchanged = sources
                    .get(name)
                    .and_then(|item| file_stat(item, &from.join(name)))
                    .is_some_and(|stat| source_matches(&stat, entry, row));
                let proved = file_stat(item, &copy)
                    .filter(|stat| source_unchanged && copy_matches(stat, entry, row));
                let Some(stat) = proved else {
                    delete(&copy)?;
                    return Ok(None);
                };
                Ok(Some((
                    entry.path.as_str(),
                    Some(StatCacheEntry {
                        mtime_ns: row.mtime_ns,
                        ctime_ns: stat.ctime_ns,
                        size: stat.size,
                        blob_hash: entry.blob_hash.clone(),
                    }),
                )))
            })
            .filter_map(Result::transpose)
            .collect::<Result<_>>()?;
        if plan.whole {
            for entry in &plan.links {
                let copy = to.join(leaf(entry));
                if fs::symlink_metadata(&copy).is_err() {
                    continue;
                }
                if link_matches(ctx, entry, &copy) {
                    in_place.push((entry.path.as_str(), None));
                } else {
                    delete(&copy)?;
                }
            }
        }
        let below: Vec<InPlace<'m>> = plan
            .dirs
            .par_iter()
            .map(|(name, sub)| {
                let copy = to.join(name);
                match fs::symlink_metadata(&copy) {
                    Ok(md) if md.is_dir() => {}
                    Ok(_) => {
                        delete(&copy)?;
                        return Ok(InPlace::new());
                    }
                    Err(_) => return Ok(InPlace::new()),
                }
                verify_dir(ctx, sub, &from.join(name), &copy)
            })
            .collect::<Result<_>>()?;
        in_place.extend(below.into_iter().flatten());
        Ok(in_place)
    }

    fn by_name(items: &[dir_listing::Entry]) -> HashMap<&std::ffi::OsStr, &dir_listing::Entry> {
        items
            .iter()
            .map(|item| (item.name.as_os_str(), item))
            .collect()
    }

    /// Delete one path of the new checkout, whatever it is.
    fn delete(path: &PathBuf) -> Result<()> {
        if fs::symlink_metadata(path)?.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
            let dir = tempfile::TempDir::new().unwrap();
            for (path, content) in files {
                let path = dir.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            dir
        }

        /// A copy that gained a path, and one whose source changed after the
        /// walk, between planning and cloning.
        #[test]
        fn changes_between_the_walk_and_the_clone_do_not_survive() {
            let source = dir_with(&[("d/a", "aaa"), ("d/b", "bbb")]);
            let oak = tempfile::TempDir::new().unwrap();
            crate::commands::init::run(oak.path(), false).unwrap();
            let repo = crate::resolve::resolve(oak.path()).unwrap().open().unwrap();
            let hash = |text: &str| repo.hash_blob_content(text.as_bytes());
            let mut rows = HashMap::new();
            let mut entries = Vec::new();
            for (path, text) in [("d/a", "aaa"), ("d/b", "bbb")] {
                use std::os::unix::fs::PermissionsExt;
                let full = source.path().join(path);
                fs::set_permissions(&full, fs::Permissions::from_mode(0o644)).unwrap();
                let (key, row) =
                    crate::commands::commit::stat_cache_upsert(path, &full, &hash(text)).unwrap();
                rows.insert(key, row);
                entries.push(ManifestEntry {
                    path: path.into(),
                    blob_hash: hash(text),
                    mode: FileMode::Regular,
                });
            }
            let mut tracked = TrackedDir::default();
            entries.iter().for_each(|entry| tracked.insert(entry));
            let target = tempfile::TempDir::new().unwrap();
            fs::create_dir(target.path().join(".oak")).unwrap();
            let made = fs::symlink_metadata(target.path().join(".oak")).unwrap();
            let ctx = Context {
                repo: repo.as_ref(),
                rows: &rows,
                dev: made.dev(),
                dir_mode: made.mode() & 0o7777,
                unsupported: Unsupported::new(false),
            };
            let mut plan = plan_dir(&ctx, &tracked, source.path()).unwrap();
            assert_eq!(plan.dirs[0].1.whole, cfg!(target_vendor = "apple"));
            plan.whole = false;

            fs::write(source.path().join("d/a"), "new").unwrap();
            fs::write(source.path().join("d/secret"), "x").unwrap();
            fs::create_dir(source.path().join("d/more")).unwrap();
            fs::write(source.path().join("d/more/secret"), "x").unwrap();

            fill_dir(&ctx, &plan, source.path(), target.path());
            let kept = verify_dir(&ctx, &plan, source.path(), target.path()).unwrap();
            let paths: Vec<&str> = kept.iter().map(|(path, _)| *path).collect();
            let copy = target.path().join("d");
            assert!(!copy.join("a").exists());
            assert!(!copy.join("secret").exists());
            assert!(!copy.join("more").exists());
            if ctx.unsupported.load(Ordering::Relaxed) {
                return; // no clones on this file system
            }
            assert_eq!(paths, ["d/b"]);
            assert_eq!(fs::read_to_string(copy.join("b")).unwrap(), "bbb");
        }
    }
}
