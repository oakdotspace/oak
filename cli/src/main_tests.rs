//! Tests of argument parsing and dispatch.

use super::run::setup::{
    oak_url_from_git_form, split_oak_repo_url, validate_clone_integrity_override_target,
    validate_expected_clone_head,
};
use super::*;

fn merge_invariant_violation(detail: String) -> oak_core::OakError {
    oak_core::OakError::MergeInvariantViolation {
        detail,
        next_commands: Vec::new(),
    }
}

fn merge_prediction_uncertified(detail: String) -> oak_core::OakError {
    oak_core::OakError::MergePredictionUncertified {
        detail,
        next_commands: Vec::new(),
    }
}

fn exit_code_of(err: &oak_core::OakError) -> i32 {
    oak_cli::contract::classify(err).exit.code()
}
use clap::Parser;

/// Every command's one-line summary stays short enough for a
/// `Commands:` list row, and its `--help` wraps within 80 columns. clap
/// takes the summary from the first paragraph of the doc comment, so a
/// long first paragraph shows up here: give it a short summary line and
/// move the detail to a paragraph below. Usage lines are exempt (clap
/// doesn't wrap them).
#[test]
fn command_help_fits_in_80_columns() {
    use clap::CommandFactory;
    fn walk(cmd: &clap::Command, path: &str, problems: &mut Vec<String>) {
        let path = format!("{path} {}", cmd.get_name());
        if let Some(about) = cmd.get_about() {
            let about = about.to_string();
            if about.chars().count() > 60 || about.contains('\n') {
                problems.push(format!("{path}: summary over 60 chars: {about:?}"));
            }
        }
        let help = cmd.clone().term_width(80).render_long_help().to_string();
        for line in help.lines() {
            if line.chars().count() > 80 && !line.starts_with("Usage:") {
                problems.push(format!("{path}: help line over 80 chars: {line:?}"));
            }
        }
        for sub in cmd.get_subcommands().filter(|c| shown(c)) {
            walk(sub, &path, problems);
        }
    }
    // Hidden commands (hook entrypoints, internals) and clap's generated
    // `help` tree aren't part of the help a person reads.
    fn shown(cmd: &clap::Command) -> bool {
        !cmd.is_hide_set() && cmd.get_name() != "help"
    }
    let mut root = Cli::command();
    root.build();
    let mut problems = Vec::new();
    for sub in root.get_subcommands().filter(|c| shown(c)) {
        walk(sub, "oak", &mut problems);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn clone_accepts_a_full_repo_url() {
    let split = |s: &str| split_oak_repo_url(s).unwrap();
    assert_eq!(
        split("http://127.0.0.1:8080/acme/demo"),
        Some(("http://127.0.0.1:8080".to_string(), "acme/demo".to_string()))
    );
    assert_eq!(
        split("https://git.example.com/oak/acme/demo/"),
        Some((
            "https://git.example.com/oak".to_string(),
            "acme/demo".to_string()
        ))
    );
    // Plain specs and git URLs are someone else's job.
    assert_eq!(split("acme/demo"), None);
    assert_eq!(split("https://github.com/acme/demo"), None);
    assert_eq!(split("https://example.com/acme/demo.git"), None);
    for bad in [
        "http://127.0.0.1:8080/demo",
        "http://127.0.0.1:8080/",
        "http://user:pw@127.0.0.1:8080/acme/demo",
        "http://127.0.0.1:8080/acme/demo?x=1",
        "http://127.0.0.1:8080/acme/..",
    ] {
        assert!(split_oak_repo_url(bad).is_err(), "{bad} should be rejected");
    }
}

fn parse_site(args: &[&str]) -> SiteCommands {
    match Cli::try_parse_from(args)
        .expect("args should parse")
        .command
    {
        Commands::Page(PageArgs { action }) => action,
        _ => panic!("expected the Page subcommand"),
    }
}

#[test]
fn site_subcommands_share_repo_remote_and_json_flags() {
    let cmd = parse_site(&[
        "oak",
        "page",
        "create",
        "docs",
        "--dir",
        "public",
        "--spa",
        "--repo",
        "acme/web",
        "--server",
        "https://example.test",
        "--json",
    ]);
    let target = cmd.target().clone();
    assert_eq!(target.repo.as_deref(), Some("acme/web"));
    assert_eq!(target.remote.as_deref(), Some("https://example.test"));
    assert!(target.json);
    let (_, action, confirmed) = cmd.into_action().unwrap();
    assert!(confirmed);
    assert!(matches!(
        action,
        commands::site::SiteAction::Create { ref name, ref dir, spa: true }
            if name == "docs" && dir.as_deref() == Some("public")
    ));

    let (_, action, _) = parse_site(&["oak", "page", "list", "--org", "acme"])
        .into_action()
        .unwrap();
    assert!(matches!(action, commands::site::SiteAction::List { org: Some(ref o) } if o == "acme"));

    let (_, action, _) = parse_site(&["oak", "page", "rollback", "docs", "--to", "42"])
        .into_action()
        .unwrap();
    assert!(matches!(
        action,
        commands::site::SiteAction::Rollback { to: Some(42), .. }
    ));

    let (_, action, _) = parse_site(&["oak", "page", "rename", "docs", "handbook"])
        .into_action()
        .unwrap();
    assert!(matches!(
        action,
        commands::site::SiteAction::Rename { ref new_name, .. } if new_name == "handbook"
    ));
}

#[test]
fn start_still_accepts_the_retired_good_and_tip_flags() {
    use clap::CommandFactory;
    for args in [
        &["oak", "start", "task", "--good"][..],
        &["oak", "start", "task", "--good=api,web"],
        &["oak", "start", "task", "--tip"],
    ] {
        assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
    }
    let help = Cli::command()
        .find_subcommand_mut("start")
        .unwrap()
        .render_long_help()
        .to_string();
    assert!(
        !help.contains("--good") && !help.contains("--tip"),
        "{help}"
    );
}

#[test]
fn mark_create_has_no_legacy_flags() {
    for flag in [
        "--legacy-environment-id",
        "--legacy-environment-name",
        "--legacy-workflow-path",
        "--legacy-workflow-hash",
        "--legacy-policy-version",
        "--legacy-from-workflow",
    ] {
        assert!(
            Cli::try_parse_from(["oak", "mark", "create", "m", flag, "1"]).is_err(),
            "{flag}"
        );
    }
    assert!(Cli::try_parse_from(["oak", "mark", "create", "m"]).is_ok());
}

#[test]
fn mark_log_writes_shows_or_lists() {
    for args in [
        vec!["oak", "mark", "log", "web"],
        vec!["oak", "mark", "log", "web", "-n", "5"],
        vec!["oak", "mark", "log", "web", "main"],
        vec!["oak", "mark", "log", "web", "--body", "live"],
        vec!["oak", "mark", "log", "web", "3f2a8b1c", "--body-file", "-"],
        vec![
            "oak",
            "mark",
            "log",
            "web",
            "main",
            "--body",
            "ok",
            "--url",
            "https://x",
            "--move-id",
            "3",
        ],
    ] {
        assert!(Cli::try_parse_from(&args).is_ok(), "{args:?}");
    }
    // --url and --move-id go with a body; one body at a time.
    assert!(Cli::try_parse_from(["oak", "mark", "log", "web", "--url", "u"]).is_err());
    assert!(Cli::try_parse_from([
        "oak",
        "mark",
        "log",
        "web",
        "--body",
        "a",
        "--body-file",
        "f",
    ])
    .is_err());
    let help = <Cli as clap::CommandFactory>::command()
        .find_subcommand_mut("mark")
        .unwrap()
        .render_long_help()
        .to_string();
    assert!(
        help.contains("\n  log ") && help.contains("\n  note ") && !help.contains("\n  moves "),
        "{help}"
    );
}

#[test]
fn site_rm_needs_yes_to_be_confirmed() {
    let (_, _, confirmed) = parse_site(&["oak", "page", "rm", "docs"])
        .into_action()
        .unwrap();
    assert!(!confirmed);
    let (_, _, confirmed) = parse_site(&["oak", "page", "rm", "docs", "--yes"])
        .into_action()
        .unwrap();
    assert!(confirmed);
}

#[test]
fn site_set_maps_spa_and_password_flags() {
    use commands::site::{PasswordChange, SiteAction};
    let temp = tempfile::TempDir::new().unwrap();
    let pw = temp.path().join("pw");
    std::fs::write(&pw, "hunter2\n").unwrap();
    let pw = pw.to_str().unwrap();

    let (_, action, _) = parse_site(&[
        "oak",
        "page",
        "set",
        "docs",
        "--no-spa",
        "--password-user",
        "ann",
        "--password-file",
        pw,
    ])
    .into_action()
    .unwrap();
    match action {
        SiteAction::Set {
            spa, password, dir, ..
        } => {
            assert_eq!(spa, Some(false));
            assert_eq!(dir, None);
            assert_eq!(
                password,
                Some(PasswordChange::Set {
                    username: "ann".into(),
                    password: "hunter2".into()
                })
            );
        }
        _ => panic!("expected Set"),
    }

    let (_, action, _) = parse_site(&["oak", "page", "set", "docs", "--no-password"])
        .into_action()
        .unwrap();
    assert!(matches!(
        action,
        SiteAction::Set {
            password: Some(PasswordChange::Remove),
            spa: None,
            ..
        }
    ));

    for bad in [
        &["oak", "page", "set", "docs", "--spa", "--no-spa"][..],
        &["oak", "page", "set", "docs", "--password-user", "ann"],
        &["oak", "page", "set", "docs", "--password-file", "f"],
        &[
            "oak",
            "page",
            "set",
            "docs",
            "--no-password",
            "--password-user",
            "a",
            "--password-file",
            "f",
        ],
        &["oak", "page", "enable"],
    ] {
        assert!(
            Cli::try_parse_from(bad).is_err(),
            "{bad:?} should not parse"
        );
    }
}

#[test]
fn open_accepts_a_pages_site() {
    // `--site` is the hidden alias kept from before the rename.
    for flag in ["--page", "--site"] {
        match Cli::try_parse_from(["oak", "open", flag, "docs", "--print"])
            .unwrap()
            .command
        {
            Commands::Open(OpenArgs { page, print, .. }) => {
                assert_eq!(page.as_deref(), Some("docs"));
                assert!(print);
            }
            _ => panic!("expected Open"),
        }
    }
}

#[test]
fn site_is_a_hidden_alias_of_page() {
    let (_, action, _) = parse_site(&["oak", "site", "list", "--org", "acme"])
        .into_action()
        .unwrap();
    assert!(matches!(action, commands::site::SiteAction::List { org: Some(ref o) } if o == "acme"));
    let cli = <Cli as clap::CommandFactory>::command();
    let page = cli.find_subcommand("page").expect("page subcommand");
    assert!(page.get_all_aliases().any(|a| a == "site"));
    assert_eq!(page.get_visible_aliases().count(), 0, "`site` stays hidden");
}

/// Extract the `Clone` variant's `shallow` flag from a parsed arg vector.
fn parse_clone_shallow(args: &[&str]) -> bool {
    match Cli::try_parse_from(args)
        .expect("args should parse")
        .command
    {
        Commands::Clone(CloneArgs { shallow, .. }) => shallow,
        _ => panic!("expected the Clone subcommand"),
    }
}

fn parse_clone_branch(args: &[&str]) -> Option<String> {
    match Cli::try_parse_from(args)
        .expect("args should parse")
        .command
    {
        Commands::Clone(CloneArgs { branch, .. }) => branch,
        _ => panic!("expected the Clone subcommand"),
    }
}

fn parse_clone_integrity_overrides(args: &[&str]) -> (bool, bool) {
    match Cli::try_parse_from(args)
        .expect("args should parse")
        .command
    {
        Commands::Clone(CloneArgs {
            allow_unverified_integrity,
            allow_legacy_scope,
            ..
        }) => (allow_unverified_integrity, allow_legacy_scope),
        _ => panic!("expected the Clone subcommand"),
    }
}

fn parse_switch_policy(args: &[&str]) -> (bool, bool, bool) {
    match Cli::try_parse_from(args)
        .expect("args should parse")
        .command
    {
        Commands::Switch(SwitchArgs {
            create,
            clean,
            discard,
            ..
        }) => (create, clean, discard),
        _ => panic!("expected the Switch subcommand"),
    }
}

#[test]
fn merge_invariant_violation_uses_conflict_exit_code() {
    // fb-105: a dry-run that predicts destroyed target-side state must
    // exit non-zero (merge-blocking family).
    assert_eq!(
        exit_code_of(&merge_invariant_violation(
            "the predicted merge result destroys target-side state".to_string(),
        )),
        5
    );
}

#[test]
fn merge_prediction_uncertified_uses_distinct_exit_code() {
    // fb-105: automation must be able to tell "certified safe" (0) from
    // "unable to certify" without parsing JSON; 7 is reserved for it.
    assert_eq!(
        exit_code_of(&merge_prediction_uncertified(
            "no authoritative target head".to_string(),
        )),
        7
    );
}

#[test]
fn inconclusive_integrity_proof_uses_its_own_exit_code() {
    // An exhausted proof is neither success nor a server/content failure.
    assert_eq!(
        exit_code_of(&oak_core::OakError::IntegrityInconclusive {
            detail: "wall budget".to_string(),
            recommended_next_commands: Vec::new(),
        }),
        8
    );
    // A refused admission is a transient server-side condition.
    assert_eq!(
        exit_code_of(&oak_core::OakError::IntegrityAdmissionBusy(
            "busy".to_string(),
        )),
        6
    );
}

#[test]
fn merge_base_unavailable_errors_use_conflict_exit_code() {
    assert_eq!(
        exit_code_of(&oak_core::OakError::NoVerifiedCommonAncestor {
            left: "topic".to_string(),
            right: "main".to_string(),
        }),
        5
    );
    assert_eq!(
        exit_code_of(&oak_core::OakError::IncompleteManifestData {
            left: "topic".to_string(),
            right: "main".to_string(),
            missing: "abc123".to_string(),
        }),
        5
    );
    assert_eq!(
        exit_code_of(&oak_core::OakError::IncompleteCommitData {
            context: "effective HEAD for branch 'topic'".to_string(),
            missing: "def456".to_string(),
        }),
        5
    );
}

#[test]
fn clone_is_full_by_default() {
    // The default: `oak clone <repo>` downloads the full history, so
    // `shallow` is false unless the user opts in.
    assert!(!parse_clone_shallow(&["oak", "clone", "oak/oak"]));
    assert!(!parse_clone_shallow(&["oak", "clone"]));
}

#[test]
fn clone_shallow_flag_opts_into_shallow_history() {
    assert!(parse_clone_shallow(&[
        "oak",
        "clone",
        "oak/oak",
        "--shallow"
    ]));
    // Order-independent and composes with other flags.
    assert!(parse_clone_shallow(&[
        "oak",
        "clone",
        "--shallow",
        "oak/oak"
    ]));
    assert!(parse_clone_shallow(&[
        "oak",
        "clone",
        "oak/oak",
        "dest",
        "--shallow"
    ]));
}

#[test]
fn clone_full_flag_is_an_accepted_no_op() {
    // `--full` is retained as a hidden no-op (full is now the default), so
    // old invocations still parse and stay non-shallow.
    assert!(!parse_clone_shallow(&["oak", "clone", "oak/oak", "--full"]));
}

#[test]
fn clone_integrity_overrides_are_explicit_and_independent() {
    assert_eq!(
        parse_clone_integrity_overrides(&["oak", "clone", "oak/oak"]),
        (false, false)
    );
    assert_eq!(
        parse_clone_integrity_overrides(&[
            "oak",
            "clone",
            "oak/oak",
            "--allow-unverified-integrity",
            "--allow-legacy-scope",
        ]),
        (true, true)
    );
}

#[test]
fn interactive_clone_accepts_integrity_overrides_for_the_selected_oak_repo() {
    validate_clone_integrity_override_target(None, true, true)
        .expect("the picker selects an Oak repo before clone preflight");
}

#[test]
fn clone_expected_head_is_a_full_hash_bound_to_a_branch() {
    let full = "a".repeat(64);
    validate_expected_clone_head(Some("feature"), false, Some(&full)).unwrap();
    validate_expected_clone_head(None, true, Some(&full)).unwrap();
    validate_expected_clone_head(None, false, None).unwrap();
    assert!(validate_expected_clone_head(None, false, Some(&full)).is_err());
    assert!(validate_expected_clone_head(Some("feature"), false, Some("abc")).is_err());
    assert!(validate_expected_clone_head(None, true, Some("abc")).is_err());
    assert!(validate_expected_clone_head(Some("feature"), false, Some(&"A".repeat(64))).is_err());
    assert!(validate_expected_clone_head(None, true, Some(&"A".repeat(64))).is_err());
}

#[test]
fn clone_detached_pin_parses_but_never_combines_with_branch() {
    let full = "a".repeat(64);
    let ok = Cli::try_parse_from([
        "oak",
        "clone",
        "oak/oak",
        "--detached",
        "--expected-head",
        &full,
    ]);
    assert!(ok.is_ok(), "{:?}", ok.err());
    for argv in [
        vec!["oak", "clone", "oak/oak", "--detached", "--branch", "x"],
        vec![
            "oak",
            "clone",
            "oak/oak",
            "--detached",
            "--branch",
            "x",
            "--expected-head",
            &full,
        ],
    ] {
        assert!(Cli::try_parse_from(argv).is_err());
    }
}

#[test]
fn doctor_remote_json_syntax_is_stable() {
    match Cli::try_parse_from([
        "oak",
        "doctor",
        "--repo",
        "acme/widgets",
        "--server",
        "https://oak.space",
        "--json",
    ])
    .expect("doctor syntax should parse")
    .command
    {
        Commands::Doctor(DoctorArgs {
            action: None,
            repo,
            remote,
            json,
            ..
        }) => {
            assert_eq!(repo.as_deref(), Some("acme/widgets"));
            assert_eq!(remote.as_deref(), Some("https://oak.space"));
            assert!(json);
        }
        _ => panic!("expected Doctor"),
    }
}

#[test]
fn doctor_rejects_zero_depth_during_argument_parsing() {
    let result = Cli::try_parse_from(["oak", "doctor", "--repo", "acme/widgets", "--depth", "0"]);
    let error = match result {
        Ok(_) => panic!("zero depth must not reach the network layer"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("depth"));
}

#[test]
fn plain_doctor_still_requires_repo() {
    let error = match Cli::try_parse_from(["oak", "doctor", "--json"]) {
        Ok(_) => panic!("plain `oak doctor` needs --repo"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("--repo"), "{error}");
    // A subcommand doesn't, and doesn't take the remote check's flags.
    assert!(Cli::try_parse_from(["oak", "doctor", "compact"]).is_ok());
    assert!(Cli::try_parse_from(["oak", "doctor", "--repo", "a/b", "compact"]).is_err());
}

#[test]
fn doctor_blob_rejects_depth_beyond_server_bound() {
    let result = Cli::try_parse_from([
        "oak",
        "doctor",
        "blob",
        "abc123",
        "--repo",
        "acme/widgets",
        "--depth",
        "10001",
    ]);
    let error = match result {
        Ok(_) => panic!("oversized depth must not reach the network layer"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("10000"));
}

#[test]
fn privileged_doctor_blob_syntax_is_stable() {
    match Cli::try_parse_from([
        "oak",
        "doctor",
        "blob",
        "abc123",
        "--repo",
        "acme/widgets",
        "--json",
    ])
    .expect("doctor blob syntax should parse")
    .command
    {
        Commands::Doctor(DoctorArgs {
            action: Some(DoctorCommands::Blob {
                hash, repo, json, ..
            }),
            ..
        }) => {
            assert_eq!(hash, "abc123");
            assert_eq!(repo, "acme/widgets");
            assert!(json);
        }
        _ => panic!("expected Doctor::Blob"),
    }
}

#[test]
fn clone_branch_flag_parses_named_remote_branch() {
    assert_eq!(
        parse_clone_branch(&["oak", "clone", "--branch", "web-fix", "oak/oak"]).as_deref(),
        Some("web-fix")
    );
    assert_eq!(
        parse_clone_branch(&["oak", "clone", "oak/oak", "oak-copy", "--branch", "web-fix"])
            .as_deref(),
        Some("web-fix")
    );
}

#[test]
fn switch_clean_flag_parses_for_create_and_existing_branch() {
    assert_eq!(
        parse_switch_policy(&["oak", "switch", "-c", "--clean"]),
        (true, true, false)
    );
    assert_eq!(
        parse_switch_policy(&["oak", "switch", "feature", "--clean"]),
        (false, true, false)
    );
}

#[test]
fn an_oak_address_in_git_form_is_an_oak_url() {
    let url = |address: &str| oak_url_from_git_form(address, "http://localhost:8080");
    for (address, expected) in [
        ("git@oak.space:acme/demo.git", "https://oak.space/acme/demo"),
        ("git@oak.space:acme/demo", "https://oak.space/acme/demo"),
        (
            "ssh://git@oak.space/acme/demo.git",
            "https://oak.space/acme/demo",
        ),
        (
            "https://oak.space/acme/demo.git",
            "https://oak.space/acme/demo",
        ),
        (
            "git@localhost:acme/demo.git",
            "http://localhost:8080/acme/demo",
        ),
        (
            "ssh://git@localhost:22/acme/demo",
            "http://localhost:8080/acme/demo",
        ),
        (
            "http://localhost:8080/acme/demo.git/",
            "http://localhost:8080/acme/demo",
        ),
    ] {
        assert_eq!(url(address).as_deref(), Some(expected), "{address}");
        assert!(split_oak_repo_url(expected).unwrap().is_some());
    }
    for other in [
        "acme/demo",
        "demo",
        "https://oak.space/acme/demo",
        "https://github.com/acme/demo.git",
        "git@github.com:acme/demo.git",
        "git@notoak.space:acme/demo.git",
        "https://oak.space.example.com/acme/demo.git",
        "http://localhost:9999/acme/demo.git",
        "git://oak.space/acme/demo.git",
        "/srv/git/demo.git",
    ] {
        assert_eq!(url(other), None, "{other}");
    }
}

/// The git verbs table never shadows an Oak command, and every command it
/// recommends parses.
#[test]
fn git_verbs_are_not_oak_commands() {
    use clap::CommandFactory;
    for (verb, message, next) in git_habits::VERBS {
        assert!(Cli::command().find_subcommand(verb).is_none(), "{verb}");
        assert!(!message.contains('\n'), "{verb}: {message}");
        if let Some(next) = next {
            recommended_command_parses(next).unwrap();
        }
    }
}

#[test]
fn removed_commands_name_their_replacement() {
    let message = |args: &[&str]| {
        let args: Vec<String> = std::iter::once("oak")
            .chain(args.iter().copied())
            .map(String::from)
            .collect();
        removed_command_message(&args)
    };
    for (args, replacement) in [
        (&["rev-parse", "HEAD"][..], "oak hash"),
        (&["info", "--json"], "oak status --json"),
        (&["archive"], "oak export"),
        (&["change", "capture", "--json"], "oak commit"),
        (&["refs", "inspect"], "removed"),
        (&["tree", "inspect", "--at", "HEAD"], "removed"),
        (&["doctor", "refs", "--json"], "oak branch list"),
        (&["doctor", "tree", "--at", "HEAD"], "oak doctor file"),
        (&["file", "inspect"], "oak doctor file"),
        (&["blob", "info", "abc"], "oak doctor blob"),
        (&["maintenance", "compact"], "oak doctor compact"),
        (&["branch", "close", "x"], "oak close"),
        (&["branch", "--json", "close"], "oak close"),
        (&["--timings", "ci"], "oak mark"),
        (&["mount", "acme/web", "dir"], "oak worktree add"),
        (&["group", "switch", "web"], "clone the repo again"),
        (&["team", "switch", "--clear"], "clone the repo again"),
        (&["root", "list"], "removed"),
        (&["histedit"], "oak worktree add"),
        (&["split", "--plan", "p"], "oak worktree add"),
        (&["watch"], "oak commit"),
        (&["report", "main", "--name", "web"], "oak mark log"),
        (&["mark", "report", "web"], "oak mark log"),
        (&["grep", "--remote", "fn x"], "oak clone"),
        (&["mcp"], "https://oak.space/mcp"),
    ] {
        let text = message(args).unwrap_or_else(|| panic!("{args:?} not refused"));
        assert!(text.contains(replacement), "{args:?}: {text}");
        assert!(!text.contains('\n'), "{args:?}: {text}");
    }
    for args in [
        &["branch", "list"][..],
        &["doctor", "compact"],
        &["close"],
        &["hash"],
        &["switch", "--detach", "abcd"],
    ] {
        assert_eq!(message(args), None, "{args:?}");
    }
}

#[test]
fn switch_discard_hidden_alias_still_parses_for_compatibility() {
    assert_eq!(
        parse_switch_policy(&["oak", "switch", "-c", "--discard"]),
        (true, false, true)
    );
}
