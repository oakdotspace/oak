# Conflicts and recovery

Every in-progress operation (merge, pull parent-sync) can be inspected, continued, or aborted.

## Check current state

```bash
oak conflict status [--json]      # in-progress conflicted operation summary
oak agent state --json --compact  # full state + recommended next commands
```

Exit codes: `3` repo locked · `4` dirty tree or interrupted update · `5` conflicts.

## Uncommitted work blocking an update

Snapshot updates (`oak switch -c`, `oak pull`) only write files changed between snapshots and carry unrelated dirty edits. If an incoming file collides with uncommitted work (edit, untracked file, delete vs modify), Oak writes nothing and exits `4` with `error.code: "local_changes_would_be_overwritten"` and `error.local_changes` (`paths[]` of `{path, state}`, `total`, `truncated`); `oak pull --json` uses `parent_sync_error_code` / `parent_sync_local_changes`.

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
- `oak pull --abort` after a conflicted pull reverts only files that pull wrote; unrelated dirty edits stay.

## Interrupted worktree update (process killed mid-write)

If a tree-rewriting command (`oak pull`, `oak merge`, `oak reset`, `oak restore`, `oak sparse`, …) is killed mid-write, `.oak/WORKTREE_UPDATE` records the partial state:
- `oak status --json`, `oak agent state --json`, and `oak conflict status --json` report `progress_state.kind: "interrupted_update"`, `interrupted_operation`, `detail`, and `next_commands`.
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
- Post-kill edits/new files at affected paths are left untouched and listed in `recovered.preserved` (`{path, reason}`) — inspect them yourself.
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

When `oak merge` or `oak pull` stops on conflicts (exit `5`), resolve before continuing:

```bash
oak conflict status              # operation + path count
oak conflict show --json         # per-path facts
# Edit <<<<<<< markers by hand, or pick one side:
oak conflict take PATH --ours    # current branch
oak conflict take PATH --theirs  # parent/remote
# Resume or abandon:
oak merge --continue   # or: oak pull --continue
oak merge --abort      # or: oak pull --abort
```

Conflict blocks are diff3: `<<<<<<< <branch>`, ours, `||||||| original`, base, `=======`, theirs, `>>>>>>> <parent>`. Delete the base section and all markers. Any remaining column-0 marker sets `has_marker_lines: true` in `oak conflict show --json` and blocks `--continue`.

## Discarding and restoring work

```bash
oak status                      # ALWAYS inspect before discarding
oak reset -f                    # discard all uncommitted changes
oak reset path/ -f              # discard under one path
oak restore file.rs -f          # restore to HEAD
oak restore -s <commit> file.rs # restore from a commit
oak pull -f                     # discard local commits not on remote
oak push -f                     # overwrite diverged remote with local history
```

`reset`/`restore` prompt without `-f`. Force `pull`/`push` discard real history — confirm which side wins before using them.

## Inspecting old states

```bash
oak log -n 20 --oneline
oak log -S "some_symbol"        # commits changing literal occurrence count
oak switch -d <hash>            # detach HEAD to inspect
oak switch <branch>             # return
oak restore -s <hash> <path>    # extract one file from an old commit
```

## Untangling a branch: oak split

Split unrelated work off one branch:

```bash
oak split --dry-run --plan - <<'EOF'
pick a1b2c3
pick d4e5f6
split docs-cleanup
pick 778899
EOF
```

Every commit on the branch must appear once (`pick` or `drop`). Picks before the first `split` rewrite the source branch; each `split NAME` starts a new branch off `main` for subsequent picks. Each segment must stand alone on `main` — a dependent segment conflicts and **nothing is written** (atomic). Always preview with `--dry-run`.

## Interrupted finish

`oak finish` is a multi-leg saga; JSON reports the phase reached. Explicit rejections may name a retry; unconfirmed publications have a null retry and supply read-only reconciliation commands instead. Work is never dropped. Covered branch-head attempts survive restarts; inspect with `oak agent state --refresh --json --compact`. Observing a state never retires the record automatically.

## Escape hatch to git

```bash
oak export /path/to/new-git-repo [--git-branch main]
```

Replays the current branch's history into a git repo (preserving author, message, timestamp) and checks it out. Use only when git tooling is needed.
