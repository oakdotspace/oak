//! Local inspection and acquisition ergonomics (fb-451, fb-523, fb-68). Every
//! command here is local and read-only against the repository; `--output`
//! writes only a new path.
use oak_core::{FileMode, ManifestEntry, Repository, SqliteRepository};
use std::path::Path;
use std::process::{Command, Output};

fn oak(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak"))
        .current_dir(dir)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

struct Fixture {
    dir: tempfile::TempDir,
}

fn fixture(files: &[(&str, &[u8], FileMode)]) -> Fixture {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".oak")).unwrap();
    let repo = SqliteRepository::open(&dir.path().join(".oak/oak.db")).unwrap();
    let mut entries = Vec::new();
    for (path, content, mode) in files {
        entries.push(ManifestEntry {
            path: (*path).into(),
            blob_hash: repo.put_blob(content.to_vec()).unwrap(),
            mode: *mode,
        });
    }
    let tree = repo.put_manifest(entries).unwrap();
    let head = repo
        .put_commit(
            "main".into(),
            None,
            None,
            tree,
            "tester".into(),
            None,
            chrono::Utc::now(),
            vec![],
        )
        .unwrap();
    repo.set_head(&head).unwrap();
    Fixture { dir }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn file_inspect_output_writes_verified_logical_bytes_once() {
    let big = vec![b'z'; 200_000];
    let fx = fixture(&[("dir/big", &big, FileMode::Executable)]);
    let out_dir = tempfile::TempDir::new().unwrap();
    let target = out_dir.path().join("big.out");
    let target_arg = target.to_str().unwrap();
    let out = oak(
        fx.dir.path(),
        &[
            "doctor", "file", "--at", "HEAD", "dir/big", "--output", target_arg, "--json",
        ],
    );
    let value = json(&out);
    assert!(out.status.success(), "{value}");
    assert_eq!(std::fs::read(&target).unwrap(), big);
    assert_eq!(value["output"]["written"], true);
    assert_eq!(value["output"]["bytes"], 200_000);
    let evidence = &value["evidence"];
    assert_eq!(evidence["verified_size"], 200_000);
    assert_eq!(evidence["content_sha256"], sha256(&big));
    // Logical identity is separate from the (compressed) stored representation.
    assert_eq!(evidence["storage"]["codec"], "zstd");
    assert!(evidence["storage"]["stored_bytes"].as_u64().unwrap() < 200_000);
    // No temp file is left beside the output.
    assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 1);

    // Never overwrite.
    std::fs::write(&target, b"keep me").unwrap();
    let out = oak(
        fx.dir.path(),
        &[
            "doctor", "file", "--at", "HEAD", "dir/big", "--output", target_arg, "--json",
        ],
    );
    assert!(!out.status.success());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep me");

    // `..` resolves lexically against cwd: a relative path outside the
    // repository works (QA L4) ...
    std::fs::create_dir(fx.dir.path().join("sub")).unwrap();
    let outside = fx.dir.path().join("../w3c-lexical-out");
    let _ = std::fs::remove_file(&outside);
    let out = oak(
        &fx.dir.path().join("sub"),
        &[
            "doctor",
            "file",
            "--at",
            "HEAD",
            "dir/big",
            "--output",
            "../../w3c-lexical-out",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(std::fs::read(&outside).unwrap(), big);
    std::fs::remove_file(&outside).unwrap();
    // ... while any spelling that lands inside .oak is still refused.
    for bad in [
        ".oak/stolen".to_string(),
        "sub/../.oak/stolen".to_string(),
        fx.dir.path().join(".oak/stolen").display().to_string(),
    ] {
        let out = oak(
            fx.dir.path(),
            &[
                "doctor", "file", "--at", "HEAD", "dir/big", "--output", &bad, "--json",
            ],
        );
        assert_eq!(out.status.code(), Some(2), "{bad}");
    }
    assert!(!fx.dir.path().join(".oak/stolen").exists());
}

#[test]
fn file_inspect_output_is_never_created_for_unverified_content() {
    let fx = fixture(&[("f", b"payload bytes", FileMode::Regular)]);
    let conn = rusqlite::Connection::open(fx.dir.path().join(".oak/oak.db")).unwrap();
    conn.execute(
        "UPDATE blobs SET content=?1,codec=0 WHERE size=13",
        [b"tampered byte".as_slice()],
    )
    .unwrap();
    drop(conn);
    let out_dir = tempfile::TempDir::new().unwrap();
    let target = out_dir.path().join("f.out");
    let out = oak(
        fx.dir.path(),
        &[
            "doctor",
            "file",
            "--at",
            "HEAD",
            "f",
            "--output",
            target.to_str().unwrap(),
            "--json",
        ],
    );
    let value = json(&out);
    assert_eq!(out.status.code(), Some(1), "{value}");
    assert_eq!(value["evidence"]["status"], "corrupt");
    assert_eq!(value["output"]["written"], false);
    assert!(value["evidence"].get("content_sha256").is_none());
    assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);
}

#[test]
fn file_inspect_empty_blob_reports_implicit_storage() {
    let fx = fixture(&[("empty", b"", FileMode::Regular)]);
    let conn = rusqlite::Connection::open(fx.dir.path().join(".oak/oak.db")).unwrap();
    conn.execute("DELETE FROM blobs WHERE size=0", []).unwrap();
    drop(conn);
    let out = oak(
        fx.dir.path(),
        &["doctor", "file", "--at", "HEAD", "empty", "--json"],
    );
    let value = json(&out);
    assert!(out.status.success(), "{value}");
    assert_eq!(
        value["evidence"]["storage"]["representation"],
        "implicit_empty"
    );
    assert_eq!(value["evidence"]["content_sha256"], sha256(b""));
}

#[test]
fn environment_reports_presence_of_secrets_never_values() {
    let dir = tempfile::TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_oak"))
        .current_dir(dir.path())
        .env("OAK_API_KEY", "super-secret-token-value")
        .env("OAK_REMOTE", "https://user:pw@example.test/")
        .env("OAK_PROBE_TIMEOUT_SECS", "7")
        .env_remove("OAK_NO_UPDATE_CHECK")
        .args(["environment", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("super-secret-token-value"));
    assert!(!text.contains("pw@"));
    let value = json(&out);
    let var = |name: &str| {
        value["variables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .clone()
    };
    assert_eq!(var("OAK_API_KEY")["set"], true);
    assert!(var("OAK_API_KEY").get("value").is_none());
    assert_eq!(var("OAK_REMOTE")["value"], "https://example.test");
    assert_eq!(var("OAK_PROBE_TIMEOUT_SECS")["value"], "7");
    assert_eq!(var("OAK_DIFF_TOOL")["set"], false);
    for name in [
        "OAK_NO_UPDATE_CHECK",
        "OAK_REPO",
        "OAK_ALLOW_PARTIAL_CLONE",
        "OAK_TIMINGS",
    ] {
        var(name);
    }
    let check = &value["background_network"]["update_check"];
    assert_eq!(check["enabled"], true);
    assert_eq!(check["interval_secs"], 86_400);
    assert_eq!(check["timeout_secs"], 2);

    let out = oak(dir.path(), &["env", "--json"]);
    let value = json(&out);
    assert_eq!(
        value["background_network"]["update_check"]["enabled"],
        false
    );
    assert_eq!(
        value["background_network"]["update_check"]["disabled_by"],
        "OAK_NO_UPDATE_CHECK"
    );
}

// `dirs::home_dir` follows HOME only on unix.
#[cfg(unix)]
#[test]
fn environment_reports_the_one_release_line() {
    let home = tempfile::TempDir::new().unwrap();
    let env_json = || {
        json(
            &Command::new(env!("CARGO_BIN_EXE_oak"))
                .current_dir(home.path())
                .env("HOME", home.path())
                .env("OAK_NO_UPDATE_CHECK", "1")
                .env("OAK_URL", "https://releases.oak.test/")
                .args(["environment", "--json"])
                .output()
                .unwrap(),
        )
    };
    let assert_one_line = |value: &serde_json::Value| {
        let check = &value["background_network"]["update_check"];
        assert_eq!(check["channel"], "stable");
        assert_eq!(check["channel_file"], serde_json::Value::Null);
        assert_eq!(check["auto_update"], false);
        assert_eq!(
            check["endpoint"],
            "https://releases.oak.test/api/releases/latest"
        );
    };

    assert_one_line(&env_json());
    // A channel an older version saved is ignored.
    std::fs::create_dir_all(home.path().join(".config/oak")).unwrap();
    std::fs::write(
        home.path().join(".config/oak/update.json"),
        r#"{"channel":"nightly"}"#,
    )
    .unwrap();
    assert_one_line(&env_json());
}

/// `oak environment --json` with `HOME` (and optionally `XDG_CONFIG_HOME`)
/// pointed at a temp dir.
#[cfg(unix)]
fn environment_in(home: &Path, xdg: Option<&Path>) -> serde_json::Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oak"));
    cmd.current_dir(home)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env("OAK_NO_UPDATE_CHECK", "1")
        .args(["environment", "--json"]);
    if let Some(xdg) = xdg {
        cmd.env("XDG_CONFIG_HOME", xdg);
    }
    json(&cmd.output().unwrap())
}

/// An update-check state file that last checked at `at`.
#[cfg(unix)]
fn version_check_state(at: u64) -> String {
    format!(r#"{{"last_check":{at},"latest_known":null}}"#)
}

// Files older versions kept in ~/.oak move to ~/.config/oak the first time
// they're read, and ~/.oak goes once it's empty.
#[cfg(unix)]
#[test]
fn legacy_home_files_move_to_the_config_dir() {
    let home = tempfile::TempDir::new().unwrap();
    let legacy = home.path().join(".oak");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("version_check"), version_check_state(123)).unwrap();

    let value = environment_in(home.path(), None);
    let check = &value["background_network"]["update_check"];
    assert_eq!(check["last_check_unix"], 123);
    let moved = home.path().join(".config/oak/version_check");
    assert_eq!(check["state_file"], moved.display().to_string());
    assert_eq!(
        std::fs::read_to_string(&moved).unwrap(),
        version_check_state(123)
    );
    assert!(!legacy.exists(), "empty ~/.oak should be removed");
}

// The login an older version saved still signs the user in, however many
// commands look for it first, and stays readable by them alone.
#[cfg(unix)]
#[test]
fn a_login_in_the_legacy_home_moves_once_and_still_works() {
    use std::os::unix::fs::PermissionsExt;
    for _ in 0..5 {
        let home = tempfile::TempDir::new().unwrap();
        let legacy = home.path().join(".oak");
        std::fs::create_dir_all(&legacy).unwrap();
        let login = r#"[{"server":"http://127.0.0.1:9","token":"t","username":"someone"}]"#;
        std::fs::write(legacy.join("credentials"), login).unwrap();
        std::fs::set_permissions(
            legacy.join("credentials"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let commands: Vec<_> = (0..4)
            .map(|_| {
                Command::new(env!("CARGO_BIN_EXE_oak"))
                    .current_dir(home.path())
                    .env("HOME", home.path())
                    .env_remove("XDG_CONFIG_HOME")
                    .env_remove("OAK_API_KEY")
                    .env("OAK_REMOTE", "http://127.0.0.1:9")
                    .env("OAK_NO_UPDATE_CHECK", "1")
                    .args(["auth", "status", "--json"])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for command in commands {
            let status = json(&command.wait_with_output().unwrap());
            assert_eq!(
                status["credential"]["stored_username"], "someone",
                "{status}"
            );
        }
        let moved = home.path().join(".config/oak/credentials");
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), login);
        let mode = std::fs::metadata(&moved).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!legacy.exists());
    }
}

// Anything else in ~/.oak stays where it is, and a file already in the new
// place wins over a stale copy in the old one.
#[cfg(unix)]
#[test]
fn legacy_migration_keeps_unknown_files_and_prefers_the_new_copy() {
    let home = tempfile::TempDir::new().unwrap();
    let legacy = home.path().join(".oak");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("version_check"), version_check_state(1)).unwrap();
    std::fs::write(legacy.join("notes.txt"), "mine").unwrap();
    let config = home.path().join(".config/oak");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("version_check"), version_check_state(2)).unwrap();

    let value = environment_in(home.path(), None);
    assert_eq!(
        value["background_network"]["update_check"]["last_check_unix"],
        2
    );
    assert!(legacy.join("version_check").exists());
    assert!(legacy.join("notes.txt").exists());
}

// When HOME is a repository, its .oak/ is repository metadata, not old global
// state: nothing is moved out of it.
#[cfg(unix)]
#[test]
fn legacy_migration_never_touches_a_repository_at_home() {
    let home = tempfile::TempDir::new().unwrap();
    let legacy = home.path().join(".oak");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("oak.db"), b"x").unwrap();
    std::fs::write(legacy.join("version_check"), version_check_state(5)).unwrap();

    let value = environment_in(home.path(), None);
    assert_eq!(
        value["background_network"]["update_check"]["last_check_unix"],
        serde_json::Value::Null
    );
    assert!(legacy.join("version_check").exists());
    assert!(!home.path().join(".config/oak/version_check").exists());
}

// An absolute XDG_CONFIG_HOME replaces ~/.config.
#[cfg(unix)]
#[test]
fn xdg_config_home_moves_the_config_dir() {
    let home = tempfile::TempDir::new().unwrap();
    let xdg = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(xdg.path().join("oak")).unwrap();
    std::fs::write(xdg.path().join("oak/version_check"), version_check_state(7)).unwrap();

    let value = environment_in(home.path(), Some(xdg.path()));
    let check = &value["background_network"]["update_check"];
    assert_eq!(check["last_check_unix"], 7);
    assert_eq!(
        check["state_file"],
        xdg.path().join("oak/version_check").display().to_string()
    );
}

// ---------------------------------------------------------------- fb-68

#[test]
fn commit_on_a_detached_head_names_switch_c() {
    let fx = fixture(&[("a", b"a", FileMode::Regular)]);
    std::fs::write(fx.dir.path().join("a"), b"changed").unwrap();
    let out = oak(fx.dir.path(), &["commit", "--json"]);
    assert!(!out.status.success());
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("HEAD is detached"), "{text}");
    assert!(text.contains("oak switch -c"), "{text}");
    let value = json(&out);
    assert_eq!(value["error"]["code"], "invalid_argument");
    assert_eq!(
        value["error"]["recommended_next_commands"],
        serde_json::json!(["oak switch -c <name>"])
    );

    // `oak status` no longer stays silent on a detached HEAD (QA L5): stdout
    // stays porcelain, the note goes to stderr.
    let out = oak(fx.dir.path(), &["status"]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("HEAD is detached at"), "{stderr}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("detached"));
}

#[test]
fn environment_redacts_proxy_and_trusted_remote_credentials() {
    let dir = tempfile::TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_oak"))
        .current_dir(dir.path())
        .env("HTTPS_PROXY", "http://user:SEKRET1@proxy.test:3128")
        .env("all_proxy", "socks5://u:SEKRET2@socks.test:1080")
        .env("NO_PROXY", "localhost,.internal")
        .env(
            "OAK_TRUSTED_REMOTES",
            "https://a:SEKRET3@one.test, https://two.test/?k=SEKRET4",
        )
        .args(["environment", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("SEKRET"), "{text}");
    let value = json(&out);
    assert_eq!(value["coverage"], "oak_reads_plus_known_dependency_vars");
    let var = |name: &str| {
        value["variables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .clone()
    };
    assert_eq!(var("HTTPS_PROXY")["value"], "http://proxy.test:3128");
    assert_eq!(var("HTTPS_PROXY")["read_by"], "dependency");
    assert_eq!(var("all_proxy")["value"], "socks5://socks.test:1080");
    assert_eq!(var("NO_PROXY")["value"], "localhost,.internal");
    assert_eq!(
        var("OAK_TRUSTED_REMOTES")["value"],
        "https://one.test,https://two.test"
    );
    assert_eq!(var("OAK_REMOTE")["read_by"], "oak");
}

#[test]
fn clone_detached_rejects_branch_selection_before_network() {
    let dir = tempfile::TempDir::new().unwrap();
    let out = oak(
        dir.path(),
        &[
            "clone",
            "o/r",
            "d",
            "--detached",
            "--branch",
            "x",
            "--server",
            "http://127.0.0.1:9",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(!dir.path().join("d").exists());
}
