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
oak start "summary" [--dir DIR]        start a task: a new worktree on a new branch, described and pushed
oak finish                             publish, then delete the worktree
oak worktree add DIR [--branch NAME]   new checkout at DIR on a new branch off latest main
oak worktree list                      checkouts of this repository, with their branches
oak worktree remove DIR [--force]      delete a worktree you made
oak worktree prune                     forget worktrees whose folder is gone
```

All of them take `--json`, and the payloads carry
`recommended_next_commands`.

`add` names the branch after DIR's folder name (`../fix-login` gets
`fix-login`, or `fix-login-2` if that is taken here or on the server).
`--branch NAME` checks out NAME if it exists, and otherwise creates it off
latest main. Nothing is pushed: commits stay local until `oak push` or
`oak finish`, as anywhere else.

`oak start` always works this way: it is `add` followed by the task setup
inside the new checkout (branch named after the summary, description set,
pushed). DIR defaults to `../<checkout>-<slug>` next to the current checkout,
or next to the ordinary checkout when `oak start` runs inside a worktree, so
names don't nest. There is no in-place mode. A task that started in the
checkout an agent happened to be in would carry that checkout's dirty files
and leave it on another branch, and two agents in one folder overwrite each
other. The receipt puts `worktree` first, and its first recommended command
is `cd` there. `oak start` is the one command an agent needs to begin a task.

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
3. Fills DIR with the snapshot the source has checked out, cloning the
   source's unchanged files (next section).
4. Runs the ordinary branch creation (`oak switch -c NAME`) inside DIR, which
   checks main against the server, fetches it if it moved, and writes the
   files that differ from that snapshot. When step 3 could not be done, this
   writes every file (`--clean`).

Hooks in `.oak/hooks` are copied too. Locks, conflict state, publication
receipts and the update journal are not: they describe the source's working
tree, not the new one.

After that the worktree is an ordinary, independent checkout. Every command
works in it, `oak finish` included, and deleting the source does not affect
it. The cost of independence is that objects fetched in one checkout are not
visible in another; each fetches what it needs.

## Cloning the source's files

Writing every file of a large repository takes seconds, and the source
checkout nearly always has them on disk already. Where the file system clones
files (APFS `clonefile`; `FICLONE` on btrfs and XFS), a new worktree takes
them from there. The rules, in `cli/src/worktree_seed.rs`:

- A file is cloned only when the source's HEAD tracks it, the stat cache says
  its content is HEAD's blob, and its size, mtime and ctime still match: the
  test `oak status` trusts. Its permissions must be exactly 0644 or 0755, with
  one hard link, and on macOS no file flags or extended attributes.
- Anything HEAD does not track is never copied, ignored or not. Modified files
  are written from the database with HEAD's content.
- A folder that holds nothing else is cloned in one call (macOS only). Any
  other is created and filled child by child.
- After the clone, the copy must have the recorded size and mtime and the
  source must still match its row, ctime included. A path that appeared in a
  folder between the walk and its clone is deleted from the copy. What fails
  is deleted and written from the database instead.
- The new stat-cache rows carry the copies' own ctimes, so the first
  `oak status` re-reads nothing.

Cloned files keep the source's modification times, so build tools judge them
as they would in the source.

`.oak/WORKTREE_UPDATE` covers the copy: in a worktree killed part-way, every
command that would record its files refuses. Any error empties the folder and
makes the worktree the old way.

## Build caches

A new checkout has no `target/` or `node_modules/`, and a cold build is the
main cost of a worktree (minutes for a Rust workspace, against well under a
second for the checkout itself). So `oak start` and `oak worktree add` copy
the source checkout's build folders into the new one:

- Folders named `target` or `node_modules`, up to three levels below the
  root, that the repo's ignore rules ignore and whose parent folder is part
  of the new checkout.
- Only as reflinks (one `clonefile` per folder on APFS; per-file `FICLONE`
  on Linux, keeping modification times). Where the file system can't share
  blocks, nothing is copied: a full copy of a build cache costs more disk
  than the build time it saves.
- Best-effort. A folder that fails to copy is left out. The receipt lists
  what was copied (`build_caches`), and `--no-build-cache` turns it off.

A copied cargo `target/` rebuilds the workspace's own crates, whose
fingerprints include their path, and reuses every registry dependency, which
is most of a cold build. Cargo rewrites build-script output paths when the
target folder moves, so the copy doesn't point back at the source.

We considered one shared target folder for all worktrees (`CARGO_TARGET_DIR`).
Parallel builds then queue on cargo's lock and evict each other's artifacts as
branches diverge. A reflinked copy per worktree has neither problem and costs
disk only for what each one rebuilds.

## Finishing

A worktree lives as long as its task. `oak finish` in a worktree made by
`oak start` or `oak worktree add` publishes as usual and then deletes the
folder, through the same check `remove` uses: nothing uncommitted, the
server has the branch head. Its receipt names the checkout the worktree came
from (`worktree.home`), recommends `cd` back there, and gives the command
that makes the worktree again (`worktree.reopen_command`) for more work on
the branch. The worktree is kept when the branch conflicts with main (the
fix is `oak pull` in it), with `--keep-worktree`, or when the check fails.

`oak branch wait`, run from anywhere, points at the branch's worktree (a
`cd`), or at a new one for it, when main moves under the branch. It never
recommends `oak switch`, which would move the checkout an agent is waiting
from.

We considered sharing one object store between checkouts, as git does. In
Oak that means splitting per-checkout state out of `oak.db` and teaching every
command which half it is reading. A reflinked copy gets almost all of the disk
saving with none of that, and a worktree can never corrupt its source.

## The registry

Worktrees are recorded in `~/.config/oak/worktrees.json` (one per user,
guarded by a file lock). Each entry is a checkout path and the repository it
belongs to (remote, owner, name; or the source's path for a repo that is not
linked to a server). The source checkout is recorded alongside the
worktrees it makes, and each worktree records its home: the ordinary
checkout it came from, followed through worktrees made from worktrees.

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
  The folder is renamed to a hidden `.oak-removed-<id>` beside it and deleted
  by a detached process, so the command returns at once (`oak finish` too). A
  record under `~/.config/oak/removed-worktrees/` written before the rename
  lets a later `oak start` or `oak worktree` command finish a deletion that
  was killed. Only a folder with the recorded name and inode is deleted.
- **prune** drops entries whose folder no longer exists, and finishes
  deleting removed worktrees.

## Not in scope

- Lazy or virtual file systems. The copy is cheap enough, and the files are
  real files that every tool can read.
- Removing worktrees automatically when their branch merges. `oak finish`
  removes the worktree it ran in; one kept for conflicts or by
  `--keep-worktree` is removed by hand (`list` shows enough), or a later
  `--merged` filter could add it.
