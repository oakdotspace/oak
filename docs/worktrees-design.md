# Worktrees

A worktree is a second checkout of the same repository, on its own branch,
made from a checkout you already have. It is how you run parallel tasks:
one agent per worktree, each on a branch off latest main.

`oak mount` used to fill this role and was removed in 0.115.0. Since then the
advice has been a separate shallow clone, which costs a network round trip,
a full download of anything not already local, and a fresh login per repo.
Worktrees replace that advice. They are the one way to get a parallel
checkout; there is no second mechanism.

## Commands

```
oak worktree add DIR [--branch NAME]   new checkout at DIR on a new branch off latest main
oak worktree list                      checkouts of this repository, with their branches
oak worktree remove DIR [--force]      delete a worktree you made
oak worktree prune                     forget worktrees whose folder is gone
oak start "summary" --worktree [DIR]   start a task in a new worktree
```

All of them take `--json`, and the payloads carry
`recommended_next_commands`.

`add` names the branch after DIR's folder name (`../fix-login` gets
`fix-login`, or `fix-login-2` if that is taken here or on the server).
`--branch NAME` checks out NAME if it exists, and otherwise creates it off
latest main. Nothing is pushed: commits stay local until `oak push` or
`oak finish`, as anywhere else.

`oak start --worktree` is `add` followed by `oak start` inside the new
checkout: branch named after the summary, description set, pushed. DIR
defaults to `../<repo>-<slug>` next to the current checkout. This is the one
command an agent needs to begin a parallel task.

## How a worktree is made

A checkout keeps everything in `.oak/oak.db`: objects, branches, and the
per-checkout state (current branch, head, stat cache). `add`:

1. Takes the source's working-directory lock and a SQLite write lock, so no
   writer is mid-transaction, and copies `oak.db` (and its WAL, if any) into
   `DIR/.oak/`. On APFS, btrfs and XFS the copy is a reflink: instant, and
   blocks are shared until either side writes them. Elsewhere it is a plain
   copy. The receipt says which (`"copy": "reflink" | "full"`).
2. Clears the copy's stat cache, so nothing about the source's files is
   trusted in the new folder.
3. Runs the ordinary branch creation (`oak switch -c NAME --clean`) inside
   DIR, which checks main against the server, fetches it if it moved, and
   writes the files.

Hooks in `.oak/hooks` are copied too. Locks, conflict state, publication
receipts and the update journal are not: they describe the source's working
tree, not the new one.

After that the worktree is an ordinary, independent checkout. Every command
works in it, `oak finish` included, and deleting the source does not affect
it. The cost of independence is that objects fetched in one checkout are not
visible in another; each fetches what it needs.

We considered sharing one object store between checkouts, as git does. In
Oak that means splitting per-checkout state out of `oak.db` and teaching every
command which half it is reading. A reflinked copy gets almost all of the disk
saving with none of that, and a worktree can never corrupt its source.

## The registry

Worktrees are recorded in `~/.config/oak/worktrees.json` (one per user,
guarded by a file lock). Each entry is a checkout path and the repository it
belongs to (remote, owner, name; or the source's path for a repo that is not
linked to a server). The source checkout is recorded alongside the
worktrees it makes.

The registry is what makes these work:

- **One branch, one checkout.** `add --branch` and `oak switch` refuse a
  branch that another registered checkout of the same repository has checked
  out, and name that folder. Two checkouts pushing one branch is the trap
  this avoids. The branch is read from each checkout's own database, so a
  later `oak switch` there is seen.
- **list** shows every registered checkout of the current repository: path,
  branch, whether the folder is still there, and which one you are in.
- **remove** deletes a worktree folder and its entry. It refuses when the
  tree has uncommitted changes or the branch has commits the server does not
  (including when the server cannot be asked); `--force` skips both checks.
  It only removes checkouts `add` made, never the source, and never the
  checkout you are standing in.
- **prune** drops entries whose folder no longer exists.

## Not in scope

- Lazy or virtual file systems. The copy is cheap enough, and the files are
  real files that every tool can read.
- Removing worktrees automatically when their branch merges. `list` shows
  enough to do it by hand; a later `--merged` filter could add it.
