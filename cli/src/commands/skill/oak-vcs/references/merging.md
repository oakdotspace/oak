# Merging and marks

Merging is a server-side squash of the branch into `main`; the branch description becomes the merge message. **Oak runs no code on the server before or after a merge:**

1. Sync with `oak pull` and test locally.
2. Preview the merge and check the result before landing.
3. Deployables use **marks** followed by machines (`oak mark follow --check ... --run ...`) that test changes on `main`, move the mark on pass, and deploy the move.
4. Fix breakages on `main` via a new `oak start "..."` branch.

`oak ci` and `oak workflow` were removed (print a notice and exit non-zero).

## oak merge

```bash
oak merge [BRANCH]           # squash-merge into main (default: current branch; fetched if only on the server)
oak merge --dry-run --json   # certified merge prediction vs remote main (no push/writes; --offline skips check, exit 7)
oak merge --json             # machine-readable server merge result
```

Merging the current branch needs a clean tree and moves you to a fresh branch on the new `main`. Merging any other branch leaves this checkout unchanged (no `new_branch` in the JSON).

The JSON has `merged: true` and the squash commit in `commit_hash`. Two other answers exit `0` with `merged: false`:
- `recovered_already_closed: true` — the branch was already closed on the server. [Check that it landed](#did-this-branch-land).
- `merge_requested: true`, `lands_through: "git"` — `main` follows a git repository, so the branch lands when its pull request is merged there. Wait with `oak branch wait BRANCH --json`.

`--wait` is accepted as a no-op for legacy scripts.

Follow the [merge decision](../SKILL.md#decide-whether-to-merge) for your own task. Publishing a checkpoint or marking a branch ready does not merge it.

## Marks

A mark is a named pointer on `main` per deployable/release (`server-prod`, `cli`). Moves forward along `main`, or back with `oak mark rollback`. Owner-group members (including org agents on that group) and repo admins may move it either way.

```bash
oak mark list --json                  # mark, commit, behind count
oak mark show server-prod --json
oak mark log server-prod -n 20 --json # check/deploy logs
oak mark moves server-prod --json     # move history with logs
```

**Agent norm:** never move, pause, resume, or roll back a deploy/release mark unless explicitly asked.

## Landing sequence

In the task worktree, checkpoint outstanding changes and run `oak pull`. Review the full branch diff, run relevant checks, and set the squash message with `oak desc --file FILE`. Keep the worktree until the merge completes.

Run `oak merge --dry-run --json` online. Check for `merge_would_succeed: true`. A clean prediction covers VCS safety only. If main moved since testing, pull and recheck the affected work. Resolve conflicts and repeat the preview before proceeding.

Run `oak merge --json`. If the result is uncertain, [verify landing](#did-this-branch-land) before retrying. After confirmed success, return to the original checkout and remove the clean task worktree with `oak worktree remove <worktree>`.

On an unconfirmed publication, inspect the remote branch with the emitted read-only command before retrying.

## Waiting until a branch lands

`oak branch wait [BRANCH] [--timeout SECONDS] [--on-main-move] [--json]` long-polls the server until the pushed branch needs action or finishes:

| `event` | exit | meaning |
|---|---|---|
| `merged` | 0 | squash-merged (`merge_commit` on `main`) |
| `closed` | 0 | closed without merging |
| `conflicts` | 5 | `main` moved and branch conflicts (`merge_check.conflict_files`) |
| `unpublished` | 0 | local commits not on server; push first |
| `main_moved` | 0 | (`--on-main-move` only) `main` moved, branch still merges |
| `timeout` | 0 | (`--timeout` only) still open and clean |

Clean `main` moves keep waiting by default. Conflict loop:

```bash
oak push --json
oak branch wait --json     # exit 5 → conflicts
oak pull --json            # fetch branch + merge main; resolve conflicts
oak conflict status --json
oak pull --continue
# run tests
oak push --json
oak branch wait --json     # repeat until merged or closed
```

Always run `oak pull` in the branch's checkout. Against legacy servers without wait support, it polls every 15s and cannot distinguish `merged` from `closed`.

## Did this branch land?

A server squash-merge closes the remote branch and creates a new commit on `main` (different hash). Local `oak branch list` is stale until refreshed, and `needs_pull` only means `main` moved (not "unmerged").

Check read-only using the branch name and published head:

```bash
oak branch show BRANCH --remote --json
oak log --remote --branch main --json -n 20
```

- Remote `closed` status confirms closure, not why.
- Provenance proof: a `main` log entry whose `merge_parent` equals the exact published branch head and `merge_source_branch` equals the branch name.
- If outside the page, follow `recommended_next_commands` until found or `complete: true` (truncated without match = unconfirmed). Later `main` commits don't undo an earlier landing.
- `oak diff BRANCH_HEAD SQUASH_HEAD --json` verifies equal trees (content match only, not provenance; a non-empty diff against current `main` doesn't disprove landing).
- Do not run `oak close`, re-merge, or switch branches just to check landing.
- Note: `oak log HASH` treats `HASH` as a path; use `oak log --remote --json --from FULL_HASH` (requires `--remote`).

## Reviewing branches without switching

```bash
oak branch review NAME [--merge-preview] [--json]
oak branch diff NAME                 # checkout-free diff summary
oak diff NAME [--json --hunks]       # full contribution diff, checkout-free
oak branch triage [--against main] [--only BUCKET] [--json]
```

- `merge_allowed` depends only on VCS gates (clean, certified merge prediction + clean worktree); run tests locally before merging.
- `--merge-preview` and local `oak branch review`/`triage` are read-only and never verify `main` online (uncertified); they recommend `oak merge --dry-run BRANCH --json`. Use `oak branch triage --remote --only mergeable --json` to list mergeable branches.
- **`merge_safety` (four-tree verdict):**
  - `invariant_violations`: complete (uncapped) list of target-side paths the predicted merge would destroy (`[]` = checked clean; absent = could not run). Any violation → dry-run exits `5`, review recommends `do_not_merge`.
  - `verdict: "uncertified"`: target head was not verified online (`--offline`, unreachable, local review, or mismatched fetch) → dry-run exits `7`, review sets `vcs_merge_safe: false`. Run `oak merge --dry-run --json` online. `target_head_observed_at` records last verification time.
  - `merge_would_succeed`: `false` on conflicts (`conflict_files`) or invariant violations (`recommended_next_commands` leads with `oak pull`); `true` only when clean and certified; absent if unrun or clean-but-uncertified. A conflicted dry-run exits `0` — always check `merge_would_succeed`, not exit code.
  - Head check timeout: 5s (`OAK_PROBE_TIMEOUT_SECS`); timeout yields exit `7` instead of hanging. Known local conflicts (`merge_conflicts` / `target_risk_unknown`) report ahead of "uncertified". Recommended merge commands always name the branch (`oak merge BRANCH`, `oak switch BRANCH`).

### Reading review evidence

- `--json --hunks --line-numbers` adds `old_line`/`new_line`; `--print --line-numbers` numbers text patches.
- `evidence_kind`: `snapshot`, `contribution`, or `predicted_merge`. In snapshot rows, `basis: "snapshot_absence"` means absent on the branch (not necessarily deleted by it).
- `ancestry_diagnostic`: names missing ancestry edges and whether they affect the merge base (`below_proven_base: true|"unknown"`). With a verified straight path, older diagnostics are bounded; `residual_scan_complete: false` + `truncated: true` means gap counts cover only the sample (merge-base proof itself is still complete). Divergent/uncertain ancestry requires a full certification walk.
