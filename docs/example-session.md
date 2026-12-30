# Example: several agents on one repo

One large repository, several agents working on it at once, each in its own worktree on its own branch, and one person reviewing and merging what comes back.

## 1. Set up

```bash
curl -fsSL https://oak.space/install | sh
oak login
oak repo list --org acme          # the repositories you can clone
oak clone acme/monorepo --shallow
cd monorepo
```

If the tasks need only part of the repository, make it a [sparse clone](sparse-clones.md) with `--path`; its worktrees hold the same folders.

## 2. Start the tasks

```bash
oak start "fix auth redirect"    # ../monorepo-fix-auth-redirect
oak start "add search index"     # ../monorepo-add-search-index
oak start "bump tokio"           # ../monorepo-bump-tokio
```

Each `oak start` makes a worktree beside the clone, creates a branch from `main`'s head, sets its description and pushes it. A worktree copies what the clone already holds instead of downloading it, and on APFS, btrfs and XFS the copy takes almost no extra disk. A branch is checked out in only one worktree at a time.

Then one agent per worktree. With Claude Code:

```bash
claude -p "Work in ../monorepo-fix-auth-redirect, on the branch already started there.
The OAuth callback drops the ?next= param. Fix it, then run oak finish." &

claude -p "Work in ../monorepo-add-search-index, on the branch already started there.
Add a trigram index behind the search-index flag. Then run oak finish." &

claude -p "Work in ../monorepo-bump-tokio, on the branch already started there.
Bump tokio to 1.42 across the workspace and fix the fallout. Then run oak finish." &

wait
```

An agent can start its own task too: `oak start "<summary>" --json` returns the folder in `worktree`.

## 3. Each agent finishes its branch

```bash
oak finish --desc-file /tmp/desc.md --json
```

This checks that it can publish, sets the description from the file, checkpoints anything uncommitted, pushes, and removes the worktree. If a step fails, nothing is lost and the JSON names the next command. A worktree whose branch conflicts with `main` is kept.

## 4. Review

```bash
oak branch triage --remote                       # every open branch, scored
oak branch triage --remote --only mergeable
oak diff fix-auth-redirect                       # full-screen, no checkout
oak branch diff add-search-index --diff-mode net-merge
```

Or use the repository's Branches page on oak.space. See [reviewing](reviewing.md).

## 5. Merge

From the clone, without switching to the branch:

```bash
oak merge fix-auth-redirect
```

Or select the branches on the Branches page and press Merge selected.

When a branch conflicts, fix it on the branch rather than running the agent again:

```bash
oak worktree add ../fix-auth-redirect --branch fix-auth-redirect   # if its worktree is gone
cd ../fix-auth-redirect
oak pull                     # conflicts come up here
# resolve, or hand this worktree to an agent
oak pull --continue
oak push
oak merge
```

That's also how a follow-up prompt keeps working on a branch an agent already pushed.

## 6. Clean up

`oak worktree list` shows every checkout. `oak worktree remove DIR` deletes one, and refuses while it has uncommitted changes or, on any branch, commits the server doesn't have.
