//! Working on a GitHub repository from an Oak checkout, with no Oak server:
//! `oak clone`, work, `oak push` opens a pull request, `oak pull` brings in
//! what was merged. GitHub is a bare repository git is told to use instead,
//! and `gh` a script that keeps the pull requests in a folder.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const URL: &str = "https://github.com/acme/web";

struct World {
    temp: tempfile::TempDir,
}

impl World {
    fn new() -> World {
        let world = World {
            temp: tempfile::TempDir::new().unwrap(),
        };
        let root = world.path("");
        std::fs::create_dir_all(world.path("home")).unwrap();
        std::fs::create_dir_all(world.path("bin")).unwrap();
        std::fs::create_dir_all(world.path("prs")).unwrap();
        let hub = world.path("hub.git");
        std::fs::write(
            world.path("home/.gitconfig"),
            format!(
                "[user]\nname = Ada\nemail = ada@example.com\n[init]\ndefaultBranch = main\n\
                 [protocol \"file\"]\nallow = always\n\
                 [url \"file://{}\"]\ninsteadOf = {URL}\n",
                hub.display()
            ),
        )
        .unwrap();
        world.script(
            "gh",
            r#"#!/bin/sh
prs="$(dirname "$0")/../prs"
echo "$*" >> "$prs/calls"
case "$2" in
  list) if [ -f "$prs/open" ]; then
          echo '[{"url":"https://github.com/acme/web/pull/7","state":"OPEN","headRefOid":"","headRepositoryOwner":{"login":"acme"}}]'
        elif [ -f "$prs/ended" ]; then cat "$prs/ended"
        else echo '[]'; fi ;;
  create|edit) cat > "$prs/body"; touch "$prs/open"
        echo "https://github.com/acme/web/pull/7" ;;
esac
"#,
        );
        world.git(&root, &["init", "-q", "--bare", "hub.git"]);
        world.git(&root, &["clone", "-q", URL, "theirs"]);
        let theirs = world.path("theirs");
        world.write("theirs/a.txt", "one\ntwo\nthree\n");
        world.write("theirs/gone.txt", "gone\n");
        world.write("theirs/.gitattributes", "*.crlf text eol=crlf\n");
        world.git(&theirs, &["add", "-A"]);
        // A submodule, which Oak can't hold.
        world.git(
            &theirs,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,1111111111111111111111111111111111111111,vendor/lib",
            ],
        );
        world.git(&theirs, &["commit", "-q", "-m", "first"]);
        world.git(&theirs, &["push", "-q", "origin", "main"]);
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn script(&self, name: &str, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.path("bin").join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn run(&self, program: &str, dir: &Path, args: &[&str]) -> Output {
        let home = self.path("home");
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap()
        );
        Command::new(program)
            .args(args)
            .current_dir(dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("OAK_NO_UPDATE_CHECK", "1")
            .env("USER", "ada")
            .env("PATH", path)
            .env_remove("OAK_API_KEY")
            .env_remove("OAK_REMOTE")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        text(self.run("git", dir, args), args)
    }

    fn oak(&self, dir: &Path, args: &[&str]) -> String {
        text(self.run(env!("CARGO_BIN_EXE_oak"), dir, args), args)
    }

    fn json(&self, dir: &Path, args: &[&str]) -> Value {
        serde_json::from_str(&self.oak(dir, args)).unwrap()
    }

    fn refused(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(env!("CARGO_BIN_EXE_oak"), dir, args);
        assert!(!out.status.success(), "{args:?} should be refused");
        String::from_utf8(out.stderr).unwrap()
    }

    fn hub(&self, args: &[&str]) -> String {
        self.git(&self.path("hub.git"), args)
    }

    fn clone(&self) -> PathBuf {
        self.oak(self.temp.path(), &["clone", "github.com/acme/web", "mine"]);
        self.path("mine")
    }

    /// Someone else lands `text` in `file` on GitHub's `main`.
    fn land(&self, file: &str, text: &str) {
        let theirs = self.path("theirs");
        self.git(&theirs, &["pull", "-q", "--ff-only", "origin", "main"]);
        self.write(&format!("theirs/{file}"), text);
        self.git(&theirs, &["add", file]);
        self.git(&theirs, &["commit", "-q", "-m", "theirs"]);
        self.git(&theirs, &["push", "-q", "origin", "main"]);
    }
}

fn text(out: Output, args: &[&str]) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn a_branch_becomes_a_pull_request_and_main_follows_github() {
    let w = World::new();
    let dir = w.clone();
    w.oak(&dir, &["switch", "-c", "fix"]);
    w.write("mine/a.txt", "ONE\ntwo\nthree\n");
    w.write("mine/new/b.txt", "b\n");
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    w.oak(&dir, &["commit"]);
    w.oak(&dir, &["desc", "Fix the first line\n\nIt was quiet."]);
    let pushed = w.json(&dir, &["push", "--json"]);
    assert_eq!(pushed["pull_request"], format!("{URL}/pull/7"), "{pushed}");
    assert_eq!(pushed["pushed"], true);

    // One commit on GitHub's main, by the person's git identity, holding the
    // changes and the submodule Oak left out.
    let log = "%an|%s|%b";
    assert_eq!(
        w.hub(&["log", &format!("--format={log}"), "main..fix"]),
        "Ada|Fix the first line|It was quiet."
    );
    assert_eq!(
        w.hub(&["diff", "--name-status", "main", "fix"]),
        "M\ta.txt\nD\tgone.txt\nA\tnew/b.txt"
    );
    let calls = std::fs::read_to_string(w.path("prs/calls")).unwrap();
    assert!(
        calls.contains("--base main --head fix --title Fix the first line"),
        "{calls}"
    );
    assert_eq!(
        std::fs::read_to_string(w.path("prs/body")).unwrap(),
        "It was quiet."
    );

    // Nothing new: nothing is sent.
    let first = w.hub(&["rev-parse", "fix"]);
    assert_eq!(w.json(&dir, &["push", "--json"])["pushed"], false);
    // main moves; the branch takes it in and goes on from where it was.
    w.land("a.txt", "one\ntwo\nTHREE\n");
    let pulled = w.json(&dir, &["pull", "--json"]);
    assert_eq!(pulled["commits"], 1, "{pulled}");
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "ONE\ntwo\nTHREE\n"
    );
    w.oak(&dir, &["desc", "Fix the first line for good"]);
    assert_eq!(w.json(&dir, &["push", "--json"])["pushed"], true);
    assert_eq!(
        w.hub(&["log", "-1", "--format=%P", "fix"]),
        format!("{first} {}", w.hub(&["rev-parse", "main"]))
    );
    assert_eq!(
        w.hub(&["diff", "--name-status", "main", "fix"]),
        "M\ta.txt\nD\tgone.txt\nA\tnew/b.txt"
    );
    let calls = std::fs::read_to_string(w.path("prs/calls")).unwrap();
    assert!(calls.contains("pr edit"), "{calls}");
    assert!(calls.contains("--title Fix the first line for good"));

    let tip = w.hub(&["rev-parse", "fix"]);

    // Merged on GitHub and deleted there: main has it, and the next branch
    // starts from there.
    let theirs = w.path("theirs");
    w.git(&theirs, &["pull", "-q", "--ff-only", "origin", "main"]);
    w.git(&theirs, &["fetch", "-q", "origin", "fix"]);
    w.git(&theirs, &["merge", "-q", "--squash", "FETCH_HEAD"]);
    w.git(&theirs, &["commit", "-q", "-m", "Fix (#7)"]);
    // Pushed again before the merge is pulled: the same pull request, not a
    // second one, whether or not the branch is still there.
    let calls = std::fs::read_to_string(w.path("prs/calls")).unwrap();
    let ended = |state: &str| {
        let _ = std::fs::remove_file(w.path("prs/open"));
        std::fs::write(
            w.path("prs/ended"),
            serde_json::json!([{
                "url": format!("{URL}/pull/7"), "state": state, "headRefOid": tip,
                "headRepositoryOwner": {"login": "acme"},
            }])
            .to_string(),
        )
        .unwrap();
        let again = w.json(&dir, &["push", "--json"]);
        assert_eq!(again["pushed"], false, "{again}");
        assert_eq!(again["pull_request"], format!("{URL}/pull/7"), "{again}");
        assert_eq!(again["pull_request_state"], state.to_lowercase(), "{again}");
    };
    ended("CLOSED");
    ended("MERGED");
    w.git(&theirs, &["push", "-q", "origin", "main", ":fix"]);
    ended("MERGED");
    assert_eq!(w.hub(&["branch", "--format=%(refname:short)"]), "main");
    let since = std::fs::read_to_string(w.path("prs/calls")).unwrap();
    assert!(!since[calls.len()..].contains("pr create"), "{since}");
    assert_eq!(w.json(&dir, &["pull", "--json"])["merged"], true);
    assert_eq!(
        w.oak(&dir, &["diff", "--branch", "--stat"]),
        "No differences"
    );
    let again = w.json(&dir, &["push", "--json"]);
    assert_eq!(again["pushed"], false, "{again}");
    w.land("c.txt", "c\n");
    w.oak(&dir, &["pull"]);
    assert!(dir.join("c.txt").exists());
    assert!(w.oak(&dir, &["log", "--oneline"]).contains("Fix (#7)"));
}

#[test]
fn a_conflict_with_github_is_resolved_here() {
    let w = World::new();
    let dir = w.clone();
    w.oak(&dir, &["switch", "-c", "fix"]);
    w.write("mine/a.txt", "mine\ntwo\nthree\n");
    w.oak(&dir, &["commit"]);
    w.land("a.txt", "theirs\ntwo\nthree\n");
    let out = w.run(env!("CARGO_BIN_EXE_oak"), &dir, &["pull"]);
    assert_eq!(out.status.code(), Some(5));
    w.write("mine/a.txt", "both\ntwo\nthree\n");
    w.oak(&dir, &["pull", "--continue"]);
    // Line endings go as `git add` would store them.
    w.write("mine/b.crlf", "b\r\n");
    w.oak(&dir, &["commit"]);
    w.oak(&dir, &["push"]);
    assert_eq!(w.hub(&["cat-file", "-s", "fix:b.crlf"]), "2");
    assert_eq!(w.hub(&["show", "fix:a.txt"]), "both\ntwo\nthree");
}

#[test]
fn a_task_in_a_worktree_is_finished_with_a_pull_request() {
    let w = World::new();
    let dir = w.clone();
    let started = w.json(&dir, &["start", "Say four", "--name", "four", "--json"]);
    assert_eq!(started["push_skipped_reason"], "git_remote", "{started}");
    assert!(
        !started["recommended_next_commands"]
            .to_string()
            .contains("--repo"),
        "{started}"
    );
    let tree = PathBuf::from(started["worktree"].as_str().unwrap());
    std::fs::write(tree.join("four.txt"), "4\n").unwrap();
    w.oak(&tree, &["commit"]);
    let status = w.json(&tree, &["status", "--json"]);
    assert_eq!(
        status["recommended_next_commands"][0], "oak finish --desc-file <file> --json",
        "{status}"
    );
    // It doesn't matter which checkout heard of a commit first.
    w.land("c.txt", "c\n");
    w.oak(&dir, &["fetch"]);
    w.oak(&tree, &["pull"]);
    assert!(tree.join("c.txt").exists());
    let done = w.json(&tree, &["finish", "--json"]);
    assert_eq!(done["branch_url"], format!("{URL}/pull/7"), "{done}");
    assert_eq!(w.hub(&["show", "four:four.txt"]), "4");
    // Kept: the branch is nowhere else in Oak, and a review may ask for more.
    assert_eq!(done["worktree"]["removed"], false, "{done}");
    assert_eq!(
        done["worktree"]["kept_reason"], "pull_request_open",
        "{done}"
    );
    std::fs::write(tree.join("five.txt"), "5\n").unwrap();
    let again = w.json(&tree, &["finish", "--json"]);
    assert_eq!(again["pushed"], true, "{again}");
    assert_eq!(
        w.hub(&["diff", "--name-only", "main", "four"]),
        "five.txt\nfour.txt"
    );

    // Once it is merged and pulled, nothing is left to lose.
    let theirs = w.path("theirs");
    w.git(&theirs, &["fetch", "-q", "origin", "four"]);
    w.git(&theirs, &["merge", "-q", "--squash", "FETCH_HEAD"]);
    w.git(&theirs, &["commit", "-q", "-m", "Say four (#7)"]);
    w.git(&theirs, &["push", "-q", "origin", "main", ":four"]);
    assert_eq!(w.json(&tree, &["pull", "--json"])["merged"], true);
    w.oak(&dir, &["worktree", "remove", tree.to_str().unwrap()]);
    assert!(!tree.exists());

    // A new branch of the same name doesn't undo what the first one pushed.
    let started = w.json(&dir, &["start", "Say seven", "--name", "seven", "--json"]);
    let tree = PathBuf::from(started["worktree"].as_str().unwrap());
    std::fs::write(tree.join("seven.txt"), "7\n").unwrap();
    w.oak(&tree, &["finish"]);
    let tip = w.hub(&["rev-parse", "seven"]);
    w.oak(&dir, &["worktree", "remove", tree.to_str().unwrap()]);
    w.oak(&dir, &["switch", "-c", "seven"]);
    w.write("mine/eight.txt", "8\n");
    w.oak(&dir, &["commit"]);
    let refused = w.refused(&dir, &["push"]);
    assert!(refused.contains("isn't in this branch"), "{refused}");
    assert_eq!(w.hub(&["rev-parse", "seven"]), tip);
}

#[test]
fn a_finished_task_keeps_its_worktree_on_any_git_host() {
    let w = World::new();
    w.oak(w.temp.path(), &["clone", "./hub.git", "mine"]);
    let dir = w.path("mine");
    let start = |name: &str| {
        let started = w.json(&dir, &["start", name, "--name", name, "--json"]);
        PathBuf::from(started["worktree"].as_str().unwrap())
    };
    let tree = start("four");
    std::fs::write(tree.join("four.txt"), "4\n").unwrap();
    let done = w.json(&tree, &["finish", "--json"]);
    assert_eq!(done["pushed"], true, "{done}");
    assert_eq!(done["branch_url"], Value::Null, "{done}");
    assert_eq!(done["worktree"]["removed"], false, "{done}");
    assert_eq!(done["worktree"]["kept_reason"], "pushed_to_git", "{done}");
    // What a review asks for goes on top, and finishing again changes nothing.
    std::fs::write(tree.join("five.txt"), "5\n").unwrap();
    assert_eq!(w.json(&tree, &["finish", "--json"])["pushed"], true);
    let again = w.json(&tree, &["finish", "--json"]);
    assert_eq!(again["pushed"], false, "{again}");
    assert_eq!(again["worktree"]["removed"], false, "{again}");
    assert_eq!(
        w.hub(&["diff", "--name-only", "main", "four"]),
        "five.txt\nfour.txt"
    );

    // One with nothing in it has nothing to keep.
    let tree = start("empty");
    let done = w.json(&tree, &["finish", "--json"]);
    assert_eq!(done["worktree"]["removed"], true, "{done}");
    assert!(!tree.exists());
}

#[test]
fn work_that_was_not_pushed_from_here_is_never_replaced() {
    let w = World::new();
    let dir = w.clone();
    let direct = w.refused(&dir, &["merge"]);
    assert!(direct.contains("pull request"), "{direct}");
    w.oak(&dir, &["switch", "-c", "fix"]);
    w.write("mine/a.txt", "mine\n");
    w.oak(&dir, &["commit"]);
    let theirs = w.path("theirs");
    w.git(&theirs, &["switch", "-q", "-c", "fix"]);
    w.git(&theirs, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    w.git(&theirs, &["push", "-q", "origin", "fix"]);
    let before = w.hub(&["rev-parse", "fix"]);
    let said = w.refused(&dir, &["push"]);
    assert!(said.contains("isn't in this branch"), "{said}");
    assert_eq!(w.hub(&["rev-parse", "fix"]), before);
    w.oak(&dir, &["push", "--force"]);
    assert_eq!(w.hub(&["show", "fix:a.txt"]), "mine");

    // Without gh, the push says where to open the pull request.
    w.script("gh", "#!/bin/sh\nexit 1\n");
    let said = w.json(&dir, &["push", "--json"]);
    assert_eq!(
        said["open_pull_request_url"],
        format!("{URL}/compare/main...fix?expand=1")
    );

    // A rewritten main is refused, not merged.
    w.hub(&["update-ref", "-d", "refs/heads/main"]);
    w.git(&theirs, &["switch", "-q", "--orphan", "other"]);
    w.git(&theirs, &["commit", "-q", "--allow-empty", "-m", "new"]);
    w.git(&theirs, &["push", "-q", "origin", "other:main"]);
    let said = w.refused(&dir, &["pull"]);
    assert!(said.contains("rewritten"), "{said}");
}
