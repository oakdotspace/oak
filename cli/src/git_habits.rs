//! What to say when someone types a git command or flag Oak doesn't have.
//! One line names the Oak way; where one exact command does the same thing,
//! `--json` recommends it too. Keep the wording in step with
//! `docs/coming-from-git.md`.

use clap::error::{ContextKind, ContextValue};
use clap::CommandFactory;
use oak_cli::output::shell_quote;

use super::Cli;

/// A refused git habit: a one-line message, and the command that does the
/// same thing in Oak when there is exactly one.
#[derive(Debug)]
pub(crate) struct Habit {
    pub message: String,
    pub next: Option<String>,
}

fn habit(message: impl Into<String>, next: Option<&str>) -> Option<Habit> {
    Some(Habit {
        message: message.into(),
        next: next.map(str::to_string),
    })
}

/// Git verbs that aren't Oak commands: the verb, what to do instead, and the
/// exact command when there is one.
pub(crate) const VERBS: &[(&str, &str, Option<&str>)] = &[
    (
        "add",
        "Oak has no staging area. `oak commit` takes every change, or the paths you name.",
        Some("oak commit"),
    ),
    (
        "stash",
        "Oak has no stash. `oak commit` saves your work on this branch, and `oak switch -c` carries uncommitted changes to a new one.",
        Some("oak commit"),
    ),
    (
        "rebase",
        "Oak has no rebase. `oak pull` merges main into your branch, and `oak merge` squashes the branch onto main.",
        Some("oak pull"),
    ),
    (
        "cherry-pick",
        "Oak has no cherry-pick. `oak restore -s COMMIT PATH` takes files from another commit.",
        None,
    ),
    (
        "show",
        "Use `oak diff OLD NEW` to see what changed between two commits, or `oak log -v` to list the files in each.",
        None,
    ),
    (
        "tag",
        "Oak has no tags. A mark points at a commit on main: see `oak mark --help`.",
        Some("oak mark --help"),
    ),
    (
        "remote",
        "Oak has one server per repository, set by the first `oak push --repo ORG/REPO`. `oak auth status` shows it.",
        Some("oak auth status --json"),
    ),
    (
        "rm",
        "Delete the file with your shell's `rm`; `oak commit` records it.",
        None,
    ),
    (
        "mv",
        "Move the file with your shell's `mv`; `oak commit` records it.",
        None,
    ),
    (
        "config",
        "Oak has no config command. `oak environment` lists the settings it reads.",
        Some("oak environment"),
    ),
    ("version", "Use `oak --version`.", Some("oak --version")),
    (
        "clean",
        "`oak reset` discards uncommitted changes, new files included. `oak reset PATH` does it for one path.",
        None,
    ),
    (
        "sync",
        "`oak pull` brings in main, and `oak push` publishes this branch.",
        None,
    ),
    (
        "undo",
        "`oak reset` discards uncommitted changes, and `oak revert COMMIT` undoes a commit on the server.",
        None,
    ),
    (
        "bisect",
        "Oak has no bisect. `oak switch -d COMMIT` checks out a commit to test.",
        None,
    ),
    (
        "submodule",
        "Oak has no submodules. Clone the other repository beside this one.",
        None,
    ),
    (
        "sparse-checkout",
        "Use `oak sparse`, or `oak clone --path DIR` for a new checkout.",
        Some("oak sparse"),
    ),
    (
        "fsck",
        "Use `oak doctor --repo ORG/REPO`.",
        None,
    ),
];

/// The answer for `oak VERB ...` when VERB is git's and not Oak's.
pub(crate) fn verb(args: &[String]) -> Option<Habit> {
    let at = args.iter().skip(1).position(|arg| !arg.starts_with('-'))? + 1;
    let rest = &args[at + 1..];
    if args[at] == "checkout" {
        // `--json` asks for the answer's form; it isn't part of the checkout.
        let paths_at = rest.iter().position(|arg| arg == "--");
        let rest: Vec<String> = rest
            .iter()
            .enumerate()
            .filter(|(at, arg)| *arg != "--json" || paths_at.is_some_and(|dashes| *at > dashes))
            .map(|(_, arg)| arg.clone())
            .collect();
        return checkout(&rest);
    }
    let (_, message, next) = VERBS.iter().find(|(verb, ..)| *verb == args[at])?;
    habit(*message, *next)
}

/// git's checkout does three things; Oak has a command for each.
fn checkout(rest: &[String]) -> Option<Habit> {
    let quoted = |words: &[String]| {
        words
            .iter()
            .map(|word| shell_quote(word))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let next = match rest {
        [flag, name, ..] if flag == "-b" && !name.starts_with('-') => {
            Some(format!("oak switch -c {}", quoted(&rest[1..2])))
        }
        [dashes, _, ..] if dashes == "--" => Some(format!("oak restore -- {}", quoted(&rest[1..]))),
        _ => None,
    };
    habit(
        "`oak checkout` was removed. Use `oak switch NAME` (`-c` for a new branch, `-d` for a commit), or `oak restore PATH` for files.",
        next.as_deref(),
    )
}

/// The answer for a git flag or argument an Oak command refused, read from
/// clap's own error.
pub(crate) fn argument(args: &[String], err: &clap::Error) -> Option<Habit> {
    let text = |kind| match err.get(kind) {
        Some(ContextValue::String(value)) => Some(value.as_str()),
        _ => None,
    };
    let words: Vec<&String> = args
        .iter()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let command = words.first()?.as_str();
    if command == "branch" {
        if let Some(name) = text(ContextKind::InvalidSubcommand) {
            // A near miss of a real subcommand keeps clap's suggestion.
            if err.get(ContextKind::SuggestedSubcommand).is_some() || words.len() > 2 {
                return None;
            }
            let quoted = shell_quote(name);
            return habit(
                format!("To create a branch: `oak switch -c {quoted}`. To look at one: `oak branch show {quoted}`."),
                None,
            );
        }
    }
    let refused = text(ContextKind::InvalidArg)?;
    match (command, refused) {
        ("commit", "-a" | "--all") => habit(
            "`oak commit` already takes every change, and has no message: describe the branch with `oak desc \"...\"`.",
            Some("oak commit"),
        ),
        ("commit", "--amend") => habit(
            "Oak commits aren't rewritten. Commit again, and change what the branch says with `oak desc \"...\"`.",
            None,
        ),
        ("commit", "--allow-empty") => {
            habit("`oak commit` records changes; it makes no empty commits.", None)
        }
        ("push", "-u" | "--set-upstream") => push_takes_no_names(),
        ("push", name) if !name.starts_with('-') => push_takes_no_names(),
        ("pull", "--rebase") => habit(
            "`oak pull` merges main into your branch; it never rebases.",
            Some("oak pull"),
        ),
        ("pull", name) if !name.starts_with('-') => habit(
            "`oak pull` updates the current branch, then merges in main; it takes no remote or branch name.",
            Some("oak pull"),
        ),
        ("fetch", name) if !name.starts_with('-') => habit(
            "`oak fetch` refreshes the local copy of main; it takes no remote or branch name.",
            Some("oak fetch"),
        ),
        ("diff", "--staged" | "--cached") => habit(
            "Oak has no staging area. `oak diff` shows every uncommitted change.",
            Some("oak diff --print"),
        ),
        ("reset", "--hard") => habit(
            "`oak reset` discards uncommitted changes. It takes no `--hard`, and never moves the branch.",
            None,
        ),
        ("reset", "--soft" | "--mixed") => habit(
            "Oak commits aren't rewritten, and there is no staging area. Change the files and `oak commit` again.",
            None,
        ),
        ("restore", "--staged") => habit(
            "Oak has no staging area, so nothing needs unstaging. `oak restore PATH` discards a file's changes.",
            None,
        ),
        ("merge", "--abort") => habit(
            "Conflicts come up in `oak pull`: `oak pull --abort` stops one.",
            Some("oak pull --abort"),
        ),
        ("merge", "--continue") => habit(
            "Conflicts come up in `oak pull`: `oak pull --continue` finishes one.",
            Some("oak pull --continue"),
        ),
        ("merge", "--squash") => habit("`oak merge` always squashes.", None),
        ("clone", "--depth") => habit(
            "Use `oak clone --shallow` for only the newest commit.",
            None,
        ),
        ("branch", "-d" | "-D" | "--delete") => {
            let next = match words[1..] {
                [name] => Some(format!("oak close {}", shell_quote(name))),
                _ => None,
            };
            habit(
                "`oak close NAME` closes a branch. It can be reopened.",
                next.as_deref(),
            )
        }
        ("branch", "-m" | "-M" | "--move") => {
            let next = match words[1..] {
                [old, new] => Some(format!(
                    "oak branch rename {} {}",
                    shell_quote(old),
                    shell_quote(new)
                )),
                _ => None,
            };
            habit(
                "`oak branch rename OLD NEW` renames a branch.",
                next.as_deref(),
            )
        }
        ("branch", "-a" | "-r" | "--all" | "--remotes") => habit(
            "`oak branch list --remote` lists the server's branches.",
            Some("oak branch list --remote"),
        ),
        _ => None,
    }
}

fn push_takes_no_names() -> Option<Habit> {
    habit(
        "`oak push` publishes the current branch; it takes no remote or branch name.",
        Some("oak push"),
    )
}

/// Drop the tips in a clap error that would mislead: hidden old names, and
/// `use '-- --flag'`, which makes a path of a mistyped flag. (A description
/// can start with a dash, so `oak desc` keeps that one.)
pub(crate) fn drop_misleading_tips(args: &[String], err: &mut clap::Error) {
    let root = Cli::command();
    let mut command = &root;
    for word in args.iter().skip(1).filter(|arg| !arg.starts_with('-')) {
        match command.find_subcommand(word) {
            Some(sub) => command = sub,
            None => break,
        }
    }
    if let Some(ContextValue::Strings(names)) = err.remove(ContextKind::SuggestedSubcommand) {
        let names: Vec<String> = names
            .into_iter()
            .filter(|name| {
                command.get_subcommands().any(|sub| {
                    !sub.is_hide_set()
                        && (sub.get_name() == name
                            || sub.get_visible_aliases().any(|alias| alias == name))
                })
            })
            .collect();
        if !names.is_empty() {
            err.insert(
                ContextKind::SuggestedSubcommand,
                ContextValue::Strings(names),
            );
        }
    }
    if command.get_name() == "desc" {
        return;
    }
    if let Some(ContextValue::StyledStrs(tips)) = err.remove(ContextKind::Suggested) {
        let tips: Vec<_> = tips
            .into_iter()
            .filter(|tip| !tip.to_string().contains(" as a value, use "))
            .collect();
        if !tips.is_empty() {
            err.insert(ContextKind::Suggested, ContextValue::StyledStrs(tips));
        }
    }
}
