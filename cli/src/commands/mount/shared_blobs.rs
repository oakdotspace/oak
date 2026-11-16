//! Blob content shared by every mount of the same repo.
//!
//! Each mount keeps its own `cache.db`, but a cold read first looks in a
//! per-repo store under `<mounts_root>/repo-cache/<remote>/<owner>/<repo>/`
//! that survives `oak mount end`:
//!
//! - `blobs.db`: blob *content* written by whichever mount fetched it first
//!   (see [`SharedBlobs`]), so two mounts reading the same unmodified file
//!   fetch it from the server once.
//! - `fetch-locks/<xx>`: flocks striped by blob-hash prefix, held while a
//!   mount fetches blobs so a concurrent mount waits and reuses the result
//!   instead of fetching the same bytes in parallel.
//!
//! The directory is still called `repo-cache` so mounts keep the blobs (and
//! share fetch locks with) older binaries. Those also left `cache.db`,
//! `sizes-*.json` and `lock` there for a remount fast path that has since
//! been removed; nothing reads them now.

use std::fs;
use std::path::PathBuf;

use oak_core::{Blob, Hash, Repository, Result, SqliteRepository};

use super::state;

/// Flatten an arbitrary string (remote URL, owner, repo) into a single safe
/// path component, mirroring `spawn::log_path_for`'s slug scheme.
fn sanitize_component(s: &str) -> String {
    let slug: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if slug.is_empty() {
        "-".to_string()
    } else {
        slug
    }
}

/// Directory holding the shared store for one repo. Lives next to the
/// per-mount state dirs (whose names are uuids, so `repo-cache` can't
/// collide) and is never touched by `oak mount end`.
fn shared_dir(remote_url: &str, owner: &str, repo: &str) -> Result<PathBuf> {
    Ok(state::mounts_root()?
        .join("repo-cache")
        .join(sanitize_component(remote_url))
        .join(sanitize_component(owner))
        .join(sanitize_component(repo)))
}

/// Blob content shared across every mount of one repo.
///
/// Each mount still keeps its own `cache.db` (pull, commit and push read
/// blobs from it), but a cold read consults this store before the network,
/// and whatever a mount fetches is published back here. Blobs are
/// content-addressed and re-verified against their hash when adopted, so a
/// hit can never serve the wrong bytes; any store error degrades to a plain
/// per-mount fetch rather than failing the read.
pub struct SharedBlobs {
    dir: PathBuf,
    db: SqliteRepository,
}

/// Number of hex characters of the blob hash that pick a fetch-lock stripe
/// (256 stripes). Fine enough that unrelated reads in two mounts rarely
/// queue behind each other, coarse enough to keep the lock files few.
const FETCH_LOCK_PREFIX: usize = 2;

impl SharedBlobs {
    /// Open (creating if needed) the shared store for the mount's repo.
    pub fn open(remote_url: &str, owner: &str, repo: &str) -> Result<Self> {
        let dir = shared_dir(remote_url, owner, repo)?;
        fs::create_dir_all(&dir)?;
        let db = SqliteRepository::open_relaxed(&dir.join("blobs.db"))?;
        Ok(Self { dir, db })
    }

    /// The shared store for `cfg`'s repo, or `None` (with a warning) when it
    /// can't be opened — mounts then fetch on their own, as before.
    pub fn for_mount(cfg: &state::MountConfig) -> Option<std::sync::Arc<Self>> {
        // Tests that don't point the mounts root at a temp dir must not write
        // into the real `~/.oak/mounts`.
        #[cfg(test)]
        if !state::has_mounts_root_override() {
            return None;
        }
        match Self::open(&cfg.remote_url, &cfg.owner, &cfg.repo) {
            Ok(shared) => Some(std::sync::Arc::new(shared)),
            Err(e) => {
                tracing::warn!(
                    ?e,
                    "mount: shared blob store unavailable; fetching per mount"
                );
                None
            }
        }
    }

    fn fetch_lock_path(&self, hash: &Hash) -> PathBuf {
        let prefix: String = hash.as_str().chars().take(FETCH_LOCK_PREFIX).collect();
        self.dir
            .join("fetch-locks")
            .join(sanitize_component(&prefix))
    }

    /// Make every blob in `hashes` present in the mount's `cache`: first from
    /// the shared store, then from the server. The fetch runs under the
    /// stripe locks of the hashes it covers, so a second mount asking for the
    /// same blob meanwhile waits, then adopts it here instead of refetching.
    pub async fn ensure_local(
        &self,
        cache: &SqliteRepository,
        remote_url: &str,
        owner: &str,
        repo: &str,
        token: Option<&str>,
        hashes: &[Hash],
    ) -> Result<()> {
        let mut missing = Vec::new();
        for hash in hashes {
            if !cache.has_blob(hash)? {
                missing.push(hash.clone());
            }
        }
        missing.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        missing.dedup_by(|a, b| a.as_str() == b.as_str());
        let missing = self.adopt(cache, missing);
        if missing.is_empty() {
            return Ok(());
        }

        // Sorted, so concurrent fetchers always lock stripes in one order
        // and can't deadlock. flock blocks, so take it off the async worker.
        let mut lock_paths: Vec<PathBuf> =
            missing.iter().map(|h| self.fetch_lock_path(h)).collect();
        lock_paths.sort();
        lock_paths.dedup();
        let _locks = match tokio::task::spawn_blocking(move || {
            lock_paths
                .iter()
                .map(|p| state::acquire_lock(p))
                .collect::<Result<Vec<_>>>()
        })
        .await
        {
            Ok(Ok(locks)) => locks,
            Ok(Err(e)) => {
                tracing::warn!(?e, "mount: shared fetch lock unavailable; fetching anyway");
                Vec::new()
            }
            Err(e) => {
                tracing::warn!(?e, "mount: shared fetch lock task failed; fetching anyway");
                Vec::new()
            }
        };

        // Another mount may have fetched some of these while we waited.
        let missing = self.adopt(cache, missing);
        if missing.is_empty() {
            return Ok(());
        }
        super::super::blob_fetch::ensure_blobs_local(
            cache, remote_url, owner, repo, token, &missing,
        )
        .await?;
        if let Err(e) = self.publish(cache, &missing) {
            tracing::warn!(?e, "mount: could not share fetched blobs with other mounts");
        }
        Ok(())
    }

    /// Copy each of `hashes` the shared store holds into `cache`, returning
    /// the ones it doesn't (or couldn't serve intact).
    fn adopt(&self, cache: &SqliteRepository, hashes: Vec<Hash>) -> Vec<Hash> {
        hashes
            .into_iter()
            .filter(|hash| match self.adopt_one(cache, hash) {
                Ok(adopted) => !adopted,
                Err(e) => {
                    tracing::warn!(?e, %hash, "mount: shared blob unusable; refetching");
                    true
                }
            })
            .collect()
    }

    fn adopt_one(&self, cache: &SqliteRepository, hash: &Hash) -> Result<bool> {
        let Some(blob) = self.db.get_blob(hash)? else {
            return Ok(false);
        };
        let verified = crate::commands::pull::verify_blob_content(blob.content, hash)?;
        cache.store_blob(&Blob {
            hash: hash.clone(),
            size: verified.content.len() as u64,
            content: verified.content,
        })?;
        Ok(true)
    }

    /// Publish freshly fetched blobs from `cache` into the shared store, in
    /// one transaction so a directory prefetch costs one fsync.
    fn publish(&self, cache: &SqliteRepository, hashes: &[Hash]) -> Result<()> {
        let bulk = crate::commands::BulkTxn::begin(&self.db)?;
        for hash in hashes {
            if let Some(blob) = cache.get_blob(hash)? {
                self.db.store_blob(&blob)?;
            }
        }
        bulk.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn shared_blob_with_wrong_bytes_is_refetched_not_served() {
        let root = TempDir::new().unwrap();
        state::set_mounts_root(root.path().to_path_buf());
        let shared = SharedBlobs::open("https://x", "o", "r").unwrap();

        let good = oak_core::hash_bytes(b"real content");
        let bogus = oak_core::hash_bytes(b"other content");
        // A corrupted row: `bogus`'s hash over the wrong bytes.
        shared
            .db
            .store_blob(&Blob {
                hash: bogus.clone(),
                content: b"tampered".to_vec(),
                size: 8,
            })
            .unwrap();
        shared
            .db
            .store_blob(&Blob {
                hash: good.clone(),
                content: b"real content".to_vec(),
                size: 12,
            })
            .unwrap();

        let mount_dir = TempDir::new().unwrap();
        let cache = SqliteRepository::open_relaxed(&mount_dir.path().join("cache.db")).unwrap();
        let rest = shared.adopt(&cache, vec![good.clone(), bogus.clone()]);

        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].as_str(), bogus.as_str());
        assert_eq!(
            cache.get_blob(&good).unwrap().unwrap().content,
            b"real content"
        );
        assert!(cache.get_blob(&bogus).unwrap().is_none());
    }

    #[test]
    fn sanitize_component_flattens_urls() {
        assert_eq!(sanitize_component("https://oak.space"), "https---oak-space");
        assert_eq!(sanitize_component(""), "-");
        assert_eq!(sanitize_component("owner"), "owner");
    }
}
