# AGENTS.md

Guidance for AI coding agents working in this repository. See also
[CLAUDE.md](CLAUDE.md) for the Oak-vs-Git command rules — this repo uses
**Oak**, not Git.

## What an Oak Space is

An **Oak space** is a directory where an agent mounts a repo once per
task. You create it with:

```bash
oak space new <owner>/<repo> [dir]   # e.g. oak space new acme/blog
```

Inside that directory, **every task gets its own subdirectory**, and each
subdirectory is a separate `oak mount` of the repo on its own virtual
branch. So a space for `acme/blog` might hold:

```
blog/                  # the space (created by `oak space new acme/blog`)
├── AGENTS.md          # how to run tasks in this space
├── CLAUDE.md          # pointer to AGENTS.md
├── .claude/
│   └── settings.json  # worktree hooks → oak mount
├── new-page/          # task 1 — a mount on branch new-page--<id>
└── restyle/           # task 2 — a mount on branch restyle--<id>
```

### Why not just use git worktrees?

Spaces fill the same role git worktrees do for parallel agent work —
isolated, concurrent checkouts that don't step on each other — **without
the downsides of a full clone per worktree.** Each mount is a lazy,
content-defined view: file content hydrates on demand instead of being
copied up front, so creating a new task directory is near-instant and
cheap on disk, even for large or binary-heavy repos. One task = one
mount = one virtual branch, all under a single space directory.

### Worktree hook integration

`oak space new` writes a `.claude/settings.json` that wires Claude Code's
[`WorktreeCreate` / `WorktreeRemove`
hooks](https://code.claude.com/docs/en/worktrees) to `oak mount`. With
that in place, the Agent tool's `isolation: "worktree"` and
`claude --worktree <name>` transparently get an `oak mount` (on a fresh
virtual branch) instead of a `git worktree`, and the mount is torn down
on cleanup.

Other agents that support create/remove worktree hooks work the same
way — point the "create" hook at `oak mount worktree-create <owner>/<repo>`
(it reads the worktree path from stdin JSON and prints it back) and the
"remove" hook at `oak mount worktree-remove`.

## Working in a space

The full per-task workflow ships inside each space as `AGENTS.md`. In
short:

```bash
oak mount start <owner>/<repo> ./<slug>   # start a task (run in background)
cd ./<slug>
# ...edit, then:
oak commit            # finalize the active commit (no message — descriptions are the narrative)
oak push              # publish the virtual branch
oak desc "<summary>"  # set the squash-merge message
```

When a task is done and merged, reclaim its mount. Either end one
directly with `oak mount end ./<slug>`, or clean up every finished mount
in the space at once:

```bash
oak space clean [dir] [--force]
```

`oak space clean` tears down mounts whose working tree is clean (already
committed and pushed/merged). Dirty mounts are skipped so in-flight work
is never lost; `--force` discards and removes those too.

## Working on the Oak source in this repo

This repository *is* the Oak CLI. When changing it:

- It's an Oak repo — use `oak`, never `git` (see [CLAUDE.md](CLAUDE.md)).
- The `oak space` command lives in
  [cli/src/commands/spaces/](cli/src/commands/spaces/); its templates
  (`AGENTS.md.tmpl`, `settings.json.tmpl`) are `include_str!`'d into the
  binary, so editing a template changes what `oak space new` writes.
- Build with `cargo build -p oakvcs-cli`; the package is `oakvcs-cli`,
  not `oak-cli`.
