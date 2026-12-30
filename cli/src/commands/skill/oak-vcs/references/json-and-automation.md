# Machine-readable output and automation

Oak's `--json` output is a stable contract for agents and scripts.

## Contract

- **Append-only schemas:** within a `schema_version`, fields are only added, never removed/renamed/redefined. Ignore unknown fields.
- **Absent means default:** e.g. omitted `category` = `"source"`, omitted `binary_or_large` = `false`.
- **Self-describing:** follow `recommended_next_commands` rather than guessing flags. Paged payloads include `changed_files_page` (`next_offset`, `next_page_command`).
- **Explicit budgets:** hunk commands honor `--max-bytes`, flagging truncation (`hunks_truncated: true`, per-file `patch_omitted: true`) and `patch_omitted_reason` (`byte_budget`, `missing_blob`, `remote_content_budget`, `remote_content_unavailable`). Only rerunnable omissions emit a per-file command; one missing file never hides later patches.
- **Unavailable content:** `content_unavailable_reason: "missing_blob"` + `stats_available: false` means unreadable object bytes (not binary/large). Branch hunks use historical objects, never the working tree as a substitute.
- **Kept spellings (e.g. NFC/NFD on case-sensitive APFS):** when a volume won't respell in place, update receipts list `kept_spellings: [{"on_disk", "tracked"}]` for that update; `oak status --json` lists all current ones. The field is absent when there are none. `oak commit` / `oak commit --push` refuse (`dirty_worktree` + `kept_spellings`), and `oak finish` fails with `error.code: "finish_phase_failed"` + top-level `kept_spellings`. Fix via two `mv`s through a temp name (up to 20 printed). `oak commit <paths>` is safe only for unaffected paths.
- **Comparison identity:** unknown `--against` errors; missing/disconnected ancestry yields `contribution_unavailable` (or incomplete-data error), never fabricated additions against an empty tree (only an initial local history vs unborn `main` uses an empty baseline). Use `--mode tree` for snapshot comparisons.

## JSON-only commands

Always emit one JSON document (with or without `--json`), including on failure: `oak status --compact`, `oak log --remote`, `oak branch list|show --remote`, `oak branch review`, `oak branch triage`, `oak merge --dry-run`, `oak close --remote`, `oak push --plan`.

- `oak branch list --remote` and `oak branch triage` default to open branches (`--status closed|all` for others). Remote list caps at 1,000 most recently active (`--limit N`), with `next_cursor` + `--after CURSOR` in `recommended_next_commands`, or `--all` for every page.
- List commands emit an object, never a bare array: `oak log --json` → `{"schema_version":2,"kind":"log","commits":[…]}`; `oak branch list --json` → `{"schema_version":2,"kind":"branch_list","remote":…,"branches":[…]}`. Commit `description` is the merge branch description on `main`, else first message line, else file count.

## Failures under --json

Any failing `--json` invocation (including CLI parse errors and commands without `--json`) writes **exactly one JSON document on stdout** and exits non-zero (not repeated on stderr; progress/warnings may still appear on stderr):

```json
{"schema_version":1,"error":{"code":"branch_not_found","message":"Branch not found: nope","conflict_paths":[],"recommended_next_commands":["oak branch list --json"]}}
```

- **Key on `error.code`**, never `message`. Closed append-only set (never `error`/`generic`/`unknown`; `remote_error` is the only coarse transport code).
- **Usage errors** (unknown/conflicting flags, missing args, `--json=true`): `invalid_argument`, exit `2`, `retryable: false`.
- **`error.retryable`:** present only when known: `true` for `repo_locked`, `integrity_admission_busy`, `worktree_capture_raced`, `description_stale` (`remote_unverified`); `false` for parser usage errors and other `description_stale` states; absent otherwise.
- **`finish_phase_failed` / `commit_phase_failed`:** exit code and next commands are those of what the phase failed on, named in `error.finish.cause_code` / `error.commit.cause_code` (e.g. exit `5` and `oak pull` when the branch diverged). An unconfirmed publication during `oak finish` has no `cause_code`: exit `6`, `retry_command: null`.
- **`error.recommended_next_commands`:** always parseable; checkout-requiring commands are only offered inside a checkout.
- **Embedded errors:** when a command's own document is the evidence, `error` is its trailing top-level field (no second document) and `error.recommended_next_commands` mirrors the top-level list:
  - `oak merge --dry-run --json` exit `7` (`merge_prediction_uncertified`) or `5` (`merge_invariant_violation`).
  - `oak pull --json` exit `5` (`conflict_detected` + `conflict_paths`) or any parent-sync failure.
- **Exceptions without `error`:** exit-code-answering commands (`oak diff --exit-code`, `--check`, `oak doctor file`, multi-branch `oak close --remote`), `oak doctor --json` exit `6`/`8` (`outcome` is the answer), and `oak feedback` (usage `2`, failed request `1`).

`error.code` values (exit `1` unless noted): `pull_paused` (a pull is paused on conflicts; exit `5`), `conflict_undecided` (a conflict without markers needs a side picked; exit `5`), `branch_not_found`, `branch_already_exists`, `branch_closed`, `branch_is_server_only` (`oak switch main`, `oak merge main`), `nothing_to_merge` (1; `oak merge` of a branch with no changes from main), `conflict_detected` (5; from `oak merge`, start with `oak pull --json`), `commit_not_found`, `blob_not_found`, `manifest_not_found`, `group_not_found`, `no_commits`, `no_edits`, `repo_already_exists`, `invalid_hash`, `merge_failed`, `no_sync_in_progress`, `merge_invariant_violation` (5), `merge_prediction_uncertified` (7), `local_commits_not_in_remote_history` (5), `remote_commits_not_in_local_history` (5), `branch_renamed_on_server` (5; `oak pull`), `remote_moved`, `restricted_content`, `io_error`, `database_error`, `serialization_error`, `git_error`, `remote_repo_not_found` (6), `remote_repo_already_exists` (6), `auth_required` (6; `oak whoami` with `OAK_API_KEY` queries the server), `auth_denied` (6; from `oak merge`, a key that can push but not merge).

Also:
- **Exit `1`:** `configuration_error` (e.g. not linked to a server), `unsupported`, `repo_not_found`, `disk_full`, `encrypted_path`, `worktree_capture_raced` (files changed while being read; retry).
- **Exit `2`:** `invalid_argument`.
- **Exit `3`:** `repo_locked`.
- **Exit `4`:** `dirty_worktree`, `interrupted_worktree_update`, `local_changes_would_be_overwritten`, `path_outside_view`, `encrypted_path_locked`, `leaves_encrypted_path`.
- **Exit `5`:** `incomplete_ancestry`, `incomplete_commit_data`, `incomplete_manifest_data`, `incomplete_blob_data`, `no_verified_common_ancestor` (history or content missing here; run the recommended commands).
- **Exit `6`:** `remote_error`, `login_cancelled`, `publication_unconfirmed`, `push_capability_unavailable`, `integrity_admission_busy`, `clone_admission_token_too_large`.
- **Exit `8`:** `integrity_inconclusive`.
- **Exit depends on the cause:** `finish_preflight_failed` (`error.finish.blocker`; nothing was changed), `finish_phase_failed`, `commit_phase_failed`, `description_stale` (`error.state`; `5`, or `6` for `remote_unverified`).

### Small receipts

All carry `schema_version`, `kind`, operation fields, and `recommended_next_commands` (progress on stderr):

| command | `kind` | fields |
|---|---|---|
| `oak init [PATH] --json` | `init` | `path`, `branch`, `imported_commit_count` (never prompts) |
| `oak switch NAME\|-c [NAME] --json` | `switch` | `branch`, `head`, `previous_branch`, `previous_head` |
| `oak fetch --json` | `fetch` | `branch` (`main`), `head_before`, `head_after`, `updated`, `checkout_branch` |
| `oak pull --continue --json` | `pull_continue` | `branch`, `parent`, `head`, `checkout_branch` |
| `oak reset [PATH] -f --json` | `reset` | `changed`, `reverted`, `deleted` (≤200 each), `reverted_count`, `deleted_count`, `paths_truncated` |
| `oak restore [PATHS] -f --json` | `restore` | same as `reset` |
| `oak undo [PATHS] --json` | `undo` | `changed`, `save` (`id`, `at`, `before`, `branch`, `head`, `changed_files`), `previous_state_save_id`, `branch`, `restored`, `deleted`, `left_alone` (≤200 each), `restored_count`, `deleted_count`, `paths_truncated` |
| `oak undo --list\|--save\|--clear --json` | `undo_list`, `undo_save`, `undo_clear` | `saves`; `saved`, `id`; `deleted_saves` |
| `oak whoami --json` | `whoami` | `remote`, `username`, `device` (`name`, `fingerprint`), `grant` (`org`, `groups`; agent keys only) |
| `oak sparse set\|add\|remove\|disable --json` | `sparse` | `sparse`, `paths` |

`oak status --reconcile --json` reconciles then prints status. `oak reset`/`restore` require `-f` under `--json` (no-op reports `changed: false`). `oak switch --json` requires `NAME` or `-c`.

## Where am I, what next?

```bash
oak status --json --compact
```

Branch, bounded changes, progress state, and `recommended_next_commands` (first choice first; absent when there is nothing to do). It reads local state only: run `oak pull` to pick up `main`. `others`, when present, names other open branches changing the same files. `update_available` (`current`, `latest`, `command`) names a newer release: tell the person, since a newer `oak` can upgrade the repository's store for good. On an empty undescribed branch it recommends `oak start "<summary>"`.

## Non-interactive discipline

| interactive command | non-interactive form |
|---|---|
| `oak diff` (full-screen viewer) | `oak diff --print` / `--stat` / `--name-only` / `--json` |
| `oak switch` (picker) | `oak switch NAME` / `oak switch -c [NAME]` |
| `oak clone` (picker) | `oak clone ORG/REPO` |
| `oak reset` / `oak restore` (confirm) | add `-f` |
| first `oak push` of new repo (org picker) | `oak push --repo ORG/REPO` |

## Scripting & exit codes

- `oak diff --exit-code` — exit `1` if diffs or predicted conflicts exist, `0` otherwise.
- `oak diff --check` — exit `1` on whitespace errors or conflict markers in added lines, `0` if clean.
- `oak status --porcelain` (`-s`) — stable compact rows; `oak commit --json --quiet` — silent no-op.
- **Exit codes:** `0` ok · `1` generic · `2` usage · `3` locked · `4` dirty tree / interrupted update · `5` conflicts · `6` network/server/auth · `7` `merge_prediction_uncertified` · `8` `integrity_inconclusive` (budget exhausted, not corruption; follow `recommended_next_commands`).
  - `integrity_admission_busy` (exit `6`): server did not admit integrity proof within bounded wait.
  - `clone_admission_token_too_large` (exit `6`): full clone token exceeded pull URL on older server (nothing downloaded, token never echoed). Recommends `--shallow` (no history — NOT an equivalent retry; full clone needs server upgrade).
- **Post-push merge check:** `oak push`, `oak commit --push`, and `oak finish` include advisory `merge_check.status` (`clean`, `conflicts` + `conflict_files` + `recommended_next_commands`, or `unknown` + `reason`); conflicts do not fail the exit code.
- **Large pushes:** commits with >128 new files or >64 MiB new content against servers without `staged_v1` preload blobs in bounded requests then publish once. If neither is supported, exits `6` with `push_capability_unavailable` before mutating (`oak push --plan --json` reports `publication_blocked`, `transport: "unavailable"`).
- **Transfer counts (`oak push --json`):** `chunks_required`, `chunks_already_present`, `chunks_uploaded`, `bytes_uploaded`. Files <10 MiB are one chunk; larger files use content-defined chunks so edits/resumes upload only unacknowledged chunks. Progress on stderr is off for `--json`/pipes/CI unless `OAK_PROGRESS=always` (`never` silences).
- **Publication receipts:** a successful push records the pushed head locally, so `oak status --json` stops recommending `oak push`. Exit `6` with `publication_unconfirmed` (from `oak finish`, `finish_phase_failed` with a null `retry_command`) means the reply was lost: check `oak branch show BRANCH --remote --json`, then push again only if the server still holds the old head.

## Environment variables

Prefer `oak environment --json` for the live binary registry (secrets as presence only).

- `OAK_REMOTE` — override remote URL (`-r`). Stored repo keys are only sent to their issuing origin; redirects are never followed. Unbound legacy keys are pinned unbound on retarget (recover with `oak login --server <remote>` or re-clone).
- `OAK_API_KEY` — explicit credential; overrides stored credentials and is sent to **whichever server is targeted** (including `-r`/`OAK_REMOTE`). The exception is `oak clone http://HOST/ORG/REPO`: the key isn't sent to a HOST that only the address names, by that command or later ones in the clone, so set `OAK_REMOTE` to it as well.
- `OAK_REPO` — `ORG/REPO` for non-interactive first push.
- `OAK_DIFF_TOOL` — blocking external diff tool over two temp trees (e.g. `"code --wait --diff"`).
- `OAK_BROWSER` — `$OAK_BROWSER <url>` for `oak login`; failure (e.g. `false`) falls back to manual `username:token` paste.
- `OAK_NO_UPDATE_CHECK` — disables the once-per-24h post-success update check (`<OAK_URL or https://oak.space>/api/releases/latest`, 2s timeout; never runs on `--json`; never auto-installs).
- `OAK_NO_OVERLAP_CHECK` — stops `oak status` and `oak push` asking the server, in a background process at most once a minute, which other branches change the same files (sends tracked file names only).
- `OAK_PROBE_TIMEOUT_SECS` — per-request bound (`1..=300`) for diagnostics (default `20`) and main-head checks (default `5`).
- `OAK_UPLOAD_CONCURRENCY`, `OAK_DOWNLOAD_CONCURRENCY` (default `32`), `OAK_PRELOAD_CONCURRENCY` (default `8`; `3` on an older server).
- `OAK_ALLOW_PARTIAL_CLONE` — recovery only: skip missing blobs on a broken server.
- `OAK_DEVICE_KEY` / `OAK_DEVICE_KEY_FILE` — device key for encrypted paths (secret; never print).
- `OAK_EMAIL` (`oak feedback`), `OAK_TIMINGS`, `OAK_LOG`, `OAK_PROGRESS` (`always`/`never`/auto), `OAK_SPINNER`, `NO_COLOR`, `CLICOLOR_FORCE`, `CI`, `OAK_URL`, `OAK_TRUSTED_REMOTES` (tests).
- `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` (and lowercase) are honored on all remote requests.

## Paging large diffs

```bash
oak diff <branch> --json                                          # per-file summary
oak diff <branch> --json --hunks --max-bytes 60000                # bounded patches
oak diff <branch> --json --hunks -- path/to/file                  # single file full patch
oak diff --json --changed-files-limit 50 --changed-files-offset 50 # page summaries
```

## Large staged pushes

`oak push` batches large outgoing closures under one staged session with a final compare-and-swap. Servers advertising `staged_budget_protocol: "window_v1"` allow larger cumulative root-validation and blob budgets while keeping per-request admission bounds; splitting commit windows accounts for directory placements and parent-root validation. Unsupported window endpoints fail without advancing the branch (no mid-flight protocol switch, session rotation, or partial publish). A single snapshot exceeding a request budget must be reduced (splitting branches does not shrink it). Unconfirmed final publications require reconciliation before retrying.
