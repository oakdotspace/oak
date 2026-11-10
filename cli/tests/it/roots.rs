//! `oak root` against a fake roots API that behaves like oak-web's
//! (`server::api::roots` + `root_content`): a linear head CAS on push, pulls
//! that return the head commit and only the trees `since` doesn't reach, and
//! blobs by hash. Covers the round trip between two checkouts, sending only
//! new content, `head_moved`, three-way pulls and conflicts, the checkout
//! ignoring `me/`, and the list/show/create/archive wrappers.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use oak_core::protocol::TreeData;
use oak_core::{Blob, MetadataKey, Repository, SqliteRepository, Tree, TreeEntryKind};
use serde_json::{json, Value};
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Default)]
struct RootsState {
    head: Option<String>,
    /// hash → (parent, manifest, wire commit)
    commits: HashMap<String, (Option<String>, String, Value)>,
    trees: HashMap<String, Tree>,
    blobs: HashMap<String, Vec<u8>>,
    /// Blob hashes each push carried, in order.
    pushed_blobs: Vec<Vec<String>>,
    archived: bool,
    /// `POST roots {"kind":"personal"}` calls.
    personal_posts: usize,
}

impl RootsState {
    fn root_json(&self) -> Value {
        json!({
            "name": "~tester",
            "kind": "personal",
            "owner": { "type": "user", "username": "tester" },
            "write_mode": "direct",
            "head": self.head,
            "created_at": "2026-11-09T00:00:00Z",
            "archived_at": if self.archived { json!("2026-11-09T01:00:00Z") } else { Value::Null },
            "access": "write",
            "can_archive": true,
        })
    }

    fn closure(&self, manifest: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        let mut stack = vec![manifest.to_string()];
        while let Some(h) = stack.pop() {
            let Some(tree) = self.trees.get(&h) else {
                continue;
            };
            if !out.insert(h) {
                continue;
            }
            for e in &tree.entries {
                if e.kind == TreeEntryKind::Tree {
                    stack.push(e.hash.to_string());
                }
            }
        }
        out
    }

    fn blobs_of(&self, manifest: &str) -> Vec<String> {
        self.closure(manifest)
            .iter()
            .flat_map(|t| self.trees[t].entries.iter())
            .filter(|e| e.kind == TreeEntryKind::Blob)
            .map(|e| e.hash.to_string())
            .collect()
    }
}

fn refusal(status: u16, code: &str, error: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({ "error": error, "code": code }))
}

struct FakeRoots(Arc<Mutex<RootsState>>);

impl Respond for FakeRoots {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut st = self.0.lock().unwrap();
        let path = urlencoding::decode(req.url.path()).unwrap().into_owned();
        let rest = path.strip_prefix("/api/acme/web/roots").unwrap();
        let query: HashMap<String, String> = req.url.query_pairs().into_owned().collect();
        let method = req.method.as_str();
        match (method, rest) {
            ("GET", "") => ResponseTemplate::new(200).set_body_json(json!({
                "roots": [st.root_json()],
                "personal": "~tester",
            })),
            ("POST", "") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["kind"], "personal");
                st.personal_posts += 1;
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "root": st.root_json(), "created": false }))
            }
            ("GET", "/~tester") => ResponseTemplate::new(200).set_body_json(st.root_json()),
            ("DELETE", "/~tester") => {
                st.archived = true;
                ResponseTemplate::new(200).set_body_json(st.root_json())
            }
            ("POST", "/~tester/push") if st.archived => refusal(404, "not_found", "Not found"),
            ("POST", "/~tester/push") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let expected = body["expected_head"].as_str().map(str::to_string);
                if expected != st.head {
                    return refusal(409, "head_moved", "the root moved since you last pulled");
                }
                let mut sent = Vec::new();
                for b in body["blobs"].as_array().unwrap() {
                    let content: Vec<u8> = serde_json::from_value(b["content"].clone()).unwrap();
                    let hash = Blob::new(content.clone()).hash.to_string();
                    assert_eq!(b["hash"].as_str().unwrap(), hash);
                    assert!(content.len() <= 4 * 1024 * 1024);
                    sent.push(hash.clone());
                    st.blobs.insert(hash, content);
                }
                st.pushed_blobs.push(sent);
                for t in body["trees"].as_array().unwrap() {
                    let td: TreeData = serde_json::from_value(t.clone()).unwrap();
                    let tree = oak_core::protocol::tree_data_to_core(&td).unwrap();
                    st.trees.insert(tree.hash.to_string(), tree);
                }
                let mut parent = expected;
                for c in body["commits"].as_array().unwrap() {
                    assert_eq!(c["branch_name"], "~tester");
                    let cd: oak_core::protocol::CommitData =
                        serde_json::from_value(c.clone()).unwrap();
                    let commit = oak_core::protocol::commit_data_to_core(&cd).unwrap();
                    assert_eq!(commit.parent_hash.map(|h| h.to_string()), parent);
                    let manifest = commit.manifest_hash.to_string();
                    // Every blob the tree names must now be held.
                    let empty = Blob::new(Vec::new()).hash.to_string();
                    for blob in st.blobs_of(&manifest) {
                        if blob != empty && !st.blobs.contains_key(&blob) {
                            return refusal(422, "missing_blob", &format!("blob {blob} missing"));
                        }
                    }
                    let hash = commit.hash.to_string();
                    st.commits
                        .insert(hash.clone(), (parent.clone(), manifest, c.clone()));
                    parent = Some(hash);
                }
                let previous = st.head.clone();
                st.head = parent.clone();
                ResponseTemplate::new(200).set_body_json(json!({
                    "root": "~tester",
                    "head": parent,
                    "previous_head": previous,
                    "commits": body["commits"].as_array().unwrap().len(),
                }))
            }
            ("GET", "/~tester/pull") => {
                let Some(head) = st.head.clone() else {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "root": "~tester", "commits": [], "trees": [], "blobs": [], "complete": true
                    }));
                };
                let since = query.get("since").cloned();
                if let Some(s) = &since {
                    if !st.commits.contains_key(s) {
                        return refusal(422, "invalid_since", "since isn't a commit of this root");
                    }
                }
                let skip = since
                    .as_ref()
                    .map(|s| st.closure(&st.commits[s].1))
                    .unwrap_or_default();
                let (commits, trees) = if since.as_deref() == Some(head.as_str()) {
                    (vec![], vec![])
                } else {
                    let manifest = st.commits[&head].1.clone();
                    let trees: Vec<Value> = st
                        .closure(&manifest)
                        .difference(&skip)
                        .map(|h| {
                            serde_json::to_value(oak_core::protocol::tree_to_wire(&st.trees[h]))
                                .unwrap()
                        })
                        .collect();
                    (vec![st.commits[&head].2.clone()], trees)
                };
                ResponseTemplate::new(200).set_body_json(json!({
                    "root": "~tester",
                    "head": head,
                    "commits": commits,
                    "trees": trees,
                    "blobs": [],
                    "complete": true,
                }))
            }
            ("GET", blob) if blob.starts_with("/~tester/blobs/") => {
                let hash = blob.trim_start_matches("/~tester/blobs/");
                match st.blobs.get(hash) {
                    Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                    None if hash == Blob::new(Vec::new()).hash.as_str() => {
                        ResponseTemplate::new(200).set_body_bytes(Vec::<u8>::new())
                    }
                    None => refusal(404, "not_found", "Not found"),
                }
            }
            _ => refusal(404, "not_found", "Not found"),
        }
    }
}

fn oak(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(args)
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env("OAK_AUTHOR", "tester")
        .env("OAK_WATCH", "0")
        .env("HOME", home)
        .env_remove("OAK_API_KEY")
        .env_remove("OAK_REMOTE")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("oak binary should run")
}

fn ok_json(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stdout)))
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: std::path::PathBuf,
    a: std::path::PathBuf,
    b: std::path::PathBuf,
    state: Arc<Mutex<RootsState>>,
    _server: MockServer,
}

/// Two linked acme/web checkouts against one fake roots server.
async fn fixture() -> Fixture {
    let server = MockServer::start().await;
    let state = Arc::new(Mutex::new(RootsState::default()));
    Mock::given(path_regex(r"^/api/acme/web/roots"))
        .respond_with(FakeRoots(state.clone()))
        .mount(&server)
        .await;
    let temp = tempfile::TempDir::new().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut dirs = Vec::new();
    for name in ["a", "b"] {
        let dir = temp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let init = oak(&dir, &home, &["init", "."]);
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let repo = SqliteRepository::open(&dir.join(".oak").join("oak.db")).unwrap();
        repo.set_metadata(MetadataKey::RemoteUrl, &server.uri())
            .unwrap();
        repo.set_metadata(MetadataKey::RepoOwner, "acme").unwrap();
        repo.set_metadata(MetadataKey::RepoName, "web").unwrap();
        dirs.push(dir);
    }
    let b = dirs.pop().unwrap();
    let a = dirs.pop().unwrap();
    Fixture {
        _temp: temp,
        home,
        a,
        b,
        state,
        _server: server,
    }
}

#[tokio::test]
async fn push_then_pull_round_trips_and_sends_only_new_content() {
    let f = fixture().await;

    // First pull of an empty personal root: me/ appears and is ignored.
    let doc = ok_json(&oak(&f.a, &f.home, &["root", "pull", "--json"]));
    assert_eq!(doc["root"], "~tester");
    assert_eq!(doc["ignored_by_checkout"], "me");
    assert!(doc["head"].is_null());
    assert!(f.a.join("me/.oakroot").is_file());
    assert_eq!(
        std::fs::read_to_string(f.a.join(".oak/root-dirs")).unwrap(),
        "me\n"
    );

    std::fs::create_dir_all(f.a.join("me/bin")).unwrap();
    std::fs::write(f.a.join("me/notes.md"), "# notes\n").unwrap();
    std::fs::write(f.a.join("me/bin/run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    std::fs::write(f.a.join("me/empty.txt"), "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            f.a.join("me/bin/run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }

    let doc = ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));
    assert_eq!(doc["pushed"], true);
    assert_eq!(doc["blobs_sent"], 2, "the empty file's blob is never sent");
    let head = doc["head"].as_str().unwrap().to_string();
    assert_eq!(f.state.lock().unwrap().head.as_deref(), Some(head.as_str()));

    // The checkout never sees me/.
    let status = ok_json(&oak(&f.a, &f.home, &["status", "--json"]));
    let changes = status["changes"].as_array().unwrap();
    assert!(
        changes
            .iter()
            .all(|c| !c["path"].as_str().unwrap().starts_with("me")),
        "me/ leaked into the checkout: {changes:?}"
    );

    // Nothing changed: nothing to push.
    let doc = ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));
    assert_eq!(doc["pushed"], false);

    // Another checkout pulls the same files.
    let doc = ok_json(&oak(&f.b, &f.home, &["root", "pull", "--json"]));
    assert_eq!(doc["head"], head.as_str());
    assert_eq!(
        std::fs::read_to_string(f.b.join("me/notes.md")).unwrap(),
        "# notes\n"
    );
    assert_eq!(std::fs::read(f.b.join("me/empty.txt")).unwrap(), b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.b.join("me/bin/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "executable bit survives the round trip");
    }

    // Edit one file from inside the root directory: only its blob is sent.
    std::fs::write(f.b.join("me/notes.md"), "# notes\nmore\n").unwrap();
    let doc = ok_json(&oak(&f.b.join("me"), &f.home, &["root", "push", "--json"]));
    assert_eq!(doc["pushed"], true);
    assert_eq!(doc["blobs_sent"], 1);
    assert_eq!(doc["changed_files"], 1);

    // A deletes nothing locally and pulls the edit; a file removed upstream
    // is removed here.
    std::fs::remove_file(f.b.join("me/bin/run.sh")).unwrap();
    ok_json(&oak(&f.b, &f.home, &["root", "push", "--json"]));
    let doc = ok_json(&oak(&f.a, &f.home, &["root", "pull", "--json"]));
    assert_eq!(doc["written"], json!(["notes.md"]));
    assert_eq!(doc["deleted"], json!(["bin/run.sh"]));
    assert!(
        !f.a.join("me/bin").exists(),
        "emptied directories are pruned"
    );
    assert_eq!(
        std::fs::read_to_string(f.a.join("me/notes.md")).unwrap(),
        "# notes\nmore\n"
    );
    assert_eq!(f.state.lock().unwrap().pushed_blobs.len(), 3);
}

#[tokio::test]
async fn a_stale_push_says_pull_and_pull_keeps_local_edits() {
    let f = fixture().await;
    std::fs::create_dir_all(f.a.join("me")).unwrap();
    std::fs::write(f.a.join("me/a.txt"), "a1\n").unwrap();
    std::fs::write(f.a.join("me/b.txt"), "b1\n").unwrap();
    ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));
    ok_json(&oak(&f.b, &f.home, &["root", "pull", "--json"]));

    // B moves the root.
    std::fs::write(f.b.join("me/a.txt"), "a2\n").unwrap();
    ok_json(&oak(&f.b, &f.home, &["root", "push", "--json"]));

    // A edits a different file and pushes: head_moved, exit 5.
    std::fs::write(f.a.join("me/b.txt"), "b2\n").unwrap();
    let out = oak(&f.a, &f.home, &["root", "push", "--json"]);
    assert_eq!(out.status.code(), Some(5));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"]["code"], "head_moved");
    assert!(doc["error"]["recommended_next_commands"][0]
        .as_str()
        .unwrap()
        .starts_with("oak root pull"));

    // Pull takes B's a.txt and keeps A's b.txt; then the push lands.
    let doc = ok_json(&oak(&f.a, &f.home, &["root", "pull", "--json"]));
    assert_eq!(doc["written"], json!(["a.txt"]));
    assert_eq!(doc["kept_local"], json!(["b.txt"]));
    assert_eq!(
        std::fs::read_to_string(f.a.join("me/a.txt")).unwrap(),
        "a2\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.a.join("me/b.txt")).unwrap(),
        "b2\n"
    );
    let doc = ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));
    assert_eq!(doc["pushed"], true);
}

#[tokio::test]
async fn a_file_changed_on_both_sides_refuses_the_pull_until_forced() {
    let f = fixture().await;
    std::fs::create_dir_all(f.a.join("me")).unwrap();
    std::fs::write(f.a.join("me/a.txt"), "base\n").unwrap();
    ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));
    ok_json(&oak(&f.b, &f.home, &["root", "pull", "--json"]));
    std::fs::write(f.b.join("me/a.txt"), "theirs\n").unwrap();
    ok_json(&oak(&f.b, &f.home, &["root", "push", "--json"]));

    std::fs::write(f.a.join("me/a.txt"), "mine\n").unwrap();
    let out = oak(&f.a, &f.home, &["root", "pull", "--json"]);
    assert_eq!(out.status.code(), Some(5));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"]["code"], "root_conflict");
    assert_eq!(doc["error"]["conflict_paths"], json!(["a.txt"]));
    assert_eq!(
        std::fs::read_to_string(f.a.join("me/a.txt")).unwrap(),
        "mine\n"
    );

    let doc = ok_json(&oak(&f.a, &f.home, &["root", "pull", "--force", "--json"]));
    assert_eq!(doc["overwritten_conflicts"], json!(["a.txt"]));
    assert_eq!(
        std::fs::read_to_string(f.a.join("me/a.txt")).unwrap(),
        "theirs\n"
    );
}

#[tokio::test]
async fn pushing_without_state_to_a_root_with_history_asks_for_a_pull() {
    let f = fixture().await;
    std::fs::create_dir_all(f.a.join("me")).unwrap();
    std::fs::write(f.a.join("me/a.txt"), "a\n").unwrap();
    ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));

    std::fs::create_dir_all(f.b.join("me")).unwrap();
    std::fs::write(f.b.join("me/a.txt"), "other\n").unwrap();
    let out = oak(&f.b, &f.home, &["root", "push", "--json"]);
    assert_eq!(out.status.code(), Some(5));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"]["code"], "pull_required");
}

#[tokio::test]
async fn list_show_create_and_archive_wrap_the_api() {
    let f = fixture().await;

    let doc = ok_json(&oak(&f.a, &f.home, &["root", "list", "--json"]));
    assert_eq!(doc["personal"], "~tester");
    assert_eq!(doc["roots"][0]["name"], "~tester");

    let out = oak(&f.a, &f.home, &["root", "list"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("* ~tester"));

    let doc = ok_json(&oak(&f.a, &f.home, &["root", "create", "--json"]));
    assert_eq!(doc["created"], false);
    assert_eq!(doc["root"]["kind"], "personal");

    let doc = ok_json(&oak(&f.a, &f.home, &["root", "show", "tester", "--json"]));
    assert_eq!(doc["write_mode"], "direct");

    // Archiving needs --yes off a terminal, and never calls the server first.
    let out = oak(&f.a, &f.home, &["root", "archive", "~tester"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--yes"));
    assert!(!f.state.lock().unwrap().archived);

    let doc = ok_json(&oak(
        &f.a,
        &f.home,
        &["root", "archive", "~tester", "--yes", "--json"],
    ));
    assert!(doc["archived_at"].is_string());

    let out = oak(&f.a, &f.home, &["root", "show", "nobody"]);
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Not found"));
}

#[tokio::test]
async fn pushing_an_archived_root_fails_instead_of_minting_a_new_one() {
    let f = fixture().await;
    std::fs::create_dir_all(f.a.join("me")).unwrap();
    std::fs::write(f.a.join("me/a.txt"), "a\n").unwrap();
    ok_json(&oak(&f.a, &f.home, &["root", "push", "--json"]));
    let posts = f.state.lock().unwrap().personal_posts;
    f.state.lock().unwrap().archived = true;

    std::fs::write(f.a.join("me/a.txt"), "b\n").unwrap();
    let out = oak(&f.a, &f.home, &["root", "push"]);
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("archived"));
    assert_eq!(
        f.state.lock().unwrap().personal_posts,
        posts,
        "a directory that already holds the root never asks for a personal root"
    );
}
