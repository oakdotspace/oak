//! Bounds and integrity regressions for remote diff hydration and remote file
//! inspect, contributed by independent QA (QA-L6) and adopted as-is.
use oak_core::{
    Branch, Commit, FileMode, Hash, Manifest, ManifestEntry, MetadataKey, Repository,
    SqliteRepository,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

struct Fx {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    repo: SqliteRepository,
    server: MockServer,
    main: Commit,
    feature: Commit,
}

/// files: (path, main bytes, feature bytes, feature mode)
async fn fixture(files: &[(String, Vec<u8>, Vec<u8>, FileMode)]) -> Fx {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    std::fs::create_dir(root.join(".oak")).unwrap();
    let repo = SqliteRepository::open(&root.join(".oak/oak.db")).unwrap();
    let mut commits: Vec<Commit> = Vec::new();
    for (name, feature) in [("main", false), ("feature", true)] {
        let manifest = Manifest::new(
            files
                .iter()
                .map(|(p, m, f, mode)| ManifestEntry {
                    path: p.clone(),
                    blob_hash: oak_core::hash_bytes(if feature { f } else { m }),
                    mode: if feature { *mode } else { FileMode::Regular },
                })
                .collect(),
        );
        repo.store_manifest(&manifest).unwrap();
        let commit = Commit::with_timestamp(
            name.into(),
            commits.first().map(|c| c.hash.clone()),
            None,
            manifest.hash,
            "qa".into(),
            None,
            vec![],
            chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        )
        .unwrap();
        repo.store_commit(&commit).unwrap();
        repo.store_branch(&Branch::new(
            name.into(),
            None,
            (name == "feature").then(|| "main".into()),
        ))
        .unwrap();
        repo.set_branch_head(name, &commit.hash).unwrap();
        commits.push(commit);
    }
    repo.set_current_branch("main").unwrap();
    let server = MockServer::start().await;
    for (key, value) in [
        (MetadataKey::RemoteUrl, server.uri()),
        (MetadataKey::RepoOwner, "oak".into()),
        (MetadataKey::RepoName, "oak".into()),
    ] {
        repo.set_metadata(key, &value).unwrap();
    }
    Mock::given(method("GET"))
        .and(path("/api/oak/oak/branches"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"branches":[
            {"name":"feature","head":commits[1].hash.to_string(),"parent_branch":"main"},
            {"name":"main","head":commits[0].hash.to_string()}]})),
        )
        .mount(&server)
        .await;
    let feature = commits.pop().unwrap();
    let main = commits.pop().unwrap();
    Fx {
        _temp: temp,
        root,
        repo,
        server,
        main,
        feature,
    }
}

#[derive(Clone)]
struct Raw {
    /// "/api/oak/oak/raw/{head}/{path}" -> bytes
    map: Arc<HashMap<String, Vec<u8>>>,
    hits: Arc<Mutex<usize>>,
}
impl Respond for Raw {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        *self.hits.lock().unwrap() += 1;
        match self.map.get(request.url.path()) {
            Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
            None => ResponseTemplate::new(404),
        }
    }
}

impl Fx {
    async fn serve(&self, files: &[(String, Vec<u8>, Vec<u8>, FileMode)]) -> Arc<Mutex<usize>> {
        let mut map = HashMap::new();
        for (p, m, f, _) in files {
            map.insert(
                format!("/api/oak/oak/raw/{}/{p}", self.main.hash),
                m.clone(),
            );
            map.insert(
                format!("/api/oak/oak/raw/{}/{p}", self.feature.hash),
                f.clone(),
            );
        }
        let hits = Arc::new(Mutex::new(0));
        Mock::given(method("GET"))
            .and(path_regex("^/api/oak/oak/raw/.*"))
            .respond_with(Raw {
                map: Arc::new(map),
                hits: hits.clone(),
            })
            .mount(&self.server)
            .await;
        hits
    }
    fn refs_unchanged(&self) {
        assert_eq!(
            self.repo.get_branch_head("feature").unwrap(),
            Some(self.feature.hash.clone())
        );
        assert_eq!(
            self.repo.get_branch_head("main").unwrap(),
            Some(self.main.hash.clone())
        );
        assert_eq!(
            self.repo.get_current_branch_name().unwrap().as_deref(),
            Some("main")
        );
    }
}

async fn inspect(fx: &Fx, at: &str, file: &str, max: u64) -> (bool, serde_json::Value) {
    oak_cli::output::begin_capture();
    let result = oak_cli::commands::file::inspect_remote(&fx.root, at, file, max, true).await;
    let captured = oak_cli::output::end_capture();
    let verified = result.unwrap();
    (verified, serde_json::from_str(captured.trim()).unwrap())
}

#[tokio::test]
async fn qa_inspect_empty_symlink_and_oversize() {
    let files = vec![
        (
            "empty.txt".to_string(),
            b"x\n".to_vec(),
            Vec::new(),
            FileMode::Regular,
        ),
        (
            "link".to_string(),
            b"x\n".to_vec(),
            b"../../etc/passwd".to_vec(),
            FileMode::Symlink,
        ),
        (
            "big.txt".to_string(),
            b"x\n".to_vec(),
            vec![b'a'; 4096],
            FileMode::Regular,
        ),
    ];
    let fx = fixture(&files).await;
    let hits = fx.serve(&files).await;

    let (ok, empty) = inspect(&fx, "feature", "empty.txt", 1 << 20).await;
    eprintln!("empty = {empty}");
    assert!(ok);
    assert_eq!(empty["verified_size"], 0);
    assert_eq!(empty["content"], "");
    assert_eq!(
        *hits.lock().unwrap(),
        0,
        "canonical empty needs no raw read"
    );

    let (ok, link) = inspect(&fx, "feature", "link", 1 << 20).await;
    eprintln!("link = {link}");
    assert!(ok);
    assert_eq!(link["mode"], "Symlink");
    assert_eq!(link["content"], "../../etc/passwd");

    let (ok, big) = inspect(&fx, "feature", "big.txt", 100).await;
    eprintln!("big = {big}");
    assert!(!ok);
    assert_eq!(big["status"], "budget_exceeded");
    assert!(big.get("content").is_none());
    assert!(!fx
        .repo
        .has_blob(&oak_core::hash_bytes(&vec![b'a'; 4096]))
        .unwrap());

    // At the maximum --max-bytes the recommendation must not loop.
    let (_, big_max) = inspect(&fx, "feature", "big.txt", 268_435_456).await;
    assert_eq!(big_max["status"], "verified");

    let (ok, dir) = inspect(&fx, &fx.feature.hash.to_string(), "../big.txt", 1 << 20).await;
    assert!(!ok);
    assert_eq!(dir["status"], "path_missing");
    fx.refs_unchanged();
    let _ = Hash::from_hex(&fx.main.hash.to_string());
}
