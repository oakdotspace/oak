//! `oak import`: publish a git repository's history as a new Oak repository
//! on the server, one window at a time, without building a full local Oak
//! copy first.
//!
//! `oak init --import-git` followed by `oak push` converts the whole history
//! into a local Oak store and then sends it as one operation. For a large
//! repository that means a local store several times the size of git's packs,
//! and an operation larger than the server takes in one go. This command
//! instead converts a window of history into a small scratch store, uploads
//! it, moves the server's `main` to the window's last commit, and drops the
//! uploaded file content before the next window. Disk use stays bounded by
//! one window, and an interrupted import resumes where `main` stopped.
//!
//! Windows end on `main`'s first-parent line (see
//! [`git_clone::mainline_groups`]), so every window's last commit descends
//! from everything before it: the server sees a series of pushes that each
//! extend `main`, which it accepts while the repository has no other branch.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use gix::ObjectId;
use oak_core::{Branch, Hash, MetadataKey, OakError, Repository, Result, SqliteRepository};

use crate::commands::access::RepoTarget;
use crate::commands::git_clone::{self, ImportReport, TreeConversion};
use crate::commands::push::{self, ImportWindow, RemoteRepoPreflight};
use crate::output;
use crate::transfer::TransferSession;

/// Default window limits. A window closes at the first first-parent commit
/// that reaches any of them, so a single large merge can exceed them.
pub const DEFAULT_WINDOW_COMMITS: usize = 1000;
pub const DEFAULT_WINDOW_TREES: usize = 50_000;

/// What to import, and where to.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// A git working tree or bare repository.
    pub git_path: PathBuf,
    /// `ORG/REPO` on the server.
    pub repo: String,
    pub remote: String,
    /// Scratch directory; defaults to one under the user cache directory.
    pub scratch: Option<PathBuf>,
    pub window_commits: usize,
    pub window_bytes: u64,
    pub window_trees: usize,
    /// Convert the history and report what would be sent, without
    /// contacting the server.
    pub dry_run: bool,
    /// Stop after this many commits (dry runs only), for measuring.
    pub max_commits: Option<usize>,
}

/// Wall time spent in each phase, in seconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportTimings {
    /// Reading the commit graph and ordering it into windows.
    pub history: f64,
    /// Converting git objects into Oak objects.
    pub convert: f64,
    /// Waiting on the server: uploads and publications.
    pub upload: f64,
}

/// What an import did.
#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub repo: String,
    pub remote: String,
    pub head: Option<Hash>,
    /// Commits in the git history.
    pub total_commits: usize,
    /// Commits already on the server when this run started (a resume).
    pub resumed_commits: usize,
    /// Commits this run published.
    pub published_commits: usize,
    pub windows: usize,
    pub blobs: usize,
    pub blob_bytes: u64,
    pub trees: usize,
    pub elapsed_secs: f64,
    pub timings: ImportTimings,
    pub dry_run: bool,
    pub report: ImportReport,
    /// Where the git-to-Oak commit map was kept (`GIT_OID OAK_HASH` per
    /// line, in publication order), once a real import finishes.
    pub commit_map: Option<PathBuf>,
}

impl ImportOutcome {
    pub fn to_json(&self) -> serde_json::Value {
        let mut report = self.report.to_json();
        report["imported_commit_count"] = serde_json::json!(self.total_commits);
        serde_json::json!({
            "repo": self.repo,
            "remote": self.remote,
            "head": self.head.as_ref().map(Hash::as_str),
            "total_commit_count": self.total_commits,
            "resumed_commit_count": self.resumed_commits,
            "published_commit_count": self.published_commits,
            "window_count": self.windows,
            "uploaded_blob_count": self.blobs,
            "uploaded_blob_bytes": self.blob_bytes,
            "uploaded_tree_count": self.trees,
            "elapsed_seconds": (self.elapsed_secs * 10.0).round() / 10.0,
            "dry_run": self.dry_run,
            "phase_seconds": {
                "history": (self.timings.history * 10.0).round() / 10.0,
                "convert": (self.timings.convert * 10.0).round() / 10.0,
                "upload": (self.timings.upload * 10.0).round() / 10.0,
            },
            "git_import": report,
            "commit_map": self.commit_map.as_ref().map(|path| path.display().to_string()),
            "recommended_next_commands": [format!("oak clone {} --shallow", self.repo)],
        })
    }
}

/// Identity of an import, kept in its scratch directory so a resume can't
/// mix two different imports.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ImportState {
    git_path: String,
    head: String,
    remote: String,
    repo: String,
}

const STATE_FILE: &str = "import.json";
const MAP_FILE: &str = "published.map";
const PENDING_FILE: &str = "pending.map";

/// The default scratch directory for importing into `repo` on `remote`.
pub fn default_scratch_dir(remote: &str, repo: &str) -> Result<PathBuf> {
    let base = dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".cache")))
        .ok_or_else(|| {
            OakError::Config("can't find a cache directory; pass --scratch DIR".to_string())
        })?;
    let host = remote
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let slug: String = format!("{host}-{repo}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    Ok(base.join("oak").join("import").join(slug))
}

/// Where a finished import keeps its commit map: beside the scratch
/// directory, which is removed.
fn commit_map_path(scratch: &Path) -> PathBuf {
    let name = scratch
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "import".to_string());
    scratch.with_file_name(format!("{name}.commits"))
}

/// Git commits this import has published, in order, with their Oak hashes.
#[derive(Default)]
struct PublishedMap {
    order: Vec<ObjectId>,
    hashes: HashMap<ObjectId, Hash>,
}

impl PublishedMap {
    fn read_lines(path: &Path) -> Result<Vec<(ObjectId, Hash)>> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut lines = Vec::new();
        for line in std::io::BufReader::new(file).lines() {
            let line = line?;
            let Some((oid, hash)) = line.split_once(' ') else {
                continue;
            };
            let oid = ObjectId::from_hex(oid.as_bytes())
                .map_err(|e| OakError::Config(format!("{}: {e}", path.display())))?;
            lines.push((oid, Hash(hash.to_string())));
        }
        Ok(lines)
    }

    fn load(scratch: &Path) -> Result<Self> {
        let mut map = PublishedMap::default();
        for (oid, hash) in Self::read_lines(&scratch.join(MAP_FILE))? {
            map.insert(oid, hash);
        }
        Ok(map)
    }

    fn insert(&mut self, oid: ObjectId, hash: Hash) {
        if self.hashes.insert(oid, hash).is_none() {
            self.order.push(oid);
        }
    }

    fn tip(&self) -> Option<&Hash> {
        self.order.last().and_then(|oid| self.hashes.get(oid))
    }

    fn write_lines(path: &Path, lines: &[(ObjectId, Hash)], append: bool) -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(append)
            .write(true)
            .truncate(!append)
            .open(path)?;
        let mut buf = String::with_capacity(lines.len() * 110);
        for (oid, hash) in lines {
            buf.push_str(&format!("{oid} {hash}\n"));
        }
        file.write_all(buf.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    /// Record a window about to be published, so a crash after the server
    /// accepted it but before [`PublishedMap::promote_pending`] still knows
    /// what `main` points at.
    fn write_pending(scratch: &Path, lines: &[(ObjectId, Hash)]) -> Result<()> {
        Self::write_lines(&scratch.join(PENDING_FILE), lines, false)
    }

    fn promote_pending(&mut self, scratch: &Path) -> Result<()> {
        let pending = Self::read_lines(&scratch.join(PENDING_FILE))?;
        Self::write_lines(&scratch.join(MAP_FILE), &pending, true)?;
        for (oid, hash) in pending {
            self.insert(oid, hash);
        }
        fs::remove_file(scratch.join(PENDING_FILE))?;
        Ok(())
    }

    /// Settle a window left pending by an interrupted run: keep it when the
    /// server's `main` is its tip, drop it otherwise.
    fn settle_pending(&mut self, scratch: &Path, server_head: Option<&Hash>) -> Result<()> {
        let pending = Self::read_lines(&scratch.join(PENDING_FILE))?;
        if pending.is_empty() {
            let _ = fs::remove_file(scratch.join(PENDING_FILE));
            return Ok(());
        }
        if pending.last().map(|(_, hash)| hash) == server_head {
            self.promote_pending(scratch)
        } else {
            fs::remove_file(scratch.join(PENDING_FILE))?;
            Ok(())
        }
    }
}

fn progress_line(done: usize, total: usize, bytes: u64, started: Instant, dry_run: bool) -> String {
    let elapsed = started.elapsed().as_secs_f64();
    let pct = if total == 0 {
        100.0
    } else {
        done as f64 * 100.0 / total as f64
    };
    let (verb, sent) = if dry_run {
        ("Converted", "of new file content")
    } else {
        ("Published", "of file content uploaded")
    };
    format!(
        "{verb} {done}/{total} commits ({pct:.1}%), {} {sent}, {}",
        human_bytes(bytes),
        human_duration(elapsed)
    )
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn human_duration(secs: f64) -> String {
    let secs = secs.round() as u64;
    if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Import the git history at `options.git_path` into `options.repo`.
pub async fn run(options: &ImportOptions) -> Result<ImportOutcome> {
    let started = Instant::now();
    let (owner, name) = super::parse_owner_repo(&options.repo).map_err(|err| {
        OakError::InvalidArgument(format!(
            "Invalid --repo value '{}'. Use ORG/REPO. {err}",
            options.repo
        ))
    })?;
    let spec = format!("{owner}/{name}");
    let remote = options.remote.trim_end_matches('/').to_string();
    let api_key = super::credentials::effective_token(&remote);

    let git = git_clone::open_git(&options.git_path)?;
    let head = git
        .head()
        .map_err(|e| OakError::Git(e.to_string()))?
        .try_into_peeled_id()
        .map_err(|e| OakError::Git(format!("can't resolve HEAD: {e}")))?
        .map(|id| id.detach())
        .ok_or_else(|| {
            OakError::InvalidArgument(format!(
                "the git repository at {} has no commits to import",
                options.git_path.display()
            ))
        })?;
    let shallow: std::collections::HashSet<ObjectId> = git
        .shallow_commits()
        .map_err(|e| OakError::Git(e.to_string()))?
        .map(|commits| commits.iter().copied().collect())
        .unwrap_or_default();

    // The scratch directory holds this import's identity, its published
    // map, and a small Oak store for one window at a time.
    let scratch = match &options.scratch {
        Some(dir) => dir.clone(),
        None if options.dry_run => {
            let dir = default_scratch_dir(&remote, &spec)?;
            dir.with_file_name(format!(
                "{}-dry-run",
                dir.file_name().unwrap_or_default().to_string_lossy()
            ))
        }
        None => default_scratch_dir(&remote, &spec)?,
    };
    let state = ImportState {
        git_path: crate::pathutil::canonicalize(&options.git_path)
            .unwrap_or_else(|_| options.git_path.clone())
            .display()
            .to_string(),
        head: head.to_string(),
        remote: remote.clone(),
        repo: spec.clone(),
    };
    fs::create_dir_all(&scratch)?;
    let state_path = scratch.join(STATE_FILE);
    match fs::read(&state_path) {
        Ok(bytes) => {
            let existing: ImportState = serde_json::from_slice(&bytes)
                .map_err(|e| OakError::Config(format!("{}: {e}", state_path.display())))?;
            if existing != state {
                return Err(OakError::InvalidArgument(format!(
                    "{} holds a different import ({} at {} into {}); finish it, or delete that directory to start over",
                    scratch.display(),
                    existing.git_path,
                    existing.head,
                    existing.repo
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if fs::read_dir(&scratch)?.next().is_some() {
                return Err(OakError::InvalidArgument(format!(
                    "scratch directory {} isn't empty and holds no import; pass an empty or new --scratch directory",
                    scratch.display()
                )));
            }
            crate::atomic_file::write_atomic(
                &state_path,
                serde_json::to_vec_pretty(&state).map_err(|e| OakError::Config(e.to_string()))?,
            )?;
        }
        Err(e) => return Err(e.into()),
    }

    // The server side: create the repository, or find how far a previous
    // run got. A dry run never contacts the server.
    let client = crate::http::api_client();
    let (server_head, mut published) = if options.dry_run {
        (None, PublishedMap::default())
    } else {
        server_state(&client, &remote, &spec, api_key.as_deref(), &scratch).await?
    };
    // Read before anything is uploaded: a window sends its file contents
    // before the commits that say where they belong.
    let encrypted: Vec<String> = match RepoTarget::for_endpoint(&remote, &spec, api_key.as_deref())
    {
        Some(target) if !options.dry_run => crate::crypt_state::fetch(&target)
            .await?
            .into_iter()
            .map(|path| path.path)
            .collect(),
        _ => Vec::new(),
    };
    let resumed_commits = published.order.len();

    output::info(&format!(
        "Reading the git history of {} at {}, to publish as main...",
        git_clone::check_importable(&options.git_path)?.source,
        options.git_path.display()
    ));
    let history_started = Instant::now();
    let git_clone::MainlineGroups {
        order,
        ends,
        octopus_only,
    } = git_clone::mainline_groups(&git, head, &shallow)?;
    let history_secs = history_started.elapsed().as_secs_f64();
    let total = order.len();

    // Skip the groups a previous run published.
    let mut group = 0usize;
    let mut next = 0usize;
    while group < ends.len() && published.hashes.contains_key(&order[ends[group] - 1]) {
        next = ends[group];
        group += 1;
    }
    if order[..next]
        .iter()
        .any(|oid| !published.hashes.contains_key(oid))
    {
        return Err(OakError::InvalidArgument(format!(
            "{} doesn't match this git history; delete it to start over",
            scratch.display()
        )));
    }
    if resumed_commits > 0 {
        output::info(&format!(
            "Resuming: {next}/{total} commits are already on {spec}"
        ));
    }

    // One small Oak store, reused window after window.
    let oak_dir = scratch.join(".oak");
    fs::create_dir_all(&oak_dir)?;
    let db_path = oak_dir.join("oak.db");
    let store = SqliteRepository::open(&db_path)?;
    if resumed_commits > 0 && !options.dry_run {
        // Trees from before the interruption are on the server, and nothing
        // reads them back: the converter starts from an empty memory of
        // converted trees and rebuilds what it needs. A scratch store from an
        // older CLI may hold many gigabytes of them.
        store.clear_trees_and_vacuum()?;
    }
    store.set_metadata(MetadataKey::RepoName, &name)?;
    if store.get_branch(oak_core::DEFAULT_BRANCH)?.is_none() {
        store.store_branch(&Branch::new(
            oak_core::DEFAULT_BRANCH.to_string(),
            None,
            None,
        ))?;
    }

    // Conversion runs on its own thread, a window or two ahead of the
    // uploads, so the CPU work of window N+1 overlaps the network work of
    // window N.
    let uploaded: std::sync::Arc<std::sync::Mutex<Uploaded>> = Default::default();
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Result<ConvertedWindow>>(1);
    let producer = {
        let job = ConversionJob {
            sync: git.clone().into_sync(),
            db_path: db_path.clone(),
            order,
            ends,
            group,
            next,
            shallow,
            commit_map: published.hashes.clone(),
            window_commits: options.window_commits,
            window_bytes: options.window_bytes,
            window_trees: options.window_trees,
            max_commits: options.max_commits.filter(|_| options.dry_run),
            uploaded: uploaded.clone(),
        };
        std::thread::Builder::new()
            .name("oak-import-convert".into())
            .spawn(move || job.run(sender))
            .map_err(|e| OakError::Io(std::io::Error::other(e)))?
    };

    let mut expected_head = server_head;
    let mut check_remote_blobs = resumed_commits > 0;
    let mut outcome = ImportOutcome {
        repo: spec.clone(),
        remote: remote.clone(),
        head: expected_head.clone(),
        total_commits: total,
        resumed_commits: next,
        published_commits: 0,
        windows: 0,
        blobs: 0,
        blob_bytes: 0,
        trees: 0,
        elapsed_secs: 0.0,
        timings: ImportTimings {
            history: history_secs,
            ..ImportTimings::default()
        },
        dry_run: options.dry_run,
        report: ImportReport::default(),
        commit_map: None,
    };
    // Every window passes here before any of it is sent.
    let admit = |window: Result<ConvertedWindow>| -> Result<ConvertedWindow> {
        let window = window?;
        crate::crypt_state::refuse_plain_trees(&store, window.commits.iter(), &encrypted)?;
        Ok(window)
    };
    let mut failure: Option<OakError> = None;
    // The next window, received early so its blobs could go up while this
    // one published, and what that upload sent.
    let mut lookahead: Option<(
        Result<ConvertedWindow>,
        Option<Result<push::ImportWindowSent>>,
    )> = None;
    loop {
        let (window, preloaded) = match lookahead.take() {
            Some(next) => next,
            None => match receiver.recv().await {
                Some(window) => (admit(window), None),
                None => break,
            },
        };
        let window = match window {
            Ok(window) => window,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        outcome.timings.convert += window.convert_secs;
        let tip = window.commits.last().map(|commit| commit.hash.clone());
        let window_commits = window.commits.len();
        let blob_hashes: Vec<Hash> = window
            .fresh
            .blobs
            .iter()
            .map(|(hash, _)| hash.clone())
            .collect();
        let fresh_bytes: u64 = window.fresh.blobs.iter().map(|(_, size)| size).sum();
        let fresh_trees = window.fresh.trees.len();
        let tree_hashes: Vec<Hash> = window.fresh.trees.clone();
        output::vlog(&format!(
            "import: window {} has {window_commits} commits, {fresh_trees} new trees, {} new blobs ({fresh_bytes} bytes, {} only in history), converted in {:.1}s ({:.1}s prefetching blobs){}",
            outcome.windows + 1,
            blob_hashes.len(),
            window.fresh.history_only.len(),
            window.convert_secs,
            window.prefetch_secs,
            if preloaded.is_some() { ", blobs already sent" } else { "" }
        ));
        if options.dry_run {
            outcome.blobs += blob_hashes.len();
            outcome.blob_bytes += fresh_bytes;
            outcome.trees += fresh_trees;
        } else {
            let upload_started = Instant::now();
            PublishedMap::write_pending(&scratch, &window.lines)?;
            let window_start = window.next - window_commits;
            // This window's blobs: sent already, while the previous window
            // published, or now.
            let blobs_sent = match preloaded {
                Some(result) => result,
                None => {
                    let transfer = TransferSession::new();
                    let result = push::upload_import_blobs(
                        &store,
                        &remote,
                        &spec,
                        api_key.as_deref(),
                        expected_head.clone(),
                        window.fresh.blobs.clone(),
                        &window.fresh.history_only,
                        check_remote_blobs,
                        &transfer,
                    )
                    .await;
                    transfer.finish_progress();
                    result
                }
            };
            let blobs_sent = match blobs_sent {
                Ok(sent) => sent,
                Err(error) => {
                    failure = Some(window_error(error, &spec, window_start, total));
                    break;
                }
            };
            // Publish this window's trees and commits; if the next window is
            // already converted, send its blobs at the same time. Blobs are
            // content-addressed and move no head, so they don't depend on
            // this publication, and a failure here leaves them as harmless
            // unreferenced content that a resume checks for.
            let next = receiver.try_recv().ok().map(&admit);
            let publish_transfer = TransferSession::new();
            let publish = push::publish_import_window(
                &store,
                &scratch,
                &remote,
                &spec,
                api_key.as_deref(),
                expected_head.clone(),
                ImportWindow {
                    commits: window.commits,
                    blobs: Vec::new(),
                    trees: window.fresh.trees,
                    check_remote_blobs: false,
                },
                &publish_transfer,
            );
            let published_window = match next {
                Some(Ok(next_window)) if !overlap_disabled() => {
                    let next_transfer = TransferSession::new();
                    let next_blobs = push::upload_import_blobs(
                        &store,
                        &remote,
                        &spec,
                        api_key.as_deref(),
                        tip.clone(),
                        next_window.fresh.blobs.clone(),
                        &next_window.fresh.history_only,
                        false,
                        &next_transfer,
                    );
                    let (published_window, next_sent) = tokio::join!(publish, next_blobs);
                    next_transfer.finish_progress();
                    lookahead = Some((Ok(next_window), Some(next_sent)));
                    published_window
                }
                Some(next) => {
                    lookahead = Some((next, None));
                    publish.await
                }
                None => publish.await,
            };
            publish_transfer.finish_progress();
            let sent = match published_window {
                Ok(sent) => sent,
                Err(error) => {
                    failure = Some(window_error(error, &spec, window_start, total));
                    break;
                }
            };
            published.promote_pending(&scratch)?;
            outcome.timings.upload += upload_started.elapsed().as_secs_f64();
            outcome.blobs += blobs_sent.blobs;
            outcome.blob_bytes += blobs_sent.blob_bytes;
            outcome.trees += sent.trees;
        }
        // The server has this window's file content and trees (or, in a dry
        // run, they were only being measured): the converter may drop them
        // locally. Trees are most of a long history's scratch store (6.5 GB
        // a quarter of the way through Linux); the converter remembers which
        // git trees it converted in memory, not by reading them back.
        {
            let mut done = uploaded.lock().expect("uploaded list poisoned");
            done.blobs.extend(blob_hashes);
            done.trees.extend(tree_hashes);
        }
        expected_head = tip;
        check_remote_blobs = false;
        outcome.windows += 1;
        outcome.published_commits += window_commits;
        output::info(&progress_line(
            window.next,
            total,
            outcome.blob_bytes,
            started,
            options.dry_run,
        ));
        // Test hook: stop as an interruption would, after N windows.
        if std::env::var("OAK_TEST_IMPORT_STOP_AFTER_WINDOWS")
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
            == Some(outcome.windows)
            && window.next < total
        {
            failure = Some(window_error(
                OakError::Server("stopped by OAK_TEST_IMPORT_STOP_AFTER_WINDOWS".into()),
                &spec,
                window.next,
                total,
            ));
            break;
        }
    }
    // Stop the converter (it notices the closed channel) and collect what it
    // found along the way.
    drop(receiver);
    let report = producer
        .join()
        .map_err(|_| OakError::Io(std::io::Error::other("the conversion thread panicked")))?;
    if let Some(error) = failure {
        return Err(error);
    }
    let mut report = report?;
    report.commits = total;
    report.octopus_only_commits = octopus_only;
    outcome.head = expected_head;
    outcome.report = report;
    outcome.elapsed_secs = started.elapsed().as_secs_f64();

    // Everything is on the server; the scratch store has done its job. The
    // git-to-Oak commit map is worth keeping (to check the import, or to
    // translate commit ids found in messages and tools), so it moves next to
    // the scratch directory before that goes.
    drop(store);
    if !options.dry_run {
        let kept = commit_map_path(&scratch);
        match fs::rename(scratch.join(MAP_FILE), &kept) {
            Ok(()) => outcome.commit_map = Some(kept),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => output::warning(&format!(
                "Couldn't keep the commit map at {}: {e}",
                kept.display()
            )),
        }
    }
    if scratch.join(STATE_FILE).exists() {
        if let Err(e) = fs::remove_dir_all(&scratch) {
            output::warning(&format!(
                "Couldn't remove the scratch directory {}: {e}",
                scratch.display()
            ));
        }
    }
    Ok(outcome)
}

/// Blobs and trees the server holds, which the converter drops from the
/// scratch store before its next window.
#[derive(Default)]
struct Uploaded {
    blobs: Vec<Hash>,
    trees: Vec<Hash>,
}

/// `OAK_IMPORT_SERIAL_UPLOAD=1` sends each window's blobs only after the
/// previous window published: a baseline for measuring the overlap.
fn overlap_disabled() -> bool {
    std::env::var("OAK_IMPORT_SERIAL_UPLOAD").is_ok_and(|v| v == "1")
}

/// One converted window, handed from the converter thread to the uploader.
struct ConvertedWindow {
    commits: Vec<oak_core::Commit>,
    lines: Vec<(ObjectId, Hash)>,
    fresh: git_clone::FreshObjects,
    /// Index into the history just past this window.
    next: usize,
    convert_secs: f64,
    /// Of `convert_secs`, the parallel blob prefetch.
    prefetch_secs: f64,
}

/// Everything the converter thread owns.
struct ConversionJob {
    sync: gix::ThreadSafeRepository,
    db_path: PathBuf,
    order: Vec<ObjectId>,
    ends: Vec<usize>,
    group: usize,
    next: usize,
    shallow: std::collections::HashSet<ObjectId>,
    commit_map: HashMap<ObjectId, Hash>,
    window_commits: usize,
    window_bytes: u64,
    window_trees: usize,
    max_commits: Option<usize>,
    /// Blobs the server now holds, to drop from the scratch store.
    uploaded: std::sync::Arc<std::sync::Mutex<Uploaded>>,
}

impl ConversionJob {
    /// Convert windows until the history ends or the receiver goes away,
    /// returning what the import left out.
    fn run(
        self,
        sender: tokio::sync::mpsc::Sender<Result<ConvertedWindow>>,
    ) -> Result<ImportReport> {
        let mut report = ImportReport {
            shallow: !self.shallow.is_empty(),
            ..ImportReport::default()
        };
        // The history's last commit is git's HEAD.
        if let Some(head) = self.order.last() {
            report.describe_git(&self.sync.to_thread_local(), *head, &self.order)?;
        }
        if let Err(error) = self.convert(&sender, &mut report) {
            let _ = sender.blocking_send(Err(error));
        }
        Ok(report)
    }

    fn convert(
        mut self,
        sender: &tokio::sync::mpsc::Sender<Result<ConvertedWindow>>,
        report: &mut ImportReport,
    ) -> Result<()> {
        let mut git = self.sync.to_thread_local();
        git.object_cache_size_if_unset(git_clone::OBJECT_CACHE_BYTES);
        let store = SqliteRepository::open(&self.db_path)?;
        let mut importer = store.bulk_importer(usize::MAX)?;
        // A scratch store: a crash costs at most a re-conversion.
        importer.skip_fsync()?;
        // `OAK_IMPORT_SERIAL=1` converts the way `oak init --import-git` did
        // before parallel prefetch (one core): a baseline for measuring.
        let serial = std::env::var("OAK_IMPORT_SERIAL").is_ok_and(|v| v == "1");
        // Blobs stay compressed in the scratch store: the compression runs on
        // every core during the prefetch, and the rows are a third the size
        // to write (and to checkpoint out of the WAL).
        let mut ctx = TreeConversion::new(&git, report, true);
        // The files of the history's last tree stay objects of their own;
        // files only earlier commits name are sent to be packed.
        if let Some(last) = self.order.last() {
            let final_tree = git_clone::commit_tree_ids(&git, &[*last])?;
            ctx.keep_tree_loose(final_tree[0])?;
        }
        let mut group = self.group;
        let mut next = self.next;
        let limit = self.max_commits.map_or(self.order.len(), |max| {
            (self.next + max).min(self.order.len())
        });
        while group < self.ends.len() && next < limit {
            let started = Instant::now();
            // Drop the content of windows the server now holds.
            let done = std::mem::take(&mut *self.uploaded.lock().expect("uploaded list poisoned"));
            if !done.blobs.is_empty() || !done.trees.is_empty() {
                importer.flush()?;
                store.delete_blob_rows(&done.blobs)?;
                store.delete_tree_rows(&done.trees)?;
            }

            // Prefetch the blobs of about one window's worth of commits on
            // every core; whatever this window doesn't use carries over.
            let ahead = self.ends[group..]
                .iter()
                .position(|&end| end - next >= self.window_commits)
                .map_or(self.order.len(), |i| self.ends[group + i]);
            let roots = git_clone::commit_tree_ids(
                &git,
                &self.order[next..ahead.min(limit.max(next + 1))],
            )?;
            let prefetch_started = Instant::now();
            if !serial {
                ctx.prefetch_blobs(&self.sync, &roots, &mut importer)?;
            }
            let prefetch_secs = prefetch_started.elapsed().as_secs_f64();

            // Convert whole groups until the window is full.
            let mut commits = Vec::new();
            let mut lines = Vec::new();
            let mut last_flush = Instant::now();
            while group < self.ends.len() {
                for &oid in &self.order[next..self.ends[group]] {
                    let commit = git_clone::convert_commit(
                        &mut ctx,
                        oid,
                        &self.shallow,
                        &self.commit_map,
                        &mut importer,
                    )?;
                    self.commit_map.insert(oid, commit.hash.clone());
                    lines.push((oid, commit.hash.clone()));
                    commits.push(commit);
                }
                next = self.ends[group];
                group += 1;
                // Keep write transactions short: the uploader writes to the
                // same store between requests.
                if last_flush.elapsed() > std::time::Duration::from_millis(250) {
                    importer.flush()?;
                    last_flush = Instant::now();
                }
                let (bytes, trees) = ctx.fresh_size();
                if commits.len() >= self.window_commits
                    || bytes >= self.window_bytes
                    || trees >= self.window_trees
                    || next >= limit
                {
                    break;
                }
            }
            importer.flush()?;
            let window = ConvertedWindow {
                commits,
                lines,
                fresh: ctx.take_fresh(),
                next,
                convert_secs: started.elapsed().as_secs_f64(),
                prefetch_secs,
            };
            if sender.blocking_send(Ok(window)).is_err() {
                // The uploader stopped; nothing more to do.
                return Ok(());
            }
        }
        importer.finish()?;
        Ok(())
    }
}

/// Create the repository if needed and find how far an earlier run got:
/// the server's `main` head and this import's published map.
async fn server_state(
    client: &reqwest::Client,
    remote: &str,
    spec: &str,
    api_key: Option<&str>,
    scratch: &Path,
) -> Result<(Option<Hash>, PublishedMap)> {
    let client = client.clone();
    let remote = remote.to_string();
    let spec = spec.to_string();
    let api_key = api_key.map(str::to_string);

    if push::preflight_remote_repo(&client, &remote, &spec, api_key.as_deref()).await?
        == RemoteRepoPreflight::MissingWillCreate
    {
        push::create_remote_repo(&client, &remote, &spec, api_key.as_deref()).await?;
    }
    let server_head = push::fetch_remote_branch_head(
        &client,
        &remote,
        &spec,
        oak_core::DEFAULT_BRANCH,
        api_key.as_deref(),
    )
    .await?;
    // The server takes direct pushes to `main` only while no other branch
    // has a head, so a repository with any other branch is refused up front.
    if let Some(branch) = branch_with_history(&client, &remote, &spec, api_key.as_deref()).await? {
        return Err(OakError::InvalidArgument(format!(
            "{spec} already has history this import didn't write (branch '{branch}'); import into a new repository"
        )));
    }
    let mut published = PublishedMap::load(scratch)?;
    published.settle_pending(scratch, server_head.as_ref())?;
    match (&server_head, published.tip()) {
        (None, None) => {}
        (Some(server), Some(ours)) if server == ours => {}
        (None, Some(_)) => {
            return Err(OakError::InvalidArgument(format!(
                "{spec} has no history, but {} records an earlier import into it; delete that directory to start over",
                scratch.display()
            )))
        }
        (Some(_), _) => {
            return Err(OakError::InvalidArgument(format!(
                "{spec} already has history this import didn't write; import into a new repository"
            )))
        }
    }
    Ok((server_head, published))
}

/// A branch other than `main` that has a head on the server, if any.
async fn branch_with_history(
    client: &reqwest::Client,
    remote: &str,
    spec: &str,
    api_key: Option<&str>,
) -> Result<Option<String>> {
    #[derive(serde::Deserialize)]
    struct Row {
        name: String,
        head: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Listing {
        branches: Vec<Row>,
    }
    let mut request = client.get(format!("{remote}/api/{spec}/branches"));
    if let Some(key) = api_key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = request
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    let listing: Listing = response
        .json()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    Ok(listing
        .branches
        .into_iter()
        .find(|row| row.name != oak_core::DEFAULT_BRANCH && row.head.is_some())
        .map(|row| row.name))
}

/// A failed window leaves `main` at the last window that landed: say so, and
/// that running the same command again resumes from there.
/// Whether an import that stopped with `error` can carry on by itself: the
/// server's answer was lost or it failed transiently (a restart mid-window,
/// a dropped connection, a 5xx). A resume reads where `main` is and settles
/// the window that was in flight, so nothing is sent twice.
pub fn is_resumable(error: &OakError) -> bool {
    match error {
        OakError::PublicationUnconfirmed { .. } | OakError::Http(_) => true,
        OakError::Server(detail) => ["HTTP 500", "HTTP 502", "HTTP 503", "HTTP 504"]
            .iter()
            .any(|code| detail.contains(code)),
        _ => false,
    }
}

/// Times `oak import` resumes on its own before giving up.
pub const AUTO_RESUME_ATTEMPTS: u32 = 5;

fn window_error(error: OakError, spec: &str, done_after: usize, total: usize) -> OakError {
    let note = format!(
        "The import stopped before {done_after}/{total} commits; {spec}'s main is still at the last window that landed. Run the same `oak import` again to resume"
    );
    match error {
        OakError::Server(detail) => OakError::Server(format!("{detail}. {note}")),
        OakError::Http(detail) => OakError::Http(format!("{detail}. {note}")),
        OakError::InvalidArgument(detail) => OakError::InvalidArgument(format!("{detail}. {note}")),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(byte: u8) -> ObjectId {
        ObjectId::from_hex(format!("{byte:02x}").repeat(20).as_bytes()).unwrap()
    }

    fn hash(text: &str) -> Hash {
        Hash(text.to_string())
    }

    #[test]
    fn a_window_in_flight_is_kept_only_when_the_server_reached_its_tip() {
        let scratch = tempfile::tempdir().unwrap();
        let window = [(oid(1), hash("h1")), (oid(2), hash("h2"))];

        // The server's main is the window's tip: the crash came after it landed.
        PublishedMap::write_pending(scratch.path(), &window).unwrap();
        let mut landed = PublishedMap::load(scratch.path()).unwrap();
        assert!(landed.tip().is_none());
        landed
            .settle_pending(scratch.path(), Some(&hash("h2")))
            .unwrap();
        assert_eq!(landed.tip(), Some(&hash("h2")));
        assert!(!scratch.path().join(PENDING_FILE).exists());
        let reloaded = PublishedMap::load(scratch.path()).unwrap();
        assert_eq!(reloaded.order, vec![oid(1), oid(2)]);

        // Any other main means the window never landed: it is dropped, not
        // recorded, so those commits are converted and sent again.
        let mut other = PublishedMap::default();
        PublishedMap::write_pending(scratch.path(), &[(oid(3), hash("h3"))]).unwrap();
        other
            .settle_pending(scratch.path(), Some(&hash("elsewhere")))
            .unwrap();
        assert!(other.tip().is_none());
        assert!(!scratch.path().join(PENDING_FILE).exists());
        assert_eq!(PublishedMap::load(scratch.path()).unwrap().order.len(), 2);
    }

    #[test]
    fn a_missing_or_empty_pending_file_settles_quietly() {
        let scratch = tempfile::tempdir().unwrap();
        let mut map = PublishedMap::default();
        map.settle_pending(scratch.path(), None).unwrap();
        PublishedMap::write_pending(scratch.path(), &[]).unwrap();
        map.settle_pending(scratch.path(), Some(&hash("x")))
            .unwrap();
        assert!(!scratch.path().join(PENDING_FILE).exists());
        assert!(map.tip().is_none());
    }

    #[test]
    fn published_map_skips_blank_lines_and_refuses_a_corrupt_commit_id() {
        let scratch = tempfile::tempdir().unwrap();
        let good = format!("\n{} h1\n", oid(7));
        fs::write(scratch.path().join(MAP_FILE), good).unwrap();
        assert_eq!(
            PublishedMap::load(scratch.path()).unwrap().tip(),
            Some(&hash("h1"))
        );
        fs::write(scratch.path().join(MAP_FILE), "not-a-commit-id h1\n").unwrap();
        assert!(PublishedMap::load(scratch.path()).is_err());
    }

    #[test]
    fn only_lost_answers_and_server_restarts_resume_on_their_own() {
        assert!(is_resumable(&OakError::Http("connection reset".into())));
        assert!(is_resumable(&OakError::Server(
            "HTTP 503 Service Unavailable".into()
        )));
        assert!(!is_resumable(&OakError::Server(
            "HTTP 403 Forbidden".into()
        )));
        assert!(!is_resumable(&OakError::InvalidArgument("bad".into())));
    }

    #[test]
    fn progress_numbers_read_plainly() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1_000), "1.0 KB");
        assert_eq!(human_bytes(1_500_000), "1.5 MB");
        assert!(human_bytes(u64::MAX).ends_with(" TB"));
        assert_eq!(human_duration(59.4), "59s");
        assert_eq!(human_duration(61.0), "1m 01s");
        assert_eq!(human_duration(3_725.0), "1h 02m");
        let line = progress_line(0, 0, 0, Instant::now(), true);
        assert!(line.contains("0/0 commits (100.0%)"), "{line}");
    }
}
