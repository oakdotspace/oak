# AGENTS.md

Guidance for AI coding agents working in this repository.

Oak is version control built for you and your agents. This repo holds the
reusable VCS library (`core/`) and the `oak` CLI (`cli/`). Agents are among
the CLI's main users, so you're working on a tool you also use.

> Claude Code reads `CLAUDE.md`, which is a one-line `@AGENTS.md` import, so
> this file is the single source of truth.

## This repo uses Oak, not Git

Do not run `git` commands here. Use `oak`. The full guide is the `oak-vcs`
agent skill: read it with `oak skill show` (or install it with
`oak skill install`). Reference files: `oak skill show commands.md`,
`merging.md`, `json-and-automation.md`, `conflicts-and-recovery.md`.

The short version:

- No staging area: `oak commit` checkpoints every change (or the given paths).
- Commits carry no message (`-m` is refused). The branch description
  (`oak desc`) is the narrative and becomes the squash-merge message on main.
- Commits are local until `oak push`, `oak commit --push` or `oak finish`.
- Prefer `--json`. Every payload lists `recommended_next_commands`, and every
  failure is one JSON document with an `error.code`. Run a recommended
  command rather than guessing flags.
- Use non-interactive forms: `oak diff --print`/`--stat`/`--json`, and always
  give `oak switch` a name.
- Lost? `oak agent state --json --compact`.

```bash
oak start "task summary" --json  # every task starts here: new worktree, branch from main's head, described, pushed
cd <worktree>                    # the receipt's first field; run everything for the task there
oak status --json --compact
oak diff --print                 # working tree vs HEAD
oak diff --branch --stat         # the whole branch vs main
oak commit
oak pull                         # merge in main; on CONFLICT: oak conflict status, fix, oak pull --continue
oak log --remote --json -n 20    # remote main's history
```

## Parallel tasks

`oak start` always makes a new worktree beside the checkout it runs in, so
parallel tasks never share a working tree. Build caches (`target/`,
`node_modules/`) are copied in as reflinks, so the first build isn't cold.

```bash
oak start "<summary>" --json   # `worktree` (the first field) names the new checkout
cd <worktree>                  # work and `oak finish` there
oak finish --desc-file F --json   # publishes, then deletes the worktree; `cd` back as it recommends
```

With no checkout yet, clone once first: `oak clone oak/oak --shallow`.

One task = one checkout = one branch. Report the checkout path with every
branch and validation result.

## Working on the Oak source

- The `oak-vcs` agent skill (what `oak skill install` writes and
  `oak skill show` prints) is canonical in
  [cli/src/commands/skill/oak-vcs/](cli/src/commands/skill/oak-vcs/) and
  `include_str!`'d into the binary. Keep it in sync when CLI flags or
  behaviour change. Keep `SKILL.md` short (a test caps it); detail goes in
  `references/`. Its eval suite lives next to it (`evals/`, not shipped).
- The `--json` contract (append-only schemas, one error document, exit codes)
  is in the skill's `references/json-and-automation.md`. Debug builds check
  that every recommended command parses, so the test suites catch bad advice.
- The docs are `docs/`, one Markdown page per file, served at
  https://oak.space/oak/oak/docs and printed by `oak docs PAGE`. A command
  or flag change updates `docs/cli.md` too. Pages link each other with
  relative links (`marks.md`). Release and design notes are in `notes/`.
- Build with `cargo build -p oakvcs-cli`; the package is `oakvcs-cli`, not
  `oak-cli`. `cargo xtask ci` runs the checks (fmt, clippy, nextest).
  Repo tasks live in `cli/xtask`; there is no Makefile at the root.
- If your checkout has other top-level folders with their own `CLAUDE.md`,
  read those before finishing a change to `cli/` or `core/`: they can add
  checks for CLI and protocol changes.

## Finishing a task

Leave the branch reviewable and server-visible:

```bash
oak diff --branch --stat         # confirm it lists only your files
oak finish --desc-file /tmp/oak-branch-desc.txt --json
```

`oak finish --json` preflights, sets the description, checkpoints, and
publishes once. If a phase stops, its JSON names the next command. If
publication is unconfirmed, run `oak agent state --refresh --json --compact`.
Do not merge your own branch unless you were asked to land it.
