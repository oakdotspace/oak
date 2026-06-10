# Oak spaces & mounts

This is the agent workflow for working against a repo **without cloning it** —
and for running **several isolated tasks in parallel**. Use it when the user
mentions an "Oak space", asks to run tasks concurrently, or works against a
very large / binary-heavy repo where a full clone is impractical.

## Mounts: a lazy virtual filesystem

`oak mount <owner>/<repo> [dest]` mounts a repo as a virtual filesystem at
`dest` (default `./<repo>`). File content hydrates **on demand** as you read
it — nothing is copied up front — and writes go to a fresh *virtual branch*
that lives locally until you push. The mount runs as a detached background
daemon, so the command returns as soon as the mount is live.

```bash
oak mount acme/blog ./blog     # mount at ./blog on a new virtual branch
cd ./blog
oak status                     # normal oak commands work inside a mount
oak commit                     # operates on the virtual branch
oak push                       # publishes the virtual branch
oak mount list                 # show active mounts + their virtual branches
oak mount end ./blog [-f]      # unmount, drop state, remove dir (-f discards overlay)
```

Inside a mount, the everyday commands (`oak status`, `oak diff`, `oak commit`,
`oak push`, `oak desc`) all just work — they route through the mount onto the
virtual branch automatically. You never need to know the virtual branch name.

> Older docs may say `oak mount start ...` or `oak mount status`. Those were
> removed. Use `oak mount <spec> <dest>` to start one and `oak mount list` to
> inspect them.

## Spaces: one mount per task

An **Oak space** is a directory that holds one mount per task — Oak's answer
to git worktrees for parallel agent work, but without a clone behind each one.

```bash
oak space new acme/blog [dir]   # scaffold a space (default ./blog)
```

That lays down, in the space directory:

- `AGENTS.md` — the per-task workflow (read it; it's the source of truth for
  that space).
- `CLAUDE.md` — a one-line `@AGENTS.md` import so Claude Code loads it too.
- `.claude/settings.json` — space settings for Claude Code: pre-approved
  permissions for the `oak` commands the workflow uses (including
  `oak space clean`) and a Stop hook that lists active mounts. (The
  `oak mount worktree-create` / `worktree-remove` hook subcommands exist,
  but a space's settings don't wire them — the create hook needs a fixed
  `<owner>/<repo>`, and a space spans the whole org.)

Then, per task:

```bash
oak mount acme/blog ./<task-slug>   # start a task on its own virtual branch
cd ./<task-slug>
# ...edit...
oak commit                          # finalize (no message)
oak push                            # publish the virtual branch
oak desc "<summary>"                # set the squash-merge message
```

When a task is done and merged, reclaim its mount — either `oak mount end
./<task-slug>`, or clean every finished task at once:

```bash
oak space clean [dir] [--force]
```

`oak space clean` tears down mounts whose working tree is clean (committed +
pushed). Mounts with in-flight work — uncommitted changes or unpushed
commits — are skipped so it is never lost; `--force` discards and removes
those too.

## Key rules for agents working in a space

- The space root is **not** a checkout. Do all editing under a task
  subdirectory (`./<slug>/`), never at the space root or in a sibling task.
- The repo's own instructions live in `./<slug>/AGENTS.md` — read it after
  mounting; the space root's cwd won't auto-load it.
- Commits are still messageless; `oak desc` on the virtual branch sets the
  merge message.
