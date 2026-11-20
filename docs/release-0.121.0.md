# Oak 0.121.0

Oak 0.121.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
It adds worktrees for parallel checkouts, and bare `oak clone` now opens a
full-screen repo picker.

Object hashes are unchanged, and there's no SQLite migration.

Released source: oak/oak main at the version-bump commit. The previous release,
0.120.1, was built from oak/oak main `944ffd7d`. Worktrees first shipped in
0.120.1, which had no notes, so they are described here.

## Worktrees

A worktree is a separate checkout of the same repository on its own branch,
made from the one you're in without downloading anything that is already
there. Use one per parallel task.

- `oak worktree add DIR [--branch NAME]` makes a checkout at `DIR` on a new
  branch off latest main, named after `DIR`'s folder unless `--branch` names
  one. An existing branch is checked out instead of created. The local store
  is copied (copy-on-write where the file system supports it), and nothing is
  pushed.
- `oak worktree list` lists the repository's checkouts and their branches.
- `oak worktree remove DIR` deletes a worktree. It refuses (exit 4) when the
  worktree has uncommitted changes or commits the server doesn't have;
  `--force` skips that check. It never removes the checkout you're in or the
  one the worktree was made from.
- `oak worktree prune` forgets worktrees whose folder is gone.
- `oak start "SUMMARY" --worktree [DIR]` starts the task in a new worktree
  (by default `../<checkout>-<branch>`) and leaves the current checkout and
  its uncommitted files alone. The JSON receipt's `worktree` names the folder.
- One branch, one checkout: `oak worktree add --branch`, `oak switch` and
  `oak switch -c` refuse (exit 2) a branch that another worktree has checked
  out, and name that folder.

Worktrees are recorded in `~/.config/oak/worktrees.json`.

## Repo picker for `oak clone`

- Bare `oak clone` on a terminal opens a full-screen list of the repos you can
  clone, with the same keys as `oak log` and `oak diff`: arrows, `j`/`k`,
  paging, `g`/`G`, `/` to filter, `?` for the keys, `q` or `Esc` to quit.
  `Enter` moves to an editable destination, prefilled with `./<repo>`, and a
  second `Enter` starts the clone. `Ctrl+C` cancels with exit status 130.
- The full-screen views (`oak log`, `oak diff`, `oak split`'s plan editor and
  the picker) restore the terminal on every exit, including panics and, on
  Unix, `SIGTERM`, `SIGHUP` and `SIGQUIT`.
