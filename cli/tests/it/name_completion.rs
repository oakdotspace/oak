//! Tab completion of org and repo names, end to end through the binary: the
//! shell scripts run `COMPLETE=<shell> oak -- <words>`, and the names come
//! from the cache in the config directory (or the server, when stale).

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A remote nothing listens on, so a fetch fails at once.
const DEAD_REMOTE: &str = "http://127.0.0.1:9";

fn complete(config: &Path, shell: &str, words: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_oak"))
        .arg("--")
        .args(words)
        .current_dir(config)
        .env("COMPLETE", shell)
        .env("XDG_CONFIG_HOME", config)
        .env("HOME", config)
        .env("OAK_REMOTE", DEAD_REMOTE)
        .env("OAK_NO_UPDATE_CHECK", "1")
        .env_remove("OAK_API_KEY")
        .output()
        .expect("run oak completion");
    assert!(output.status.success(), "{words:?} failed");
    assert!(output.stderr.is_empty(), "completion must be silent");
    String::from_utf8(output.stdout).expect("utf-8")
}

fn values(fish_output: &str) -> Vec<&str> {
    fish_output
        .lines()
        .map(|line| line.split('\t').next().unwrap_or_default())
        .collect()
}

fn write_cache(config: &Path) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache = serde_json::json!({
        "entries": [{
            "remote": DEAD_REMOTE,
            "account": "",
            "fetched_at": now,
            "repos": [
                {"owner": "zach", "name": "site", "description": "My site"},
                {"owner": "zach", "name": "notes"},
                {"owner": "oak", "name": "oak"},
            ],
        }],
    });
    std::fs::create_dir_all(config.join("oak")).unwrap();
    std::fs::write(
        config.join("oak/completion-cache.json"),
        serde_json::to_vec(&cache).unwrap(),
    )
    .unwrap();
}

#[test]
fn clone_completes_orgs_then_repos_from_the_cache() {
    let temp = tempfile::tempdir().unwrap();
    write_cache(temp.path());

    // Orgs first, without the flags.
    let out = complete(temp.path(), "fish", &["oak", "clone", ""]);
    assert_eq!(values(&out), ["oak/", "zach/"]);

    let out = complete(temp.path(), "fish", &["oak", "clone", "zach/"]);
    assert_eq!(out, "zach/notes\nzach/site\tMy site\n");

    // Flags still come once a dash is typed.
    let out = complete(temp.path(), "fish", &["oak", "clone", "--sh"]);
    assert_eq!(values(&out), ["--shallow"]);

    // Other ORG/REPO and ORG arguments use the same names.
    let out = complete(temp.path(), "fish", &["oak", "push", "--repo", "o"]);
    assert_eq!(values(&out), ["oak/"]);
    let out = complete(temp.path(), "fish", &["oak", "repo", "list", "--org", ""]);
    assert_eq!(values(&out), ["oak", "zach"]);

    // zsh and bash read the same list.
    let zsh = Command::new(env!("CARGO_BIN_EXE_oak"))
        .args(["--", "oak", "clone", "zach/s"])
        .current_dir(temp.path())
        .env("COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .env("_CLAP_IFS", "\n")
        .env("XDG_CONFIG_HOME", temp.path())
        .env("HOME", temp.path())
        .env("OAK_REMOTE", DEAD_REMOTE)
        .env_remove("OAK_API_KEY")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&zsh.stdout), "zach/site:My site");
}

#[test]
fn offline_without_a_cache_offers_nothing_quickly() {
    let temp = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let out = complete(temp.path(), "fish", &["oak", "clone", "z"]);
    assert_eq!(out, "");
    assert!(started.elapsed() < Duration::from_secs(5));
    // The failure is remembered, so the next Tab doesn't retry right away.
    let cache = std::fs::read_to_string(temp.path().join("oak/completion-cache.json")).unwrap();
    let cache: serde_json::Value = serde_json::from_str(&cache).unwrap();
    assert!(cache["entries"][0]["failed_at"].as_u64().unwrap() > 0);
}

#[test]
fn scripts_ask_oak_itself() {
    let script = |shell: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_oak"))
            .args(["completions", shell])
            .env("OAK_NO_UPDATE_CHECK", "1")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let zsh = script("zsh");
    assert!(zsh.starts_with("#compdef oak"));
    assert!(zsh.contains("COMPLETE=\"zsh\""));
    // Autoloaded from $fpath, the first Tab completes too.
    assert!(zsh.contains("_clap_dynamic_completer_oak \"$@\""));
    assert!(script("bash").contains("COMPLETE=\"bash\""));
    assert!(script("fish").contains("COMPLETE=fish oak"));
}
