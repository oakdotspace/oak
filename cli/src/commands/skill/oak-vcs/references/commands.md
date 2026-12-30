# Oak command reference

`oak <command> --help` on your installed binary is authoritative. Global: `oak [--timings] <command>`.

## Contents

- [Create or get a repo](#create-or-get-a-repo): init, clone
- [Working tree](#working-tree): status, diff, commit, restore, reset, undo, conflict
- [Branches & tasks](#branches--tasks): branch, start, worktree, switch, desc, finish, close, ready
- [Review & merge](#review--merge): merge
- [History & inspection](#history--inspection): log, show, blame, why, hash, doctor file
- [Sparse checkouts](#sparse-checkouts): sparse, restricted content
- [Sync with the server](#sync-with-the-server): push, pull, fetch
- [Account & repos](#account--repos): login/logout/whoami, auth, org, repo, webhook, revert, branch reopen
- [Groups and path rules](#groups-and-path-rules): groups, group, access, owners, encrypted paths (crypt, device), partial checkouts
- [Marks](#marks): mark list, show, create, move, rollback, moves, log, follow, watch, delete
- [Sites](#sites): Oak Pages
- [Retention](#retention): retention list, set, remove, run; expired versions; forget
- [Repo health](#repo-health): doctor, doctor blob, doctor compact
- [More](#more): import, export, environment, open, docs, feedback, completions, upgrade, skill
- Elsewhere: merging, marks, and branch review in [merging.md](merging.md)

## Create or get a repo

### oak init [PATH] [--json] [--import-git | --no-import-git] [--agents-md]
Initialize a repo in the current (or given) directory. In a git checkout, `--import-git` imports history (working files stay untouched; diffs vs last git commit appear in `oak status`), `--no-import-git` starts empty beside it. Prompts on a TTY; exits `2` unattended until chosen, also in a subfolder of a git repo. The checked-out git branch becomes `main`: unless it is the default branch, unattended import exits `2` (`git switch` to it first). `.git` is never deleted. `--agents-md` writes `AGENTS.md` without asking (only that, in an existing repo). `--json` never prompts (`kind: init`, `path`, `branch`, `imported_commit_count`, `git_import: {skipped_paths, skipped_submodules, octopus_merge_count, shallow_git_history, git_branch, git_commit, not_imported: {branches, tag_count, stash_count}, lfs_pointers}`). Oak does not open plain `.git` repos directly; run `oak init --import-git`.

### oak clone [ORG/REPO] [DEST]
Clone from the server (bare `repo` defaults to personal org; omitting repo opens an interactive picker, so always pass it unattended). An Oak repo's URL works, with or without `.git`; another git URL, or a path to a local git repo (`./dir`), imports git history into Oak, and then `oak pull`, `oak push` and `oak finish` work with that git remote: one git commit per push, and a pull request opened or updated through `gh` (merge it on the host; `oak merge` refuses). The flags below are refused with one.
- `--branch NAME` — select open remote branch (bound directly on capable servers; legacy servers clone then fetch).
- `--expected-head FULL` — with `--branch` or `--detached` (pins `main`), server must prove exact open head before creating DEST; never falls back/retries at another head. Combine with `--shallow` independently.
- `--shallow` — newest commit only on selected branch; complete working tree, narrower local history/proof/recovery scope.
- `--path PREFIX` — sparse/view clone (repeatable or comma-separated; `/` for everything); manage later with `oak sparse`.
- `--from LOCAL_CHECKOUT` — seed chunks from an existing checkout of the same repo & origin (refused otherwise). Re-hashes every chunk against server descriptors; commits/trees/refs/head come from server; no credentials/locks/metadata/dirty files copied. Unreadable source forfeits reuse (`seed.skipped_reason`); identity change aborts. JSON adds `seed` counters and `observed.chunks.seeded_from_local_unique`.
- `--detached` — read-only acquisition on detached HEAD at `main` (`result.local_branch: null`, `result.detached: true`; `oak commit` refused until `oak switch -c`). Cannot combine with `--branch`; `--branch main` is refused.
- `--allow-unverified-integrity` — proceed when the pre-download bounded metadata proof stops on budget (never overrides corruption; requires server snapshot pin). Without it, inconclusive proof exits `8` and recommends `--shallow` (never narrows automatically). HTTP 429 retries per `Retry-After` up to 60s, then exits `6`.
- `--allow-legacy-scope` — waive pre-download proof on legacy servers for `--shallow`/`--branch`/`--path`; pull still enforces scope and verifies hashes.
- `--json` — requires explicit `ORG/REPO`; emits one acquisition receipt separating requested scope, proof profile, verified chunk counts, legacy fallback phases, snapshot bindings, and unknown facts (never emits credentials).
- `--server URL` — server URL.

## Working tree

### oak status
- `--json`, `--compact` (bounded JSON with recall metadata), `--porcelain` / `-s, --short` (compact rows), `--reconcile` (apply pending remote-merge reconciliation first).
- Full JSON separates `working_changes` (uncommitted vs HEAD) from `branch_changes` (committed contribution, fork base to head).
- Paths that can't be read are in `unreadable` (`path`, `reason`; compact: `unreadable_count`), never in the changes; `oak commit` refuses while there are any, unless given other paths.
- `recommended_next_commands` (both forms): what to run next, first choice first, from local state only; absent when there is nothing to do.
- `others` (both forms): other open branches the server last said change the same files (`branches`: `name`, `paths`, `path_count`) and folders limited to one open branch at a time that another branch has (`folders`). Up to 15 minutes old (`checked_at`, Unix seconds), refreshed in the background; absent means none known. Expect conflicts in those files: look with `oak diff BRANCH -- PATH`, keep edits there small, and tell the user.

### oak diff [REVS] [PATHS]
Up to two leading revision args (branch, unique ≥4-hex prefix or `HEAD`, each with optional `~N`; or git's `A..B` / `A...B`); remaining args (or after `--`) filter paths.
- Bare `oak diff` opens an **interactive browser**; use `--print`, `--stat`, `--name-only`, or `--json` unattended.
- `oak diff <branch>` — checkout-free branch contribution vs fork point. `oak diff <rev> <rev>` — two revisions (default mode `tree`).
- `--branch` — current branch (commits + dirty files) vs fork point (cannot combine with revision args). `--branch --json` emits `kind: current_branch_diff`, `diff_mode: contribution`, with local lineage evidence (missing ancestry errors, never falls back to `tree`; sparse/permission exclusions are omitted, not deletions; worktree scan is not atomic and does not persist dirty blobs).
- `--mode contribution|tree|net-merge`, `--against BASE`.
- `--json --hunks [--max-bytes N]` — bounded patches (`hunks_truncated`, `patch_omitted`); `--changed-files-limit/-offset` page summaries; continuations preserve scope/quoting/rendering.
- `--exit-code` (exit `1` on diffs or predicted conflicts), `-U N`, `--word-diff`, `-a/--text`, `--name-only` (combines with `--print`).
- `--check [--json]` — flags trailing whitespace, space-before-tab, trailing blank lines at EOF, and conflict markers on added lines (`path:line: problem` or `{path, line, kind}`; exit `1` if found).
- Printed patches use `/dev/null` and `diff --oak` headers (`git apply` applies non-empty edits/adds/deletes, but ignores mode changes, empty-file creates/deletes, and renames).

### oak commit [PATHS]
Local checkpoint of the whole tree or given paths (never pushes by itself; no `-m`).
- `--push` — checkpoint then publish (same auth/reconciliation as `oak push`; local checkpoint survives publish error).
- `--no-verify` — skip pre-/post-commit hooks. `--json --quiet` — silent no-op JSON.
- Literal backslashes in Unix paths are rejected with `InvalidPath` (exit `2`); ignored paths are not scanned.

### oak restore [PATHS] [-s COMMIT] [-f] [--json]
Restore files to HEAD (or `-s` commit: hash, unique prefix, `HEAD~N`). An unknown path exits `2`. `-f` skips prompt (required with `--json`; emits `kind: restore`, `changed`, `reverted`, `deleted`).

### oak reset [PATH] [-f] [--json]
Discard uncommitted changes (whole tree or path; takes no commit, an unknown path exits `2`). `-f` skips prompt (required with `--json`; emits `kind: reset`, `changed`, `reverted`, `deleted`).

### oak undo [PATHS] [--to SAVE] | --list | --save | --clear [--json]
Bring back uncommitted work, never-committed files included, that `reset`, `restore`, `switch --clean`, `pull --abort` or `conflict take` threw away. No prompt: what it replaces is saved first. Repeat to go further back; `--to` picks from `--list`. Returns to the save's branch; never undoes commits. `--save` saves the current files (for hooks). Ignored files are not saved; saves are local and last 14 days.

### oak conflict status|show|take|resolved
Inspect/resolve `oak pull` conflicts: `status [--json]`, `show --json`, `take PATH --ours|--theirs [--json]` (any conflict, deletions included), `resolved PATH... [--json]` (no markers, settled as on disk). See [conflicts-and-recovery.md](conflicts-and-recovery.md).

## Branches & tasks

### oak branch [list|show|diff|review|wait|triage|rename] [--json]
- bare / `list` (`--show-current` prints current name), `show NAME`.
- `diff NAME [--json --hunks]` — checkout-free branch diff, fetching a branch that is only on the server; `diff main` is `diff --branch` (`patch_omitted_reason` explains omissions).
- `review NAME [--merge-preview] [--json]` — checkout-free review evidence (`--merge-preview` adds local uncertified prediction).
- `triage [--remote] [--against main] [--status closed|all] [--only BUCKET] [--limit N] [--analysis-depth D]` — batch analysis (always JSON).
- `rename OLD NEW` — here and on the server; other checkouts follow on their next pull.
- **Remote review/triage bounds:** deduplicates shared bases; max 256 commit IDs/fetch; 128 MiB response bytes + 30s cooperative deadline across prep; tree expansion budget 1M entries / 64 MiB path bytes / depth 256 / 100k unique trees. Exhaustion or missing objects yield explicit unavailable evidence, never a clean merge certification. Read-only (no branch switch or dirty-file scan).

### oak start "SUMMARY" [--name NAME] [--dir DIR] [--private PATH] [--unlock PATH]... [--only FOLDER]... [--no-push] [--no-build-cache] [--json]
Start a task in a new sibling worktree (`../<checkout>-<branch>` or `--dir`; leaves current checkout untouched), branching from `main` (verified online; receipt reports `base_branch`, `base_head`, `base_head_source: "verified_remote"|"unverified"|"cached"|"local_only"`, `base_head_observed_at`, `base_head_error`), slugifying SUMMARY (suffixing `-2`/`-3` on collision, or `--name`), setting description, and pushing.
- Receipt's first field is `worktree`; `cd` there for all task commands.
- `build_caches` lists ignored `target/`/`node_modules/` (up to 3 levels deep) reflinked on CoW filesystems (APFS, btrfs, XFS); `--no-build-cache` skips.
- `--only FOLDER` (repeatable; not with `--private`, `--unlock`, `--no-push`) — makes a standalone checkout holding only those folders, with its own API key: reads/writes only them, pushes only this branch, can't merge, ends when the branch merges or closes. Receipt adds `only[]` and `key` (`id`, `secret` shown once, `clone_command` to run elsewhere with `OAK_API_KEY=secret`). For handing a task to an agent in a container. Not in `oak worktree list`, and `oak finish` doesn't delete it. The key protects the other folders only where the agent can't reach your own login.
- `--no-push` (or unlinked repo) skips push. Receipt separates `metadata_synced` from `pushed` / `pushed_head` / `push_error` / `push_skipped_reason` / `branch_url`. Unchanged branch seed requires server `branch_seed_protocol=parent_head_cas_v1` (explicit `expected_head` CAS + ancestry proof; refuses `parent_head_v1`/unknown versions and never rewinds). Unconfirmed replies give read-only reconciliation commands. Legacy `--worktree [DIR]` and `--clean` remain accepted.

### oak worktree add|list|remove|prune
- `add DIR [--branch NAME] [--no-build-cache]` — CoW-copies local store (`copy: reflink|full`), creates branch named after DIR off `main` (or checks out `--branch`), copies build caches, does not push.
- One branch per checkout: `add --branch`, `switch`, and `switch -c` exit `2` if another worktree holds that branch.
- `list --json` → `checkouts[]` (`path`, `branch`, `current`, `worktree`, `missing`).
- `remove DIR [--force]` — refuses (exit `4`) on dirty files or unpushed/unverified commits; never removes source or current checkout. `prune` drops missing folders. Registry: `~/.config/oak/worktrees.json`.

### oak switch [NAME]
- `NAME` — switch branch (fetches if remote-only), or `-d/--detach HASH` (≥4-hex prefix).
- `-c, --create [NAME]` — create off online-verified `main` (warns and uses local `main` if offline); carries non-colliding dirty files, exits `4` (`local_changes_would_be_overwritten`) on collision (from a detached HEAD, the branch starts at that commit instead: `oak commit`, then `oak pull`). `--clean` discards dirty files.
- `--json` — requires `NAME` or `-c` (`kind: switch`, `branch`, `head`, `previous_branch`, `previous_head`). Bare `oak switch` is interactive.
- **Interrupted switch recovery:** switch journals intent to `.oak/switch-journal.json`. If killed mid-write, status/writes report the exact `oak switch TARGET` to re-run (do not commit or delete the journal). Recovery stops if an affected path was edited post-crash (move it aside and retry); unrelated new files are preserved; a prior `--clean` deletes only originally recorded untracked files.

### oak desc [TEXT] | --file FILE [--append] [--json]
Set branch description (`-` for stdin; becomes squash-merge message). `--append` appends after a blank line and refuses (`description_stale`) if local description is pending/stale vs remote. JSON: `branch`, `description`, `local_saved`, `remote_synced` (`true|false|"unknown"|"not_linked"`).

### oak finish [--desc TEXT | --desc-file FILE] [--keep-worktree] [--json]
Without a flag, keeps the branch's description (refuses if none); with no flag and no commits, publishes nothing. Preflight → save description → checkpoint dirty work → publish → mark ready (`ready`, `ready_error`; an older server leaves it false silently). JSON names completed phase (explicit rejections name a retry; unconfirmed publications give read-only reconciliation commands; retained branch-head ops block push/finish advice until retired). In a worktree from `oak start`/`worktree add`, removes the worktree on completion (`worktree: {path, removed, home, reopen_command}`, recommending `cd` to `home`; kept with `kept_reason` on `--keep-worktree`, conflicts, or risk of losing work).

### oak close [NAME]
Close a branch.
- `--remote --reason R --json` — close remote branch without switching; never moves a local head ahead of/diverged from remote (`local_head.relation`: `same|fast_forwarded|local_ahead|diverged|untracked`, `local_ahead`, `local_only_commits`).
- `NAME@HEX`: short hex is treated as literal branch name if local branch exists, else refused as malformed pin.
- `--remote A@FULL_HEAD B@FULL_HEAD ... --json` — batch close; every target requires exact full-head pin. Per-row statuses: `closed`, `already_closed`, `refused_head_moved`, `not_found`, `rejected`, `read_failed`, `closed_after_head_moved`, `unknown_outcome` (reconcile via `oak branch list --remote --json`), plus `fence_verified` (`true|false|"unchecked"`). Read-then-close fence (a racing push shows as `closed_after_head_moved`). Exit `0` if all closed/already_closed at pin, `5` on refusals/rejections/lost races, `6` if any outcome/fence is unconfirmed.

### oak ready [NAME] [--off] [--json]
Mark a branch (default: current) ready to merge at this checkout's head; refused (exit 6) if the server's head differs, so push first. The next push, close or merge clears it; `--off` clears it by hand. A signal only: merging never asks for it. JSON: `branch`, `ready`, `ready_at`, `head`. List ready branches with `oak branch list --ready` (reads the remote; rows carry `ready`).

### oak branch wait [BRANCH] [--timeout SECONDS] [--on-main-move] [--json]
Wait until pushed branch is `merged`, `closed`, or `conflicts` (exit `5`). Reports `unpublished` if local commits aren't pushed. See [merging.md](merging.md#waiting-until-a-branch-lands).

## Review & merge

### oak merge [BRANCH]
Server-side squash-merge into `main` (nothing runs on the server; test locally first). See [merging.md](merging.md) for `--dry-run --json`.

## History & inspection

### oak log [PATHS]
Arguments are paths, not revisions: a revision, a range, or a path not in the history exits `2`.
- `-n N`, `--oneline`, `-v` (changed files), `--json` (`--oneline` conflicts with `-v`/`--json`).
- `-S TERM` (literal count change), `-G PATTERN` (regex match on changed lines; mutually exclusive with `-S`).
- `--remote [--oneline|--json] [--branch NAME] [--from FULL_HASH] [-n N]` — hash-verified first-parent remote history (default `main`, `-n 20`, max `200`, `merge_source_branch`). JSON unless `--oneline`; no paths, `-v`, `-S`/`-G`.

### oak show [COMMIT] [PATHS] | COMMIT:PATH
A commit's description and its changes since its parent (default `HEAD`; hash, prefix or branch, with optional `~N`). Piped, it prints line counts: add `--print` for hunks, or `--name-only`. `--json [--hunks] [--max-bytes N]` is `oak diff --json` with `kind: show` and `commit` (`hash`, `parent`, `merge_parent`, `branch`, `timestamp`, `author`, `description`). `COMMIT:PATH` prints the file. Downloads what isn't local; a commit never seen here needs its full hash.

### oak blame FILE [--rev HASH] [-L START,END|START,+COUNT] [--json]
Line-level commit/author/date (working tree by default, uncommitted lines have `commit: null`; `main` carries author, branch commits don't). Follows renames and squash merges. Local only (`boundary` / `^` / `history_incomplete` on shallow clones). JSON: `kind: blame`, `hunks[]`, `commits[]` (capped at 2000 lines or 512 KiB; `truncated` + next `-L` in `recommended_next_commands`). Binary/missing exits `2`.

### oak why FILE:LINE|FILE:START-END [-n N] [--json]
Follows a line back through every task that changed it (not only the last), newest first, default `-n 10`, at most 100 lines. Use it before changing code whose reason isn't clear. JSON: `kind: why`, `lines[]`, `tasks[]` (`commit`, `timestamp`, `author`, `branch`, `description`, `path`, `lines[]` as that task left them), `truncated` (+ larger `-n` in `recommended_next_commands`), `history_incomplete` (+ `fetch_error`). An unmerged branch is one task; `commit: null` means uncommitted edits. Downloads older versions of the file when they aren't local. Follows renames and moved lines, also from another file of the same type.

### oak hash
Print current HEAD commit hash.

### oak doctor file --at HEAD|FULL_HASH --json PATH [--max-bytes N] [--output FILE]
Read-only hash-verified inspection of one committed file in local SQLite (no ref/DB/tree mutation; `PATH` is repo-relative, slash-separated, no `..`/`.`/empty/control chars; tracked `.oak/` files supported; `--at` requires `HEAD` or 64 lowercase hex).
- `status`: `verified` (exit `0`), or `path_missing`, `object_missing`, `corrupt`, `budget_exceeded`, `unsupported`, `unavailable` (exit `1`).
- Verifies V1 commit header → canonical trees → decoded blob bytes + `content_sha256` + `storage.{representation, codec, stored_bytes}`. Excludes unhashed V1 change list, ancestor closure, unrelated files, and remote durability (`evidence.proof_scope`). Symlinks hash recorded target bytes.
- `--output FILE`: stages verified bytes to a private temp file and no-clobber renames (refuses existing paths or paths inside `.oak`; writes nothing unless verified).
- **Budgets:** logical blob 16 MiB default (1 B–256 MiB), stored blob +1 MiB; trees 16 MiB each / 64 MiB path total; commit/ref headers 64 KiB; HEAD walk 128 branches; paths 4096 B / 128 components; zstd window 8 MiB. Exhaustion is inconclusive, not corruption.

### oak doctor file --remote --at BRANCH|FULL_HASH PATH [--json] [--max-bytes N]
Hash-verified remote single-file read without cloning (full 64-hex hash or branch name pinned once; no local ref mutation). Plain mode prints exact bytes; `--json` emits `commit`, `head_source`, `blob`, `mode`, `status` (`verified`, `path_missing`, `not_a_file`, `access_denied`, `not_found`, `budget_exceeded`, `hash_mismatch`, `invalid_path`, `unavailable`), UTF-8 `content` (or `content_omitted_reason: "binary"`), and `acquisition`. Only `verified` exits `0`.

## Sparse checkouts

For `--path` clones against boundary-enabled servers, see [Partial checkouts (views)](#partial-checkouts-views). Below is the local sparse cone:

```bash
oak sparse add docs/api          # widen (downloads + writes)
oak sparse set services/billing  # replace cone
oak sparse remove docs/api       # drop prefix
oak sparse disable               # full checkout
oak sparse list --json           # {"sparse":true,"paths":[...]}
```

- Refuses (changes nothing) if uncommitted/untracked files exist in old or new cone, or if incoming content cannot be downloaded.
- Out-of-cone files are carried verbatim by commits, ignored by `status`/`commit` (with warnings if on disk), and cannot be passed to `oak commit <path>` (`oak sparse add` first). Conflicts outside cone tell you to widen.

### Restricted (server-withheld) content
Unreadable directories are omitted in view clones. In older full checkouts, withheld files keep names/hashes but skip content (`status`/`commit` carry them forward; restoring/conflicting fails with access error; editing warns). Once granted access, plain `oak pull` downloads them; never use `oak pull -f` or `oak reset`.

## Sync with the server

### oak push [-f] [--json] [--repo ORG/REPO] [--plan --json] [-r URL]
- `-f` overwrites diverged remote history.
- `--json`: branch, pushed head, remote, review URL, transfer counts (`chunks_required`, `chunks_already_present`, `chunks_uploaded`, `bytes_uploaded`), next commands.
- `--repo ORG/REPO` (env `OAK_REPO`): links unlinked repo non-interactively (creates repo if missing).
- `--plan --json`: read-only preview (`transport`, `publication_blocked`).

### oak pull [-f] [--continue [--allow-markers]|--abort] [--branch-only] [--json] [-r URL]
Fetch current branch, refresh remote descriptions (preserving unsynced local edits; upgraded checkouts warn on mismatch, resolved via `oak branch list --remote --json` + `oak desc`), then merge `main`.
- `-f` discards unpushed local commits and syncs to remote HEAD.
- `--branch-only` skips merging `main` (`parent_sync_deferred`).
- `--json` receipt (conflicts exit `5` with `error`).

### oak fetch [--json]
Refresh local `main` only; never touches working tree (`kind: fetch`, `head_before`, `head_after`, `updated`).

## Account & repos

- `oak login` / `logout` / `whoami [-r URL] [--json]` (`remote`, `username`, `device`, and `grant` for an agent's key).
- `oak auth status [-r URL] [--json]` — active credential source (never secret) and identity; `identity.grant` marks an agent's key, which can't merge.
- `oak auth key list|create NAME|rm ID [--json]` — your API keys. `create` prints the secret once, alone on stdout; `--read-only`, `--only-repo ORG/REPO`, `--expires DAYS`, `--org ORG --group G` (a grant: the key reaches only those groups, for agents).
- `oak org list|show|create|set|members|role|audit [--org ORG] [--json]` — the org itself. `oak org agent list|create|disable|enable|delete|keys|key-create|key-rm` — org agents and their keys (`key-create` prints the secret once).
- `oak repo list [--org ORG] [--limit N] [-r URL] [--json]` — visible repos (`owner`, `name`, `full_name`).
- `oak repo visibility [public|private] [--up-to MARK|--all] [--repo ORG/REPO] [-r URL] [--json]` — inspect or change visibility; `public --up-to MARK` shows the public `main` only as of that mark (org owners/admins; no-op returns `changed: false`; exit `6` on error).
- `oak repo create ORG/NAME [--public] [--folder REPO:PATH]` (`--folder`: a live view of one folder of the org's REPO, not a copy; a merge there is a commit in REPO), `delete ORG/NAME --yes` (restorable 30 days), `archive`/`unarchive`, `transfer NEW_OWNER`, `access [grant USER read|write | revoke USER]` (`--repo`, `--json`).
- `oak webhook [list]|add URL [--event E]... [--secret-file F] [--audience G]|set ID --audience G|--everyone|rm ID` — repo webhooks (write access).
- `oak revert COMMIT [--repo ORG/REPO] [--json]` — server writes a commit undoing COMMIT on its own branch (usually main); refuses if its files changed since. Then `oak pull`. `--branch NAME` instead takes COMMIT out on a new local branch, merging around later work (exit `5` on conflicts: resolve, `oak pull --continue`), to test, push and merge.
- `oak branch reopen NAME [--repo ORG/REPO] [--json]` — reopen a closed branch.

## Groups and path rules

**Groups** control repo access (`read`/`write`), inherited by sub-groups and org agents on the group. Built-ins: `public` (anyone; granting read makes repo public) and `members` (org membership; managed by org owners/admins). Org owners/admins always have full access; group maintainers manage their group and sub-groups. (`oak team` is a legacy alias; `oak group --json` is `schema_version: 2`.)

```bash
oak groups [--org ORG] --json
oak group list|show NAME [--org ORG] --json
oak group create CHILD --parent PARENT
oak group set NAME [--parent P|""] [--description T]
oak group delete NAME
oak group add GROUP USER [--maintainer]          # GROUP=members adds them to the org
oak group remove GROUP USER                     # GROUP=members removes them from the org
oak group invite GROUP USER                     # adds to org + group (owners/admins)
oak group grant GROUP [ORG/]REPO [--role write] # granting public REPO makes it public
oak group revoke GROUP [ORG/]REPO               # revoking public REPO makes it private
oak group agent list --json
oak group agent add|remove GROUP AGENT          # org agents reach only their groups (never built-ins)
```

**Path rules** (edited with `oak access`, in Settings → Access or over the API, never in commits) set ownership and `readers`/`writers` on a directory/file (deepest matching rule owns; access only narrows downward; unreadable rules are hidden). Principals: `@group/name` (legacy `@team/name`), `@user`, `*` (repo readers), `@public`.

```bash
oak access [--repo OWNER/NAME] --json     # visible path_rules
oak owners PATH --json                    # deepest path_rule
oak owners --branch --json                # touched_boundaries ({path, owner_team, changed_files})
oak access add DIR --owner GROUP [--read WHO]... [--write WHO]... [--one-branch]   # org owners/admins
oak access set DIR [--owner G] [--read WHO|--read-default] [--write WHO|--write-default] [--one-branch|--any-branches] [--history from-now|shown | --history-span "FROM..TO WHO"]...
oak access rm DIR
```

Widening readers with `--history from-now` keeps every commit so far with the old readers (`oak access set DIR --read @public --history from-now`). `rm` exposes the folder's whole history. `--one-branch` lets only one open branch at a time change the folder (art, models): a push or merge that changes it while another open branch has it is refused, naming that branch, until it merges or closes. Don't work around the refusal; wait, or ask whoever has it.

`oak finish --json` and `oak merge --json` include the same `impact` block when boundaries exist.

### Encrypted paths
Client-encrypted files and names (`"encrypted": true`, `status --json` lists `encrypted_paths`):

```bash
oak crypt status --json
oak crypt add DIR --owner GROUP --json        # before DIR exists on main
oak crypt grant DIR [--fingerprint FP] --json # list waiting devices, or grant checked FP
oak crypt revoke DIR @user --json             # revokes + new key version
oak crypt rotate DIR [--rewrite] --json
oak device init|list|new|use|forget|remove    # also `oak crypt init`
oak crypt recovery show|set|clear --org ORG
oak start "..." --unlock DIR                  # check out encrypted DIR in worktree
oak start "..." --private DIR                 # summary as encrypted note + generated branch name
oak desc --private DIR "..."                  # encrypted note (only key holders read)
oak export DEST --decrypt DIR                 # otherwise encrypted paths are omitted
```

Rules:
- **Never leak** encrypted contents or filenames into public paths, branch names, public descriptions, or feedback (`oak commit` blocks moves out with `leaves_encrypted_path`; `--allow-decrypt` is human-only).
- Branches touching only one encrypted path store `oak desc` as that path's note; mixed branches have public descriptions (use `oak desc --private`).
- `oak start` leaves encrypted paths out (`left_out`) unless `--unlock DIR` is passed for a task inside `DIR`.
- Agent device keys come via `OAK_DEVICE_KEY` / `OAK_DEVICE_KEY_FILE` (never print); register with `oak device init`, then a human grants it. Never grant or pass `--yes` without explicit human instruction and fingerprint verification.
- Locked folders are omitted; don't recreate them (`oak pull` fetches once granted). `encrypted_path_locked` has no workaround; ask a key holder.

### Partial checkouts (views)
`oak clone ORG/REPO --path DIR` against a boundary-enabled server creates a **view** (requested dirs + spine `AGENTS.md`/`CLAUDE.md` only). Commits stay view-scoped locally; server lands full commits preserving everything outside the view. Prefer one checkout holding all directories a task touches.

```bash
oak clone acme/mono --path apps/web --path libs/ui
oak sparse show --json               # include/exclude prefixes, spine files
oak sparse add libs/shared           # widen (re-acquires checkout)
oak sparse remove apps/web/legacy    # narrow (adds exclude)
```

Changing a view re-acquires the checkout (reusing unchanged local files); refuses (exit `4`) on dirty/untracked files or unpushed commits. `oak sparse disable` is refused in a view (re-clone without `--path`).

### path_outside_view
Writing outside a view causes `oak commit` to exit `4` with `path_outside_view`, `outside_view.paths`, and `recommended_next_commands` (e.g. `oak sparse add libs/ui`). Run those instead of recreating files elsewhere.

### Peeking at the remote without widening
Read-only, permission-filtered (unreadable paths absent), no checkout mutation:
```bash
oak ls --remote libs/auth [--rev BRANCH|HASH] --json  # verified: false (redacted by server)
oak cat --remote libs/auth/README.md                  # hash-verified bytes
```
No server-side search; grep a clone instead.

## Marks

### oak mark SUBCOMMAND [--repo ORG/REPO] [-r URL] [--json]
Named server-side pointer on `main` per deployable/release:

```bash
oak mark list [--changed] --json           # name, commit, behind, owner_group, paths, can_move
oak mark show MARK --json                  # + current_move + in-progress run
oak mark create MARK --path DIRS --owner-group G  # org owners/admins
oak mark paths MARK PATH...|--clear        # set watched paths, or none: followers then hear moves only (admins)
oak mark set MARK [--description T] [--owner-group G|--writers] [--follower A|--no-followers]  # admins
oak mark move MARK COMMIT [--note TEXT] --json    # forward along main only (same commit = redeploy)
oak mark rollback MARK COMMIT --json       # owners or admins (pauses if paths set)
oak mark pause MARK [--note TEXT]          # stop change events (owners)
oak mark resume MARK                       # restart them (owners)
oak mark log MARK [COMMIT] [-n N] [--body TEXT|--body-file F] [--url U] [--move-id ID] --json
oak mark note MARK TEXT [--commit C] [--url U] --json  # e.g. why a deploy is held
oak mark follow MARK|--match 'PAT' [--jobs N] [--check S] [--run S] [--dir D] [--once] [-- ARGS]
oak mark watch MARK [--log] [--timeout S] [--json] # exit 0 pass/live, 1 fail/timeout
oak mark delete MARK --yes                 # the mark and its moves (repo admins)
```

- Commits: `main`, full hash, or unique ≥7-hex prefix. Moving needs owner group (or any writer if unowned) and `write`/`release` API scope. `--follower AGENT` grants `OAK_REPO_ID` and log-writing on a read-only key (cannot move). Create moves are never deployed.
- `follow --run` checks out each move, runs script with `OAK_COMMIT`, `OAK_MARK`, `OAK_MOVE_ID`, `OAK_MOVE_KIND`, `OAK_LINE`, `OAK_REPO_ID`, and logs `"deploying (move #N …)"` → `"live (move #N)"` / `"failed (move #N)"` + output tail (`--once` handles one event; `--json` sends script stdout to stderr). Scripts emit `::step <name>` for live ~5s progress updates (last 200 lines).
- `follow --check` handles **change events** on path-scoped marks (`OAK_EVENT=change`, `OAK_COMMIT`, `OAK_INPUTS`, `OAK_MARK_PATHS`), moving the mark on exit `0` unless it was moved or paused meanwhile (then `--run` deploys) or logging `"failed (change)"`. Failed self-move deploys roll back + pause (or pause if no rollback rights). `--match` runs up to `--jobs` marks in `<DIR>/<MARK>` (default `./oak-marks`).
- **A mark's log:** `log MARK` lists everything that happened (`history` in JSON: `at`, `status`, `commit`, `commits`, `text`, `by`), `log MARK COMMIT` what was written there in full. Nothing is replaced. `--body` is for scripts recording a run (first line = headline, >64 KiB keeps start + end). Passing is recorded by moving the mark, not by a log (`oak report` / `oak mark report` were removed).

## Sites

### oak page SUBCOMMAND [--repo ORG/REPO] [-r URL] [--json]
Static sites at `https://NAME.oak.page/` from a folder on `main` (globally unique DNS label: lowercase/digits/inner `-`, ≤63 chars, no `--` at chars 3–4; `--json` passes server JSON through; bad name exits `2`, server error exits `6`):

```bash
oak page check|create|show|set|rename|deploys|redeploy|rollback|rm NAME ...
oak page list [--org ORG]
oak page create docs --dir public --spa
oak page set docs --password-user ann --password-file pw.txt  # or --no-password
oak page rollback docs [--to ID]
oak open --page docs
oak page domain add|verify SITE DOMAIN
oak page domain list SITE
oak page domain primary SITE DOMAIN [--off]
oak page domain rm SITE DOMAIN --yes
```

Custom domains (org owners/admins, ≤5/site): `add` prints TXT (`_oak-pages.DOMAIN`, re-checked daily, dropped if absent 7 days) + CNAME (`domains.oak.page`; ALIAS/flattened for apex). `verify` exits `1` until TXT is live; `primary` redirects other addresses.

## Retention

Keeps only the newest N versions of files under a directory (commits/trees stay intact so hashes verify; open branch heads and non-matching files are never expired).

```bash
oak retention [--repo ORG/REPO] --json
oak retention set build/out --keep 3       # org owners/admins; deepest rule wins (/ for whole repo)
oak retention remove build/out             # restores expired versions unless reclaimed
oak retention run                          # apply the rules now, not on the server's next pass
```

- **Expired versions:** clone/pull send `retention_protocol=expired_v1`, silently skip `retention_expired` blobs; `switch`/`restore -s` skip them; `diff` notes they're unstored. Policy, not corruption: never `oak pull -f` or re-clone. Legacy clients get HTTP 409 (upgrade or `--shallow`).

- **`oak forget PATH [--yes] [--json]`** (org owners/admins): permanently erases every version of a file except the one on `main` now, on all branches; hashes stay. **No undo**: run it only when the user asks for that file by name, and show them what it prints without `--yes` first. Pushing the content again is refused (HTTP 422): start a new branch from main without it. A leaked key still has to be changed.

## Repo health

- `oak doctor --repo ORG/REPO [-r URL] --verify metadata|existence|bytes [--depth N] [--max-chunks N|--max-bytes N] [--json]` — remote integrity check. `metadata` (default): history and folders only; `existence`: every file is stored; `bytes`: stored files hash correctly (last two require login; `bytes` requires `--depth` + cap). Stops at 10,000 objects / 64 MiB unless capped otherwise. `outcome`: `verified` (`0`), `failed` (`6`), `inconclusive` (`8`, narrow `--depth` or raise `--max-chunks`). May include non-fatal `advisories`.
- `oak doctor blob HASH --repo ORG/REPO [-r URL] [--depth N [--branch NAME]] [--json]` — platform-admin target byte evidence (bounded at 100k chunks / 256 MiB; up to 100k reachable commits on modern servers).
- `oak doctor compact` — compact/upgrade local SQLite database.

## More

- `oak import PATH --repo ORG/REPO [-r REMOTE] [--scratch DIR] [--window-commits N] [--window-mb N] [--dry-run] [--json]` — windowed git→Oak server import with no local Oak copy (re-run to resume; target repo must be empty; writes `commit_map` beside scratch dir; keeps first two merge parents, reporting `octopus_only_commit_count`; zstd-compressed unless `OAK_PUSH_COMPRESSION=off`).
- `oak export DEST [-b BRANCH] [--git-branch NAME] [-f]` — replay branch into git via `git fast-import` (deterministic IDs, preserves author/message/timestamp/same-branch merge parents, ignores `.gitignore`/hooks/signing).
- `oak environment [--json]` (alias `oak env`) — binary's env-var registry (secrets as presence only, URLs sanitized) + update-check config.
- `oak open [--page NAME] [--print|--json]` — open repo or Oak Pages site.
- `oak docs [PAGE] [--search WORDS] [--repo ORG/REPO] [--json]` — read Oak's docs, or a repo's own.
- `oak feedback [-m TEXT|--file FILE]` — send feedback (`-m`/`--file` required unattended, else exit `2`; JSON `{"status":"ok"}`).
- `oak completions [--install] [SHELL]` — print or install bash/zsh/fish completions.
- `oak upgrade [-f]` — signature-verified self-upgrade from `OAK_URL` (single release line).
- `oak skill install [--global]` / `status` / `show [FILE]` — manage bundled agent skill.

Removed commands: `oak ci`/`oak workflow` (replaced by [Marks](#marks)), `oak checkout` (`oak switch -d`), `oak rev-parse` (`oak hash`), `oak info` (`oak status --json`), `oak archive` (`oak export`), `oak branch close` (`oak close`), `oak file inspect`/`oak blob info`/`oak maintenance compact` (moved under `oak doctor`).
