# AGENTS.md

Guidance for AI coding agents in this repository (`core/` library, `cli/` binary,
and the `server/` workspace).
`CLAUDE.md` imports this file (`@AGENTS.md`), making it the single source of truth.

## Oak, not Git

Do not run `git` commands here; use `oak`. Full reference: `oak skill show`
(or `oak skill install`), plus `oak skill show commands.md`, `merging.md`,
`json-and-automation.md`, `conflicts-and-recovery.md`.

Core rules:
- **No staging area:** `oak commit [PATHS]` checkpoints everything (or only given paths).
- **No commit messages:** `-m` is refused. Branch description (`oak desc`) is the narrative and becomes the squash-merge message on `main`.
- **Local until published:** commits stay local until `oak push`, `oak commit --push`, or `oak finish`.
- **Prefer `--json`:** payloads include `recommended_next_commands`; failures return one JSON object with `error.code`. Run recommended commands instead of guessing flags.
- **Non-interactive forms:** use `oak diff --print`/`--stat`/`--json`; always pass a branch name to `oak switch`.
- **Lost?** Run `oak status --json --compact`.

## Task workflow (one task = one worktree = one branch)

`oak start` always creates a sibling worktree on a new branch from latest `main`
(reflinking `target/` and `node_modules/` where supported), leaving the current
checkout untouched. If you have no checkout yet, clone once: `oak clone oak/oak --shallow`.

```bash
oak start "task summary" --json      # creates sibling worktree, branch, description, pushes
cd <worktree>                        # receipt's first field; run all task commands here
oak status --json --compact
oak diff --print                     # working tree vs HEAD
oak diff --branch --stat             # whole branch vs main
oak commit                           # save working progress before a risky change
oak push                             # publish coherent milestones
oak pull                             # merge main; on CONFLICT: oak conflict status, fix, oak pull --continue
oak log --remote --json -n 20        # remote main history
```

Report the worktree path with every branch and validation result.

## Finishing a task

Merge your own completed, routine changes by default unless the user or repo
requires review or a branch-only handoff. After pulling, review
`oak diff --branch --print`, run relevant local checks, and set `oak desc`.
With a clean worktree, check `oak merge --dry-run --json` for
`merge_would_succeed: true`. Resolve blockers and repeat affected checks.
When verified and safe, run `oak merge --json` and confirm the merge commit.
An agent's key can push but not merge: push it and run `oak ready` instead.

For a completed branch that needs review, publish without merging.

```bash
oak diff --branch --stat             # confirm only your files changed
oak finish --desc-file /tmp/oak-branch-desc.txt --json
```

`oak finish --json` preflights, sets the description, checkpoints, publishes once,
and deletes the worktree (follow its recommended `cd` back). If a phase stops, run
the command named in its JSON; if publication is unconfirmed, check the server
with `oak branch show <branch> --remote --json` before pushing again.

## Working on Oak source

- **Agent skill:** canonical in [cli/src/commands/skill/oak-vcs/](cli/src/commands/skill/oak-vcs/),
  `include_str!`'d into the binary (`evals/` is not shipped). Update it when CLI
  flags/behavior change; keep `SKILL.md` under the test size cap (detail goes in `references/`).
- **JSON contract:** append-only schemas, single error document, exit codes in
  `references/json-and-automation.md`. Debug builds validate that every
  `recommended_next_commands` entry parses.
- **Docs:** `docs/` (one Markdown file per page, relative links like `marks.md`,
  served at https://oak.space/oak/oak/docs and `oak docs PAGE`). Update `docs/cli.md`
  on command/flag changes.
- **Build & checks:** package is `oakvcs-cli` (`cargo build -p oakvcs-cli`). Run
  `cargo xtask ci` (fmt, clippy, nextest); repo tasks live in `cli/xtask` (no root Makefile).
- **Server:** `server/` is its own Cargo workspace. Read `server/CLAUDE.md` before
  changing it, or before finishing `cli/`/`core/` protocol changes (they need
  `cargo nextest run -p oak-cli-tests` from `server/`).
