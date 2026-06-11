---
name: oak
description: >
  How to use Oak version control (the `oak` CLI) instead of Git. Use whenever
  working in an Oak repository — a `.oak/` directory (or `.oak/oak.db`) is
  present, an AGENTS.md says the project "uses Oak", or the user mentions
  `oak commit`/`push`/`pull`/`switch`/`desc`/`merge`/`mount`, an "Oak space",
  or oakvcs.com. Also use when you are about to run a `git` command in a
  project that turns out to use Oak. Covers the flat branch-per-task model,
  messageless commits, push/pull, `oak mount`, and `oak space`.
---

# Using Oak

Oak (<https://oakvcs.com>) is a version control system built for AI-assisted
workflows. If a project uses Oak, **use `oak` for everything version-control
— never `git`.** Running `git` in an Oak repo does nothing useful (there is
no `.git`) and will confuse the user.

**How to tell you're in an Oak repo:** a `.oak/` directory exists at the repo
root, or the project's `AGENTS.md` says it uses Oak.

## The mental model (read this first)

- **Flat branch-per-task.** Every branch is parented directly onto the trunk,
  `main` — you cannot stack a branch on another branch. Each task/session gets
  its own branch; you merge it back into `main` and move on. New clones start
  you on an auto-named personal branch like `zach-3f2a8b`.
- **Commits have no messages.** `oak commit` takes no `-m`. The *branch
  description* (`oak desc "..."`) is the narrative — it becomes the
  squash-merge message when the branch lands on `main`. Commit freely and
  often; set a good description once.
- **Your work is isolated until you push/merge.** Commit as much as you want;
  nothing is shared until `oak push` (to the server) or `oak merge` (into
  `main`).
- **Large/binary files are first-class** via content-defined chunking — no LFS,
  no special handling.

## Everyday commands

```bash
oak status                 # what's changed in the working tree
oak diff --print [PATHS]   # changes vs HEAD, to stdout, optionally scoped to paths
oak diff --stat            # per-file +added/-removed counts only (cheapest overview)
oak commit                 # snapshot the working tree — NO message, no -m
oak finish "summary" --end # inside a mount: desc + commit-if-needed + push + end
oak log                    # commit history (-n N to limit, -v for detail)

oak push                   # publish the current branch to the server
oak pull                   # fetch + bring the current branch up to date

oak switch -c              # create a generated branch from latest available main (keeps dirty files)
oak switch -c my-feature   # create a named branch from latest available main (keeps dirty files)
oak switch -c --discard    # create a clean generated branch, discarding dirty files
oak switch                 # pick a branch interactively (avoid in headless agent runs)
oak switch my-feature      # switch to an existing branch
oak desc "what & why"      # set THIS branch's description (the merge message)
oak merge                  # merge the current branch into main
```

Piped output is compact by design: `oak log` (non-TTY) prints one line per
commit (hash, date, branch, subject) and defaults to the latest 20 — a
trailing `... more commits` line tells you the exact `-n` to widen the
window. Start diff inspection with `oak diff --stat` or scope it
(`oak diff --print src/`); a full-repo diff is the most expensive output you
can request.

Two rules that trip up agents coming from Git:

1. **Never pass `-m` to `oak commit`.** It has no message flag. If you want to
   record intent, use `oak desc`.
2. **Don't try to branch off a branch.** `oak switch -c` creates a generated
   branch from latest available `main`; `oak switch -c x` creates a named branch
   parented onto `main`. Both keep dirty files unless `--discard` is passed.
   Oak uses recently refreshed local `main` immediately; otherwise it tries a
   best-effort remote refresh and falls back to local `main` when offline. If
   the current branch already has committed divergence, carrying the worktree
   can make that divergence appear as uncommitted work on the new branch. Use
   `--discard` when you need an exact clean `main` tree. Bare `oak switch` is
   the human branch picker, so avoid it in headless agent runs. The model is
   flat by design.

## Going further

- For the **full command reference** (clone, init, reset/restore, checkout,
  histedit, export to git, mounts, releases, self-hosting), read
  [reference/commands.md](reference/commands.md).
- For **Oak spaces and mounts** — the agent workflow where you mount a repo
  once per task instead of cloning, used for parallel/isolated tasks — read
  [reference/spaces.md](reference/spaces.md). Reach for this when the user
  talks about an "Oak space", running multiple tasks in parallel, or working
  against a very large repo without a full clone.

If a command isn't covered here, `oak <command> --help` is authoritative.
