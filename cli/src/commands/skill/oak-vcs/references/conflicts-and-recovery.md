# Conflicts and recovery

Every in-progress operation (merge, pull parent-sync) can be inspected, continued, or aborted.

## Check current state

```bash
oak conflict status [--json]  # in-progress conflicted operation summary
oak status --json --compact   # state + recommended next commands
```

Exit codes: `3` repo locked · `4` dirty tree or interrupted update · `5` conflicts.

## Uncommitted work blocking an update

Snapshot updates (`oak switch -c`, `oak pull`) only write files changed between snapshots and carry unrelated dirty edits. If an incoming file collides with uncommitted work (edit, untracked file, delete vs modify), Oak writes nothing and exits `4` with `error.code: "local_changes_would_be_overwritten"` and `error.local_changes` (`paths[]` of `{path, state}`, `total`, `truncated`); `oak pull --json` uses `parent_sync_error_code` / `parent_sync_local_changes`. A file saved while the command runs refuses the same way (`state` is `saved while the command was running`): what was written goes back first.

Follow `recommended_next_commands`:

```bash
# oak pull refused:
oak commit                  # record your side
oak pull                    # merge or report conflict

# oak switch -c refused:
oak commit && oak pull      # keep edit on CURRENT branch and merge main
# or:
oak switch -c work --clean  # DISCARDS the edit and starts from fresh main
```

- Committing then re-running `oak switch -c` leaves the commit on the old branch (does not carry it).
- Path collisions a commit cannot resolve (ignored file, untracked dir/file type clash, case-only collision on case-insensitive FS) recommend only `oak status --json`: move the path aside and retry. Oak never deletes such files implicitly.
- `oak switch NAME` and branch fast-forwards require a clean tree (`dirty_worktree`, exit `4`).
- `oak pull --abort` after a conflicted pull reverts only files that pull wrote; unrelated dirty edits stay. Exit `5` `pull_paused` from `--abort` itself: not every file is back (the message names them); fix the cause and rerun `oak pull --abort`. Never commit or `--continue` in between.

## Interrupted worktree update (process killed mid-write)

If a tree-rewriting command (`oak pull`, `oak merge`, `oak reset`, `oak restore`, `oak sparse`, …) is killed mid-write, `.oak/WORKTREE_UPDATE` records the partial state:
- `oak status --json` and `oak conflict status --json` report `progress_state.kind: "interrupted_update"`, `interrupted_operation`, `detail`, and `next_commands`.
- Tree-mutating commands exit `4` with `error.code: "interrupted_worktree_update"`. Read-only commands and `oak fetch` still run.

```bash
oak pull --abort --json   # recover safely and stop (offline unless content must be fetched)
oak pull                  # after an interrupted pull only: recover, then pull again
```

`oak pull --abort` never overwrites post-kill edits. Recovery action (`recovered.action`) depends on where the branch pointed:
- **`rolled_back`** (pull, parent sync, sparse): restores committed content, removes added files, restores removed files.
- **`completed`** (`oak merge` move): finishes writing the new snapshot's remaining files.
- **`cleared`** (`oak reset`, `oak restore`): clears record; re-run the command to finish.

Preservation rules:
- Post-kill edits/new files at affected paths are left untouched and listed in `recovered.preserved` (`{path, reason}`); inspect them yourself.
- Untouched paths are never modified.
- Pre-kill uncommitted edits already overwritten before the crash are restored from the update's backup.
- `oak pull` (second form) re-applies incoming paths after recovery, overwriting post-kill edits there.

Receipt (`oak pull --abort --json`): `recovered.{action, written, removed, preserved, superseded}`, `progress_state`, `recommended_next_commands`.

If recovery fails, it exits `4` and keeps `.oak/WORKTREE_UPDATE`:
- Missing local content → retry with network access.
- Unreadable record → inspect with `oak diff --json`; delete `.oak/WORKTREE_UPDATE` by hand only once the tree matches what you want (the only case where manual deletion is right).
- Written by a newer Oak → `oak upgrade`, then recover.

An interrupted `oak switch` is tracked separately (also exits `4`): re-run the exact `oak switch` command it names.

## Resolving conflicts

When `oak pull` stops on conflicts (exit `5`), resolve before continuing:

```bash
oak conflict status              # operation + path count
oak conflict show --json         # per-path facts
# Edit <<<<<<< markers by hand, or pick one side:
oak conflict take PATH --ours    # current branch
oak conflict take PATH --theirs  # parent/remote
oak conflict resolved PATH       # no markers: keep what is on disk now
# Resume or abandon:
oak pull --continue
oak pull --abort
```

Conflict blocks are diff3: `<<<<<<< <branch>`, ours, `||||||| original`, base, `=======`, theirs, `>>>>>>> <parent>`. Delete the base section and all markers. Any remaining column-0 marker sets `has_marker_lines: true` in `oak conflict show --json` and blocks `--continue`. Only when the file really contains such text (a fixture, a `=======` heading rule), use `oak pull --continue --allow-markers`.

Conflicts without markers (`conflict_kind` in `show --json`: `binary`, `symlink`, `deleted_by_ours`, `deleted_by_theirs`, `mode`, `file_or_folder`, `other`) have `needs_decision: true` until you run exactly one of the file's `choices`. Until then `oak pull --continue` exits `5` with `error.code: "conflict_undecided"`. Look at both sides before choosing; `take` deletes the file if that side deleted it. For `file_or_folder`, everything at and under the path is one conflict: to keep both, take the folder, add the other side's file inside it or under another name, then `resolved`.

If a list people only add to (a changelog) keeps conflicting, suggest `CHANGELOG.md merge=union` in the versioned `.oak/attributes`. Once on `main`, pulls and merges keep the lines both sides added; changed or removed lines still conflict.

While a pull is paused, `oak commit`, `switch`, `reset`, `merge`, `sparse`, renaming the branch, and a second `oak pull` exit `5` with `error.code: "pull_paused"`; `oak finish` refuses too. Run the `recommended_next_commands`. `oak start`, `push`, and `fetch` work; `oak restore PATH` works on a conflicted path.
- Paused pull's branch not checked out (left with an older Oak): `oak switch BRANCH` ends the paused pull and keeps every commit; then `oak pull` again.
- Branch has commits made since the pull paused: `oak pull --abort` changes no file or commit; then `oak pull` again.

## Discarding and restoring work

```bash
oak status                      # ALWAYS inspect before discarding
oak reset -f                    # discard all uncommitted changes
oak reset path/ -f              # discard under one path
oak restore file.rs -f          # restore to HEAD
oak restore -s <commit> file.rs # restore from a commit
oak pull -f                     # match remote; local commits move to <branch>.orphaned-*; refuses uncommitted changes
oak push -f                     # overwrite diverged remote with local history
```

`reset`/`restore` prompt without `-f`. They discard only what was there when they started: a file saved while they run is kept and named (exit `4`, `dirty_worktree`); run them again to discard it too. Force `push` discards remote history; confirm which side wins before using it.

Threw away something you needed? `oak undo` puts the files back, never-committed ones included; `oak undo PATH` only some; `oak undo --list` shows the saves. Not covered: ignored files, `oak worktree remove --force`, and files deleted by other programs (`rm`) unless `oak undo --save` ran before.

## Inspecting old states

```bash
oak log -n 20 --oneline
oak log -S "some_symbol"        # commits changing literal occurrence count
oak switch -d <hash>            # detach HEAD to inspect
oak switch <branch>             # return
oak restore -s <hash> <path>    # extract one file from an old commit
```

## Untangling a branch

Commits on a branch aren't rewritten. Prevent tangles by doing each independent piece of work in its own worktree (`oak start "<summary>"` or `oak worktree add DIR`). To move unrelated work off a branch afterwards:

```bash
oak switch -c docs-cleanup --clean       # new branch off latest main
oak restore -s <old-branch-head> docs/ -f
oak commit
```

Then on the original branch, `oak restore -s <main-head> docs/ -f` and `oak commit` to drop those changes there. Check both with `oak diff --branch --stat`.

## Interrupted finish

`oak finish` is a multi-leg saga; JSON reports the phase reached. Explicit rejections may name a retry; unconfirmed publications have a null retry and supply read-only reconciliation commands instead. Work is never dropped. Before pushing again after an unconfirmed publication, check the server with `oak branch show BRANCH --remote --json`.

## Escape hatch to git

```bash
oak export /path/to/new-git-repo [--git-branch main]
```

Replays the current branch's history into a git repo (preserving author, message, timestamp) and checks it out. Use only when git tooling is needed.
