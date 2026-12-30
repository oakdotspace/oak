---
name: oak-vcs
description: >-
  Version control in repos tracked by Oak (the `oak` CLI from oak.space)
  instead of git. Use for ANY version-control step in such a repo (status,
  diff, commit, branch, push, pull, merge, clone, log, parallel checkouts),
  before starting or finishing a task there, and whenever the user mentions
  Oak or oak.space. An Oak repo has a `.oak/` directory and no `.git`; git
  commands fail there, so use `oak`.
---

# Oak VCS

**Never run `git` in an Oak repo** (identified by `.oak/` and no `.git`; check with `ls .oak` or `oak status`).

## How Oak differs from git

1. **No staging area:** `oak commit [PATHS]` checkpoints everything, or only the given paths.
2. **No commit messages:** `oak commit -m` is refused. The **branch description** (`oak desc "..."` / `oak desc --file F`, `-` for stdin) is the narrative and becomes the squash-merge message on `main`.
3. **Flat branches:** every branch parents onto `main` (`oak start`, `oak switch -c`). Keep independent pieces of work on separate branches, each in its own worktree ([references/conflicts-and-recovery.md](references/conflicts-and-recovery.md#untangling-a-branch)).
4. **Local until published:** commits stay local until `oak push`, `oak commit --push`, or `oak finish`.
5. **Server-side squash merge, no server CI:** `oak merge` squashes onto `main`; nothing runs on the server, so test locally first. Deployables use **marks** (named pointers on `main` followed by machines that test, move, and deploy). No `oak ci` or `oak workflow`. See [references/merging.md](references/merging.md).
6. **No stash:** `oak switch -c` carries dirty files that `main` didn't touch (exits `4` if `main` changed one); `--clean` discards them and starts from fresh `main`.
7. **Worktree per task:** `oak start "<summary>"` creates a sibling checkout on a new branch from latest `main` without touching the current checkout. `cd` into the receipt's `worktree` field; `oak finish` deletes it once published.

## Start a task

For local-only work, skip `oak start` (it pushes) and use `oak switch -c NAME` in a clean checkout. Otherwise:

```bash
oak start "fix the auth redirect" --json  # sibling worktree, branch from main, described, pushed
cd <worktree>                             # receipt's first field; run all task commands here
oak status --json --compact               # what changed
oak diff --print                          # working tree vs HEAD
oak diff --branch --stat                  # whole branch vs main
oak commit                                # local checkpoint (no -m, never pushes)
oak pull                                  # fetch branch, then merge main
oak log --remote --json -n 20             # remote main history
```

## Checkpoint and push as you work

Save working progress before a risky rewrite, after a coherent change passes its checks, and before a handoff. Inspect status and the diff first. Use `oak commit [PATHS]` for a local recovery point. Push useful milestones with `oak commit --push` or `oak push` if already committed. A small fix may need just one final push. Respect local-only requests and keep unrelated edits and secrets out of the branch.

## Decide whether to merge

**Merge your own completed task branch by default** when the change is routine, scoped, and verified. No separate merge request is needed. Honor user and repository limits such as review first, push only, or required approval. Leave high-impact changes with unresolved risk (such as irreversible migrations) for review and explain the decision needed. A key with a `grant` in `oak auth status --json` can push but not merge: push, `oak ready`, and leave it.

1. Checkpoint remaining work, run `oak pull`, review `oak diff --branch --print`, and run relevant local checks on the synced result. Update `oak desc` with what changed and why.
2. With a clean worktree, run `oak merge --dry-run --json`. Require `merge_would_succeed: true` even on exit 0. Fix conflicts or failures and repeat affected checks. If blocked, report the specific blocker and keep unfinished work off main.
3. Run `oak merge --json` from the task worktree. It pushes and squashes. Verify the result and report the merge commit (`commit_hash`). `merge_requested: true` means `main` follows a git repository and nothing has landed yet: use `oak branch wait`. See [landing and cleanup](references/merging.md#landing-sequence).

For a completed branch that needs review, publish it without merging:

```bash
cat > /tmp/oak-desc.txt <<'EOF'
What this branch does and why.
EOF
oak diff --branch --stat                  # verify only your files changed
oak finish --desc-file /tmp/oak-desc.txt --json
```

`oak finish` preflights, saves the description, checkpoints, publishes, marks the branch ready (`oak ready`; the next push clears it, `--off` clears it by hand; never required to merge), and deletes the worktree (kept on conflict, in a git clone, or with `--keep-worktree`), recommending `cd` back. On failure, run the command named in its JSON.

## Keeping a branch mergeable

When asked to keep a pushed branch mergeable until landed:

```bash
oak branch wait --json  # blocks until merged, closed, or conflicts with main (exit 5)
```

On `event: conflicts` (exit `5`), run `recommended_next_commands` (reopen a worktree with `oak worktree add … --branch …` if `oak finish` removed it, `oak pull`, resolve, test, `oak push`, wait again). Stop on `merged` or `closed`. Use `--timeout SECONDS` (re-call on `timeout`) or `--on-main-move` (re-test on clean `main` moves). See [references/merging.md](references/merging.md#waiting-until-a-branch-lands).

## Conflicts and interrupted updates

- **`oak pull` conflict (exit `5`):** resolve before continuing: `oak conflict status`, edit listed files to remove markers, `oak pull --continue` (or `--abort`).
- **Exit `4` `local_changes_would_be_overwritten`:** uncommitted edit collides with incoming update; nothing was written. Follow `recommended_next_commands`.
- **Exit `4` `interrupted_worktree_update`:** earlier update was killed mid-write. Run `oak pull --abort --json`; never commit around it. See [references/conflicts-and-recovery.md](references/conflicts-and-recovery.md).

## git → oak

| git | oak |
|---|---|
| `git add` + `git commit -m "msg"` | `oak commit`, then `oak desc "msg"` |
| `git switch -c foo` | `oak switch -c foo` |
| `git diff` / `git diff main...HEAD` | `oak diff --print` / `oak diff --branch` |
| `git show C` / `C:FILE` | `oak show C` / `C:FILE` |
| `git log -S term` / `git blame` | `oak log -S term` / `oak blame FILE [-L 10,20] --json` |
| why is this line here? | `oak why FILE:LINE --json` (descriptions of every task that changed it) |
| `git push` | `oak push` (new repo: `oak push --repo ORG/REPO`) |
| `git pull` / `git fetch` | `oak pull` / `oak fetch` (`main` only) |
| merge PR | `oak merge` (server-side squash) |
| `git restore p` / `git reset --hard` | `oak restore p -f` / `oak reset -f` |
| `git stash` | `oak switch -c` carries dirty files |
| `git rebase -i` | none: one worktree per piece of work, or split by hand ([conflicts-and-recovery.md](references/conflicts-and-recovery.md#untangling-a-branch)) |
| `git worktree add` | `oak start "…"` (or `oak worktree add ../dir`) |
| `git branch --show-current` | `oak branch --show-current` |
| inspect branch checkout-free | `oak diff BRANCH`, `oak branch review BRANCH --json` |
| escape hatch | `oak export DEST` |

## Groups, path rules, encrypted paths, and views

- **Access & ownership:** `oak access --json` lists visible path rules; `oak owners PATH --json` and `oak owners --branch --json` show owning groups. Unreadable directories are omitted. Peek without cloning: `oak ls|cat --remote`.
- **`others` in `oak status --json`:** another open branch is changing the same files, or has a folder only one branch at a time may change.
- **`path_outside_view`:** run `recommended_next_commands` (`oak sparse add DIR`); never recreate missing files by hand.
- **Encrypted paths (`oak crypt status --json`):** never copy their contents or file names into public paths, branch names, or public descriptions (use `oak desc --private PATH`).

Details: [references/commands.md](references/commands.md#groups-and-path-rules).

## Agent rules

- **Prefer `--json`:** follow `recommended_next_commands` rather than guessing flags; failures return one JSON object with `error.code` ([references/json-and-automation.md](references/json-and-automation.md)).
- **Non-interactive forms:** bare `oak diff` opens a full-screen viewer (use `--print`, `--stat`, `--json`); pass a name to `oak switch` and a repo to `oak clone`.
- **Destructive commands:** `oak reset` / `oak restore` prompt; pass `-f` only after `oak status` confirms what will be discarded. `oak undo` brings discarded work back.
- **Lost?** Run `oak status --json --compact`. On `update_available`, tell the person; don't upgrade unasked.
- **Pre-push check:** run `oak diff --branch --stat` to confirm only your files changed.

## Exit codes

`0` ok · `1` failure · `2` usage · `3` repo locked · `4` dirty tree / interrupted update · `5` conflicts · `6` network/server/auth · `7` merge prediction uncertified · `8` integrity proof inconclusive (retry with `--shallow`; not data loss).

## References

- [references/commands.md](references/commands.md): all commands, flags, clone integrity, groups/path rules, marks, sites, retention.
- [references/merging.md](references/merging.md): merging, marks, waiting, checkout-free review, landing verification.
- [references/json-and-automation.md](references/json-and-automation.md): JSON contract, error codes, `oak status --json`, env vars (`oak environment --json`), scripting.
- [references/conflicts-and-recovery.md](references/conflicts-and-recovery.md): conflicts, interrupted updates, discarding/restoring, splitting a branch by hand, git export.

More: `oak <command> --help`, `oak docs` / `oak docs PAGE` (https://oak.space/oak/oak/docs).
