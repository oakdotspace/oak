# Oak command reference

`oak <command> --help` on your installed version is authoritative. Global: `oak [--timings] <command>`.

## Contents

- [Create or get a repo](#create-or-get-a-repo): init, clone
- [Working tree](#working-tree): status, diff, commit, restore, reset, conflict, change capture/export
- [Branches & tasks](#branches--tasks): branch, start, switch, desc, finish, close, split
- [Review & merge](#review--merge): merge (approvals: [Groups](#approvals))
- [History & inspection](#history--inspection): log, blame, hash, agent state, doctor file/tree/refs
- [Sparse checkouts](#sparse-checkouts): sparse, restricted content
- [Sync with the server](#sync-with-the-server): push, pull, fetch
- [Account & repos](#account--repos): key, login/logout/whoami, auth status, repo list, repo visibility
- [Groups and path rules](#groups-and-path-rules): groups, group, access, owners, encrypted paths (crypt, device), approve, partial checkouts, repo move/adopt
- [Roots](#roots): root list, show, create, archive, pull, push (separate timelines, release lines)
- [Marks](#marks): mark list, show, create, move, rollback, moves, log, follow (what has passed what; deploys)
- [Sites](#sites): Oak Pages
- [Retention](#retention): retention list, set, remove; expired history versions
- [Repo health](#repo-health): doctor, doctor blob, doctor compact
- [More](#more): import, bridge, export, environment, open, feedback, completions, upgrade, skill
- Elsewhere: merging, marks and branch review in [merging.md](merging.md)

## Create or get a repo

### oak init [PATH] [--json] [--import-git | --no-import-git]
Initialize a repository in the current (or given) directory. Inside a git
checkout, `--import-git` imports the git history (files on disk are left as
they are; what differs from the last git commit shows in `oak status`) and
`--no-import-git` starts empty beside it. On a terminal it asks; without one
it refuses (exit 2) until you pick. `--json` never prompts and prints one
receipt (`kind: init`, `path`, `branch`, `imported_commit_count`, and
`git_import` with `skipped_paths`, `skipped_submodules`, `octopus_merge_count`,
`shallow_git_history`). Oak does not open a plain git checkout (`.git` with no
`.oak/`) as a repository; run `oak init --import-git` there to import it.

### oak clone [ORG/REPO] [DEST]
Clone from the server. Bare `repo` defaults to your personal org. Omitting
the repo opens an interactive picker — always pass it when unattended.
- `--branch NAME` — select that open remote branch; capable servers bind it to
  the pull and materialize it directly, while legacy servers retain the
  clone-then-fetch behavior
- `--expected-head FULL` — with `--branch` (or with `--detached`, which pins
  the default branch `main`), require the server to prove that
  exact open branch/head before creating the destination, bind it to the pull,
  and materialize that branch directly. The pin never falls back or retries at
  a different head. It does not narrow history; add `--shallow` independently.
- `--shallow` — only the newest commit on the selected branch (the default
  branch when `--branch` is omitted). Its working tree remains complete, but
  local history plus integrity-proof and recovery scope are narrower.
- `--path PREFIX` — sparse clone: check out only files under these prefixes
  (repeatable or comma-separated); manage later with `oak sparse`.
  `--path /` checks out everything.
- `--from LOCAL_CHECKOUT` — seed content from an existing local checkout of
  the same repository (same owner/name and remote origin; refused otherwise
  before anything is created). Only content chunks are reused, each re-hashed
  against the server's descriptors; commits, trees, refs and the head still
  come from the server, and no credentials, locks, refs, metadata or dirty
  files are copied. A source that becomes unreadable mid-clone only forfeits
  reuse (`seed.skipped_reason`); one whose identity changes stops the clone.
  The `--json` receipt adds a `seed` block whose chunk counters partition the
  considered chunks, and `observed.chunks.seeded_from_local_unique`.
- Clone first negotiates a bounded metadata proof. Authentication grants repo
  access but never silently upgrades this to physical object probing; pull
  independently verifies every transferred hash.
- `--allow-unverified-integrity` — proceed only when that bounded proof stops
  on its typed history/tree/path/wall budget. It never overrides corruption.
  Without it, such an inconclusive proof exits `8` and recommends the exact
  `--shallow` retry (clone never narrows on its own). The waiver needs the
  snapshot pin current servers issue with an inconclusive report; older
  servers issue none, so use `--shallow` there. A busy server (HTTP 429) is
  retried per its Retry-After for up to 60s, then fails with exit `6`.
- `--allow-legacy-scope` — when an accessible legacy server lacks proof
  capabilities, waive only the pre-download proof for `--shallow`, `--branch`,
  or `--path`; the pull request still carries the scope and verifies hashes.
- `--json` — require an explicit Oak `ORG/REPO` and emit one acquisition
  receipt on stdout. The receipt separates requested history/materialization
  from the proof profile, counts observed pull entries and unique verified
  chunks, and names transport/disk facts that remain unknown. Legacy fallback
  phases are listed separately, and initial-pull versus final selected-head
  snapshot binding is explicit; no credential value is emitted.
- `--detached` — read-only acquisition: land on a detached HEAD at the default
  branch's head without creating a personal branch (`result.local_branch:
  null`, `result.detached: true`). `oak commit` refuses until `oak switch -c`.
  With `--expected-head FULL` the default branch must be open at that exact
  head (stale pin: refused before any file is created) and HEAD lands there;
  the receipt reports `request.selected_branch: "main"` with
  `selected_branch_snapshot_bound: true`. `--detached` still cannot be
  combined with `--branch`, and `--branch main` stays refused.
- `--server URL` — server URL
- A git URL instead of `ORG/REPO` imports that repository's history into Oak

## Working tree

### oak status
- `--json` — machine-readable; `--compact` — bounded JSON with recall metadata
- `--porcelain` / `-s, --short` — stable compact changed-path rows (like
  `git status --short`)
- `--reconcile` — apply pending remote-merge branch reconciliation first

Full JSON separates `working_changes` (uncommitted, relative to current
HEAD) from `branch_changes` (committed contribution, exact fork base to
branch head).

### oak diff [REVS] [PATHS]
Up to two leading args naming a branch/commit (unique hash prefix ≥ 4 hex
chars) select endpoints; remaining args (or after `--`) filter paths.
- Bare `oak diff` = working tree vs HEAD, **interactive browser** — use
  `--print`, `--stat`, `--name-only`, or `--json` when unattended
- `oak diff <branch>` — branch contribution vs fork point, checkout-free
- `oak diff <rev> <rev>` — two revisions (default mode `tree`)
- `--branch` — whole current branch (commits + dirty files) vs fork point
- `oak diff --branch --json` — the same contribution plus local changes,
  not the named-branch snapshot. Add `--hunks`, `--max-bytes`, and
  `--changed-files-limit` for progressive disclosure; generated continuations
  retain branch scope, path quoting, and rendering choices.
- `--mode contribution|tree|net-merge`; `--against BASE` for branch endpoints
- `--json` with `--hunks` adds patches; `--max-bytes N` bounds them
  (truncation is flagged: `hunks_truncated`, per-file `patch_omitted`);
  `--changed-files-limit/-offset` page the summaries
- `--exit-code` — exit 1 when differences exist (predicted conflicts count)
- `-U N` context lines; `--word-diff`; `-a/--text` for oversized text files
- `--name-only` combines with `--print` (paths only, non-interactive)
- `--check [--json]` — trailing whitespace, space before tab, new blank
  lines at EOF, and leftover conflict markers on added lines, as
  `path:line: problem` or `{path,line,kind}` rows; exit 1 when found
- `--json --fingerprint` — appends `fingerprint` {change_id, base_commit,
  base_tree, result_tree, changed_file_count}; `change_id` equals the id
  `oak change capture` would record for the same tree/paths. Read-only, no
  linked remote needed. Also on `oak status --json --fingerprint`
- `--verify-fingerprint ID [-- PATHS]` — exit 0 when the working tree still
  has that change_id, 1 when it does not
- Printed patches name `/dev/null` (plus `new file mode` / `deleted file
  mode`) for added/deleted files, so non-empty adds/deletes and edits
  round-trip through `git apply`. The header is `diff --oak`, not
  `diff --git`, so `git apply` ignores the mode lines: mode changes,
  empty-file creates/deletes, and renames do not carry over — use
  `oak change export` for those

Current-branch JSON uses `kind: current_branch_diff`, `diff_mode: contribution`,
and local fork/head lineage evidence. Missing ancestry remains an error, never
a fallback to tree mode. Sparse/path-permission exclusions remain outside the
visible comparison; excluded files are not deletions. `branch_head` and the
locally recorded commit count do not identify the dirty result, prove current
remote state, or authorize merging. The worktree is scanned without persisting
dirty blobs; this is not an atomic filesystem snapshot. Existing ordinary
`oak diff --json` and named/two-revision diff shapes are unchanged. `--branch`
still cannot be combined with revision endpoints.

### oak commit [PATHS]
Local checkpoint of the whole tree, or only the given paths. Never pushes by
itself.
- No `-m` — commits are messageless; the branch description is the narrative
- `--push` — checkpoint, then publish pending branch commits
- `--push` uses the same credentials and server authorization as `oak push`.
  The local checkpoint survives a publication error. An explicit rejection may
  report a retry command; an unconfirmed acknowledgement reports no retry and
  supplies read-only reconciliation commands instead. Covered branch-head publications persist a
  bounded local operation record; inspect it after restart with `oak agent
  state --refresh --json --compact`.
- `--no-verify` — skip pre-/post-commit hooks
- `--json --quiet` — machine-readable, no human text

Oak's canonical tree paths cannot represent literal backslashes in Unix
filenames. Working-tree scans reject those paths with `InvalidPath` (exit 2)
before committing; rename the file or directory first. Windows directory
separators still normalize to `/`. Ignored paths are not scanned.

### oak restore [PATHS] [-s COMMIT] [-f] [--json]
Restore files to HEAD (or `--source` commit) state. `-f` skips confirmation.
`-f --json` prints one receipt (`kind: restore`: `changed`, the paths
actually `reverted` and `deleted`); `--json` without `-f` is a usage error,
since it cannot prompt.

### oak reset [PATH] [-f] [--json]
Discard uncommitted changes (whole tree, or one path). `-f` skips
confirmation. `-f --json` prints one receipt (`kind: reset`: `changed`, the
paths actually `reverted` and `deleted`).

### oak conflict status|show|take
Inspect or mechanically resolve an in-progress merge/pull conflict:
`status [--json]` summarizes it, `show --json` gives per-path facts, and
`take PATH --ours|--theirs [--json]` resolves one file by taking a side. See
[conflicts-and-recovery.md](conflicts-and-recovery.md).

### Immutable working-tree change capture

#### oak change capture --json [PATHS...]

Capture the working tree's selected changes as immutable blobs and a derived
tree in the native local SQLite repository without creating a commit, advancing
HEAD or another ref, changing working-tree files, contacting the network, or
using/updating the stat cache. With no paths the scope is full; path arguments
use exact-or-descendant matching and are resolved lexically, so selecting a
symlink selects the link rather than its target. On POSIX, literal backslashes
in physical paths or path arguments are rejected before file bodies are stored,
because Oak's canonical path format cannot round-trip those filename bytes.
Windows path separators remain supported.

Base paths outside the sparse cone are preserved. Restricted and declared
known-loss base paths whose marked blobs are missing locally are also preserved,
even when replacement paths are present in the working tree. Whole-tree capture
reports these exclusions in JSON `warnings` and effective-scope counts, and in
human warnings; present excluded bytes are explicitly reported as not captured.
An explicit path scope containing a present unavailable base path fails with
`capture_scope_excluded` before storing any selected bytes. Restriction remedies
require access from an org admin; known-loss exclusions concern recorded missing
content. Capture never grants access, clears either marker, or recovers content.

The versioned receipt binds repository authority (stored origin, owner, name),
the current branch's effective base commit/tree, requested scope, and a portable
`CanonicalChangeSetV1` identity. That identity is BLAKE3 over domain-separated,
length-framed fields: verified derived base/result trees and canonical ordered
path before/after blob+mode states. It never hashes JSON, rendered hunks,
timestamps, repository names, or commit/ref names.

Receipt path and change samples are capped at 64 items. Their full counts,
omitted counts, and completeness flags make truncation explicit; the identity
still covers the complete canonical scope and change set. The receipt reports
requested scope separately from the effective intersection with the sparse cone
and unavailable-base exclusions. Stored origins are normalized and omit URL
userinfo, query, and fragment data.

Capture reads back and verifies every selected new blob row and each canonical
node identity in the stored result-tree closure, including legacy tree rows.
It does not hydrate or byte-verify unchanged
inherited blobs, so the receipt says that inherited missing objects may remain.
Selected regular-file bodies are currently read whole; backend scheduling
limits aggregate in-flight work, but capture does not claim a strict per-file
memory bound.

Oak's workdir lock excludes cooperative Oak writers during capture. Ordinary
filesystem writers do not honor that lock, so capture is explicitly non-atomic:
per-file before/after metadata plus a second inventory detect observed races and
return `worktree_capture_raced`, but success is not a claim that the filesystem
provided an atomic point-in-time snapshot. Missing base commit/tree objects are
reported as typed incomplete-local-data errors before working bytes are stored.
Only the current v1 Oak object format is supported in this initial slice.

#### oak change export CAPTURE_ID --output FILE [--json]

Export one durable local capture occurrence as a self-contained ZIP64 archive.
The archive contains the complete canonical change descriptor plus deduplicated
logical bytes for every referenced before/after blob. Export opens the SQLite
repository read-only, never scans the current worktree, contacts no remote, and
does not hydrate missing content. It creates a private temporary file in the
output's existing parent and atomically publishes without replacing an existing
file, symlink, or directory. Missing, restricted, known-lost, or corrupt local
content fails before publication. Repositories predating durable capture tables
must be opened with a compatible current Oak binary and recaptured; export does
not migrate or backfill them.

## Branches & tasks

### oak branch [list|show|diff|review|wait|triage|rename] [--json]
- bare / `list` — list branches; `--show-current` prints the current name
- `show NAME` — one branch
- `diff NAME` — checkout-free diff summary of a branch in this checkout;
  `--json --hunks` adds patches. Per-file `patch_omitted_reason` says why a
  patch is missing
- `review NAME` — checkout-free review evidence; `--merge-preview` adds local
  conflict prediction
- `triage` — batch analysis over the open branches (`--against`,
  `--status closed|all`, `--only BUCKET`, `--limit`, `--analysis-depth`);
  output is always JSON
- `rename OLD NEW` — turned off for now (the server answers 503)

Remote review and triage prepare source/target trees and the exact verified
merge-base tree closure through the existing commit-info endpoint. Shared bases
are deduplicated within a triage request. Each fetch accepts at most 256 commit
identities. Source/target and base preparation share 128 MiB of response bytes
and a 30-second cooperative deadline. A memoized structural check runs on cached
and fetched trees before any manifest expansion: distinct prepared roots share
a budget of one million expanded entries and 64 MiB expanded file-path bytes,
with maximum tree depth 256 and 100,000 unique trees. Missing trees are fetched;
budget exhaustion is incomplete evidence, not corruption. Cached complete
manifests need no network fetch. Deadline checks surround parsing and occur in
validation/storage loops; the async timer does not preempt synchronous work or
promise a hard wall-clock limit for the entire review command. These are review
bounds, not new push/pull caps.
Preparation may cache verified objects and refresh remote metadata, but does not
switch branches, move the checkout, or scan/store dirty file bytes. It does not
fetch arbitrary ancestry or all base blob contents: missing ancestry, denied or
missing objects, budget exhaustion, and missing merge-content bytes remain
explicit failures/unavailable evidence, never a clean merge certification.

### oak start "SUMMARY" [--name NAME] [--dir DIR] [--private PATH] [--unlock PATH]... [--no-push] [--no-build-cache] [--json]
Begin a task in one step, always in a new worktree: make a checkout beside
this one (`../<checkout>-<branch>`, or `--dir`; run inside a worktree, it
still goes beside the ordinary checkout) and create a branch there from
main's head (main verified
against the remote on every start; the receipt's `base_branch`, `base_head`,
`base_head_source`, `base_head_observed_at` say what it started from —
`base_head_source: "verified_remote"`, or `"unverified"` with
`base_head_error` when the remote was unreachable and local main was used)
named after SUMMARY (slugified, `-2`/`-3` when taken locally, on the remote or
in another worktree; or `--name`), set its description to SUMMARY, and publish
it. There is no in-place mode: this checkout's branch and files, dirty ones
included, are left alone. The receipt's first field is `worktree`, the folder,
and the first recommended command is `cd` there: run every later command for
the task in it. `build_caches` lists the ignored build folders (`target/`,
`node_modules/`, up to three levels down) copied in from this checkout as
reflinks, so the first build reuses compiled dependencies. They are copied
only where the file system shares blocks (APFS, btrfs, XFS); elsewhere the
list is empty. `--no-build-cache` skips them.
Push is skipped by `--no-push` (and when the checkout is not linked yet). A
push failure keeps the branch; the receipt (`metadata_synced`, `pushed`,
`pushed_head`, `push_error`, `branch_url`) separates metadata visibility from exact head
publication. `pushed: true` includes the verified remote head. An unchanged
branch needs server capability `branch_seed_protocol=parent_head_cas_v1`; an older
server can sync metadata while `pushed` remains false. An unconfirmed reply
names read-only reconciliation commands: inspect before retrying. Ordinary
`oak push` can publish the inherited head without a synthetic checkpoint.
After an empty task follows its parent, the same protocol uses an explicit
`expected_head` CAS and a bounded published-ancestry proof to fast-forward its
remote head. It refuses branch-owned work and never rewinds an advanced target.
Initial-only `parent_head_v1` and unknown versions are refused before a head
publication request; they cannot silently ignore the expected-head fence.
Older scripts' `--worktree [DIR]` and `--clean` are still accepted.

### oak worktree add|list|remove|prune
Parallel checkouts made from this one. `add DIR [--branch NAME]` copies the
local store (copy-on-write where the file system can; receipt `copy`:
`reflink` or `full`) and creates a branch named after DIR's folder from
latest main, or checks out `--branch` if it exists, and copies build caches
like `oak start` (`build_caches`; `--no-build-cache`). Nothing is pushed. One
branch, one checkout: `add --branch`, `oak switch` and `oak switch -c` refuse
(exit 2) a branch another worktree of the repo has checked out, naming the
folder. `list --json` gives `checkouts[]` (`path`, `branch`, `current`,
`worktree`, `missing`). `remove DIR` refuses (exit 4) on uncommitted changes
or commits the server doesn't have (or can't be asked about); `--force`
skips that. It never removes the source checkout or the one you're in.
`prune` forgets worktrees whose folder is gone. Registry:
`~/.config/oak/worktrees.json`.

### oak switch [NAME]
- `NAME` — switch to a branch (fetched from remote when not local), or with
  `-d/--detach`, detach HEAD at a commit (full hash or unique prefix of at
  least 4 hex characters)
- `-c, --create [NAME]` — create off latest main, verified against the remote
  each time (generated name if omitted); keeps dirty files that main didn't
  change and refuses (exit 4, `local_changes_would_be_overwritten`) when main
  changed one; falls back to
  local main, with a warning, if the remote is unreachable
- `--clean` — discard working-tree changes and start from fresh main
- `--json` — one receipt (`kind: switch`, `branch`, `head`,
  `previous_branch`, `previous_head`); needs NAME or `-c`
- Bare `oak switch` is an interactive picker — avoid unattended

### Recovering an interrupted switch

A switch records durable recovery intent before changing files and updates
branch references after materialization. If the process is killed, status and
repository writes report the interrupted switch and name the exact
`oak switch TARGET` command to resume it. Re-run that command; do not commit the
partial working tree or delete `.oak/switch-journal.json`.

Recovery checks affected paths against their original and intended contents
before writing. If an affected path was edited after the interruption, recovery
stops without changing files. Move that edited path outside the checkout to
preserve it, then retry. Newly created files outside the recorded switch paths
are preserved. A prior `--clean` request still authorizes deleting the original
untracked files recorded by that switch; it does not authorize deleting new
unrelated files created after the interruption.
### oak desc [TEXT] | --file FILE [--append] [--json]
Set the current branch description (`-` for stdin). This becomes the
squash-merge message. `--append` adds the text after a blank line instead
of replacing it, and refuses (`description_stale`) when the local
description is pending or stale against the remote. `--json` prints a
receipt: `branch`, `description`, `local_saved`, `remote_synced` (`true`,
`false`, `"unknown"` or `"not_linked"`).

### oak finish [--desc TEXT | --desc-file FILE] [--keep-worktree] [--json]
Finalize the branch: preflight, save description, checkpoint dirty work,
publish. The JSON names the completed phase. Explicitly rejected legs may name
a next manual command; unconfirmed publication reports no retry command and
supplies read-only reconciliation commands instead. A retained branch-head
operation blocks further push/finish advice until it is reconciled and
explicitly retired.
In a worktree made by `oak start` or `oak worktree add`, a finish that
completes then deletes the worktree. `worktree` reports it: `path`,
`removed`, `home` (the checkout it came from; `recommended_next_commands`
starts with `cd` there) and `reopen_command` (`oak worktree add … --branch …`,
run from `home`, to keep working on the branch). It is kept, with
`kept_reason`, under `--keep-worktree`, when `merge_check` reports conflicts
(resolve them there: `oak pull`), or when deleting it would lose work.

### oak close [NAME]
Close a branch.
- `--remote --reason R --json` — close a remote branch without switching to it.
  A remote close (single or many) only updates branch metadata locally; it
  never moves a local head that is ahead of or diverged from the remote. The
  receipt reports `local_head.relation` (`same`, `fast_forwarded`,
  `local_ahead`, `diverged`, `untracked`), `local_ahead: N`, and
  `local_only_commits: true` when this checkout holds commits the remote lacks.
- `NAME@HEX` with a short hex suffix is a branch name when a local branch has
  that literal name; otherwise it is treated as a malformed pin and refused.
- `--remote A@FULL_HEAD B@FULL_HEAD ... --json` — close several remote branches
  checkout-free. Every target must pin its exact head; each branch is closed
  independently and refused (`refused_head_moved`, nothing sent) when its
  remote head differs from the pin. Rows are `closed`, `already_closed`,
  `refused_head_moved`, `not_found`, `rejected`, `read_failed`,
  `closed_after_head_moved`, or `unknown_outcome` (reconcile with `oak branch
  list --remote --json`; never retry blindly). The receipt ends with the final
  open-branch list. The fence is read-then-close (the server close has no
  expected-head precondition): a push racing the close is not prevented; the
  final listing reports it as `closed_after_head_moved` (inspect, reopen if
  needed). Closed rows carry `fence_verified` (`true`, `false`, or
  `"unchecked"` when the final listing was unavailable). Exit 0 only when every
  branch is confirmed closed at its pin (or was already closed), 5 on
  refusals/rejections/lost races, 6 when any outcome or fence re-check is
  unconfirmed.

### oak split [--from BRANCH] [--plan FILE|-] [--dry-run] [--json]
Reorder/drop/split a branch's commits (git rebase -i + histedit split).
Interactive editor by default; `--plan` drives it headless, and `--plan …
--json` prints one receipt (`kind: split`, `written`, `branches` with each
`name` and new `head`). Plan directives,
one per line (`#` comments); every commit appears exactly once:

```
pick <hash>      # replay (unique prefix ok)
drop <hash>      # omit
split <branch>   # start a new branch off main; later picks go there
```

Picks before the first `split` rewrite the source branch in place. Split
segments are parented on main, so each must stand alone on main — a dependent
segment conflicts and **nothing is written**. Preview with `--dry-run`.

### oak branch wait [BRANCH] [--timeout SECONDS] [--on-main-move] [--json]
Wait on a pushed branch until it is merged or closed, or until main moves
and it no longer merges cleanly (exit 5, `event: conflicts`, with the files
and the commands that fix it). Says `unpublished` instead of waiting when
the checkout has commits the server doesn't. See
[merging.md](merging.md#waiting-until-a-branch-lands).

## Review & merge

Ownership-boundary approvals ([Approvals](#approvals)) gate the merge.
Nothing else does: Oak runs none of your code on the server; see
[merging.md](merging.md).

### oak merge [BRANCH]
Squash-merge into `main`, server-side. Test locally first: nothing runs on
the server before or after the merge. See
[merging.md](merging.md) for `--force` (approvals),
`--dry-run --json`, and `--continue`/`--abort`.

## History & inspection

### oak log [PATHS]
- `-n N`, `--oneline`, `-v` (changed files), `--json` (`--oneline` can't be
  combined with `-v` or `--json`)
- `-S TERM` — commits changing occurrence count of a literal (git log -S)
- `-G PATTERN` — commits whose changed lines match a regex (git log -G);
  not together with `-S`
- `--remote --json` — a remote branch's first-parent history without
  fetching it (hash-verified; `merge_source_branch`, `feedback_refs`; `-n`
  defaults to 20, max 200). `--branch NAME` walks another branch (default
  `main`); `--from FULL_HASH` continues from a commit (the page's
  `recommended_next_commands`). Output is JSON; no paths, `-v`, `--oneline`, `-S`/`-G`

### oak blame FILE
- The commit, author and date of each line. Default: the working tree's
  version, uncommitted lines marked (`commit: null`); `--rev HASH` (or unique
  prefix, or branch) for a commit's
- `-L START,END` (`START,+COUNT`; either end may be left out, 1-based)
- `--json` — `kind: blame`; `hunks[]` (`start_line`, `line_count`, `commit`,
  `boundary`, `source_path`, `source_line`, `lines`) over `commits[]`. At most
  2000 lines or 512 KiB; `truncated` with the next `-L` command in
  `recommended_next_commands`
- Squash merges keep their lines, renames are followed. Local only, never
  fetches: `boundary` (`^` in text; `history_incomplete`) means that commit or
  an older one not stored here (shallow clone). Binary and missing files exit 2

### oak hash
Print the current HEAD commit hash.

### oak agent state [--json] [--compact] [--refresh] [--publication-after ID]
One compact JSON document with current state and the next useful agent
actions. `--refresh` also refreshes remote freshness fields and read-only
observations for displayed interrupted branch-head publications. Continue a
bounded publication page with `--publication-after ID`. After separately
accepting an exact operation's unknown outcome, `oak agent publication forget
ID --acknowledge-unknown --json` removes only that local record without network
access; it refuses a record owned by a live process.

### Pinned local file evidence

#### oak doctor file --at HEAD|FULL_HASH --json PATH [--max-bytes N]

Inspect one committed file in a native local SQLite checkout without changing
refs, database contents, or the working tree. `PATH` is repository-relative
(even from a subdirectory), slash-separated, and cannot contain `..`, dot,
empty or control components. Tracked `.oak/` files such as `.oak/attributes` are supported;
paths are looked up only in committed trees, never read from the filesystem.
`--at` is required: `HEAD` resolves once
inside a pinned read snapshot; an explicit revision must be 64 lowercase hex
characters. Branch names and prefixes are unsupported
locally; remote repositories use `--remote` (below). No hydration or working-copy fallback occurs.

The metadata-only JSON binds the local repository root, resolved commit, root
tree, containing tree, path, blob hash, file mode and declared/verified logical
size. `verified` means the V1 commit header binds the root, visited tree objects
are canonical and hash-verified, and the decoded file bytes match their hash
and declared size. It does **not** verify the unhashed V1 change list, ancestor
closure, unrelated files, or remote durability. Symlink content means its
recorded target bytes; no target is followed. Binary bytes are hashed normally.
The canonical empty blob requires no stored payload.
`evidence.proof_scope` repeats the local snapshot source and the `commit_files`,
ancestor-closure, and remote-durability exclusions for machine consumers.

`status` distinguishes `verified`, `path_missing` (proven against visited trees),
`object_missing`, `corrupt`, `budget_exceeded`, `unsupported` and `unavailable`
(e.g. database I/O). Only verified exits 0; reported non-verified evidence exits
1. Usage/backend/open errors use the standard JSON error envelope/exit contract.
No file content is emitted unless `--output` is given.

Verified evidence also carries `content_sha256` (SHA-256 of the logical bytes)
and a separate `storage` object describing the local stored representation
(`representation`, `codec`: `none`/`zstd`/`unknown`, `stored_bytes`). Sizes and
`blob` always describe decoded logical bytes, never codec bytes.

`--output FILE` also writes the verified logical bytes to a NEW file (owner-only
permissions). Bytes are staged in a private temp file beside it and published
with a no-clobber rename only after hash verification; `..` is resolved
lexically against the current directory, and an existing path or a path inside
`.oak` is refused, and nothing is created when the
file does not verify. The JSON `output` object reports `written` and `bytes`.

#### oak doctor tree --at HEAD|FULL_HASH --json [--max-files N] [--max-bytes B]

List one pinned commit's complete path set from the local SQLite snapshot:
per file `path`, `mode`, `blob`, logical `size`, `sha256` and `status`. Every
tree is canonical-hash-verified and every listed file's bytes are verified
against the blob hash. Budgets (default 100000 files / 1 GiB of logical bytes)
stop the listing at an explicit point: `truncated: true` plus
`truncation.limit` and `truncation.next_path`, and a larger-budget command in
`recommended_next_commands`. `complete: true` (exit 0) only when every path was
listed and verified; missing objects stay listed with their own status.

#### oak doctor refs [--json] [--max-branches N]

Every local ref from ONE pinned SQLite read transaction: `current_branch`,
`attached`, legacy `metadata.head`, every branch's own head, parent
inheritance (`effective_head`, `inherited_from`) and the effective HEAD with
its `source` (`current_branch_head`, `parent_inheritance`,
`detached_legacy_head`, `absent`). `disagreements[]` flags e.g.
`legacy_head_differs`, `head_commit_missing`, `parent_cycle`,
`dangling_parent`, `current_branch_unknown`. Exit 0 only when `consistent`.
Read-only; no network.

#### oak doctor file --remote --at BRANCH|FULL_HASH PATH [--json] [--max-bytes N]

Read one committed file from the configured remote without a clone or checkout.
A branch name is pinned once from the remote branch list; a full 64-hex hash is
used as-is (abbreviations are rejected). Only that commit's metadata is fetched,
then the file's bytes come from the permission-checked raw route and are
admitted only when they hash to the pinned manifest entry (cached verified
bytes are reused). Local refs never change. Without `--json` it prints the exact
bytes; `--json` binds `commit`, `head_source`, `blob`, `mode`, `status`
(`verified`, `path_missing`, `not_a_file`, `access_denied`, `not_found`,
`budget_exceeded`, `hash_mismatch`, `invalid_path`, `unavailable`), UTF-8
`content` (or `content_omitted_reason: "binary"`) and an `acquisition` receipt.
Only verified exits 0.

The logical blob budget defaults to 16 MiB and accepts 1 byte through 256 MiB;
stored blob bytes are capped at that budget plus 1 MiB. Trees are capped at
16 MiB each / 64 MiB total along the selected path, commit headers at 64 KiB,
reference fields at 64 KiB, HEAD parent walks at 128 branches, paths at 4096
bytes / 128 components, and zstd decoder windows at 8 MiB.
Exhaustion is inconclusive, never proof of corruption. SQLite raw and zstd blob
codecs are handled explicitly; unknown codecs/formats are not skipped. Existing
legacy tree-entry rows are supported; a schema without codec/content columns is
reported unsupported, never auto-migrated. SQLite may use WAL coordination
sidecars while keeping its normal locking and read-snapshot semantics.

## Sparse checkouts

A partial checkout of some directories. In a clone made with `--path` against
a current server it is a view, and [Partial checkouts](#partial-checkouts-views)
says how a change works there; the rest of this section is the cone an
ordinary checkout gets from `oak sparse set`.

```bash
oak sparse add docs/api        # widen: downloads + writes docs/api, then re-syncs
oak sparse set services/billing # narrow: removes the other paths from disk
oak sparse remove docs/api     # drop one prefix from the cone
oak sparse disable             # full checkout (downloads everything)
oak sparse list --json         # {"sparse":true,"paths":[...]}
```

### oak sparse [list|show|set|add|remove|disable] [--json]
Scope the working tree to path prefixes (the "cone"). Out-of-cone files stay
in the repo and are carried forward verbatim by commits, but aren't
downloaded or written. `set` replaces the cone, `add` extends it, `disable`
returns to a full checkout; each re-syncs the working tree in place.

- A cone change **refuses** (and changes nothing) while uncommitted or
  untracked files sit in the old *or* new cone — the re-sync would overwrite
  or delete them. Commit, `oak reset`, or move them first.
- Content entering the cone is downloaded during the command. If it can't be
  (offline, no remote), the command refuses and the cone stays as it was.
- Work only inside the cone: `oak status`/`oak commit` ignore out-of-cone
  files (both warn when such files exist on disk), and `oak commit <path>`
  outside the cone is an error — `oak sparse add <path>` first.
- `oak restore`/`oak reset` stay inside the cone. A merge/sync conflict on an
  out-of-cone path stops with "widen the cone with `oak sparse add <path>`".

### Restricted (server-withheld) content
Clones of a repo with directories you can't read leave those directories out
(a view). In an older full checkout, files under such a path keep their names and hashes but their content is
withheld, and `oak pull` turns the checkout into a partial one once your work
is pushed. Pull and switch skip them with `N file(s) are under restricted paths — content withheld by
the server (ask an org admin for access)`; status and commit never treat
them as deleted, and commits carry them forward unchanged. Restoring one, or
a merge conflict on one, fails with the same access message. Changes you
make under a restricted path warn at commit time — the server will likely
refuse the push.

Recovery is an access grant, not a repair: once an admin grants access,
plain `oak pull` (even with nothing new upstream) downloads and writes the
newly readable files. Never `oak pull --force` or `oak reset` to "fix"
withheld files.

## Sync with the server

### oak push
- `-f` — force: overwrite diverged remote history
- `--json` — publish and emit the exact branch, pushed head, remote, review
  URL, transfer counts (`chunks_required`, `chunks_already_present`,
  `chunks_uploaded`, `bytes_uploaded`) and next commands as one append-only
  result (regular checkouts)
- `--repo ORG/REPO` (env `OAK_REPO`) — link a fresh repo on first push
  without the interactive org picker (repo is created if missing)
- `--plan --json` — read-only: what push would send (outgoing commits, blobs
  the server already has, `transport`, `publication_blocked`); never mutates
- `-r URL` remote override (env `OAK_REMOTE`)

### oak pull
Pull refreshes remote branch descriptions while retaining unsynced local edits.
Existing checkouts upgraded from versions without description tracking preserve
their old text when it differs from the remote and print a warning. Inspect
`oak branch list --remote --json`, then run `oak desc` on the affected branch
with the chosen description. Successful publication or a matching remote pull
establishes a baseline; subsequent remote edits refresh automatically.
Responses that started before a newer local metadata update cannot overwrite
or acknowledge that update. Retry `oak pull` for a fresh description snapshot.

Fetch the current branch, then merge in `main`.
- `-f` — discard local commits not on remote; sync to remote HEAD
- `--continue` / `--abort` — resume/abandon a conflicted parent-sync
- `--json` — one receipt: heads before/after, parent heads, description,
  convergence (conflicts carry `error`, exit 5)
- `--branch-only` — refresh only this branch and its description; the parent
  is not merged in (status shows `parent_sync_deferred`)
- `-r URL` remote override

### oak fetch [--json]
Refresh local `main` only; never touches the working tree or merges.
`--json` prints one receipt (`kind: fetch`, `head_before`, `head_after`,
`updated`); progress goes to stderr.

## Account & repos

### oak key add / list / remove / use
SSH keys that sign commits. `oak key use PATH` makes every push sign its
commits with `ssh-keygen` (`--off` stops; `OAK_SIGNING_KEY=off` for one
command); `oak key add PATH` registers the public key so they show Verified.
A push refused with "only takes signed commits" needs both. A security key
asks the person for a touch per commit, so expect the push to wait.

### oak login / logout / whoami [-r URL]
Authenticate against an Oak server; `whoami` prints the logged-in username
(`--json`: `remote`, `username`, and `device` when this machine has a device
key). `oak login` signs in through a browser, by password, GitHub or a passkey.

### oak auth status [-r URL] [--json]
Which credential is in use (its source, never the secret) and who you are.

### oak repo list [--org ORG] [--limit N] [-r URL] [--json]
Repositories visible to you on the remote (`owner`, `name`, `full_name`).

### oak repo visibility [public|private] [--repo ORG/REPO] [-r URL] [--json]
With no argument, print whether the repo is public or private. `public` or
`private` changes it; only owners and admins of the owning organization may.
The repo defaults to the current checkout's. Setting the current value is a
no-op (`"changed": false` in JSON). Exit `6` when the repo is not found, the
caller isn't allowed, or the server is unreachable.

## Groups and path rules

**Groups** decide who can reach a repo. An org gives a group `read` or
`write` on a repo, and everyone in the group gets that, along with the agent
keys made for it. Every org has two built-in groups: `public` (anyone,
signed in or not; giving it read is what makes a repo public) and `members`
(everyone in the org: adding someone to it is how they join the org, and
removing them takes them out). Org owners and admins can always read and
write everything, and run `members`. Groups nest: a member of a sub-group counts as a member of every
group above it, and a group's maintainers run it and every group below it.

```bash
oak groups [--org ORG] --json             # the groups you're in (* = this checkout works as it)
oak group list --json                     # the org's groups (--org ORG outside a checkout)
oak group show web --json                 # members, maintainers, repos, parent chain (`ancestors`)
oak group create design --parent eng      # a sub-group (a maintainer of eng may)
oak group add web alice [--maintainer]    # someone already in the org
oak group add members alice               # add someone to the org itself (owners/admins)
oak group remove members alice            # take them out of the org and every group
oak group invite web alice                # adds them to the org first (org owners/admins)
oak group remove web alice
oak group grant web mono --role write     # org owners/admins; `grant public REPO` makes it public
oak group revoke web mono                 # `revoke public REPO` makes it private
oak group agent list --json               # the org's agents and their groups
oak group agent add web deploy-bot        # the agent reaches what web reaches (maintainers of web may)
oak group agent remove web deploy-bot
oak group switch web                      # this checkout works as @group/web (see below)
oak group switch --clear                  # back to your own access
```

An org's **agents** (its own non-human accounts, created under the org's
Settings → Agents) reach what the groups they're on reach, never their creator's
access. A new agent is on no group, so it reaches only public repos until
`oak group agent add` puts it on one. Built-in groups don't take agents.

`oak group switch NAME` makes a 30-day key whose grant is that group and
uses it for this checkout only (the old key is kept in `.oak/` and put back
by `--clear`). You then see and change exactly what the group can; merging
and approving still take your own credentials. It refuses in a checkout of
the whole repo when the group can't read all of it: switch in a
`--path` clone instead. `oak team` is the old name of `oak group` and
still works; JSON from `oak group` is `schema_version` 2 (`group`/`groups`
keys).

A repo's **path rules** live on the server as ownership boundaries: a
directory or a single file, the group that owns it, an approval setting (`required`,
`advisory` or `off`), whether owners may approve their own branch, and who
may read and write it (`readers`/`writers`; `null` means everyone who can
read the repo, or the path). A path belongs to the deepest boundary
covering it. Access only narrows going down: you read a path only if every
boundary above it lets you. These commands always ask the server, with your
credentials, and a boundary over a path you can't read isn't listed:

```bash
oak access --json                         # `path_rules`: every rule you can see (--repo OWNER/NAME: no checkout)
oak owners apps/web/src/app.ts --json     # `path_rule`: the deepest rule covering a path
oak owners --branch --json                # what the current branch touches, with approval state
```

Path rules are edited in the repo's Settings → Access on the web, or over the
API, never in a commit. Principals are `@group/name`, `@name` for one person, `*` for every
repo reader and `@public` for anyone; `@team/name` still reads as
`@group/name`.

### Encrypted paths

A rule can be **encrypted**: its files and their names are encrypted on this
machine before they are sent. Rows and entries in an encrypted path carry
`"encrypted": true`; `oak status --json` lists the paths in
`encrypted_paths`.

```bash
oak crypt status --json                   # each path: unlocked here? key version, key holders
oak crypt add DIR --owner GROUP --json    # make a path encrypted (before it is on main)
oak crypt grant DIR --json                # who is waiting, with fingerprints (grants nobody)
oak crypt grant DIR --fingerprint FP      # the key, to a device a person has checked
oak crypt revoke DIR @user --json         # take it back; new key version
oak crypt rotate DIR [--rewrite] --json   # new key version; --rewrite recommits every file
oak device init                           # this machine's key (also `oak crypt init`)
oak device list|new|use|forget|remove     # your devices; a key for an agent; SSH or hardware keys
oak crypt recovery show|set|clear --org ORG   # the organization's offline recovery key
oak start "..." --unlock DIR              # a task in there: check it out in the worktree
oak desc --private DIR "..."              # the note only key holders read
oak start "..." --private DIR             # the summary as a note, with a generated branch name
oak export DEST --decrypt DIR             # an export leaves encrypted paths out otherwise
```

- Never copy anything from an encrypted path (contents, file names) into a
  public place: another path, a branch name, the public description, a
  feedback item. `oak commit` stops when a file leaves an encrypted path
  (code `leaves_encrypted_path`); `--allow-decrypt` is for a person to decide.
- A branch that changes only one encrypted path: `oak desc` keeps the whole
  text as that path's note. A branch that also changes other files: the
  description is public, so put the private part in `oak desc --private`.
- `oak start` leaves encrypted paths out of the worktree (`left_out` in the
  receipt). Pass `--unlock DIR` only when the task you were given is in there.
- A key of your own comes in `OAK_DEVICE_KEY` or `OAK_DEVICE_KEY_FILE`; never
  print either. `oak device init` registers it; a person then grants it.
- Never grant, and never pass `--yes`, unless the person you work for told
  you to and checked the fingerprint. Holding a key is their decision.
- A locked folder is left out of the checkout; don't recreate it. `oak pull`
  brings it in once it is granted.
- `encrypted_path_locked` means this machine doesn't hold the key. Ask a key
  holder; there is no way around it.

### Impact: what a branch touches

`oak owners --branch --json` is read-only. From the branch's changes
(committed since the fork point, plus uncommitted work) it reports
`touched_boundaries` (`path`, `owner_team` (the owner group), `approval`, `approvers`,
`changed_files`, `approved`), `approvals_enforced`, `missing_approvals`
(boundary paths) and `hidden_missing_approvals` (ones you can't see, never
named). The same `impact` block rides on `oak finish --json` and
`oak merge --json`. It is absent in repos
without boundaries.

### Approvals

Where a touched boundary's approval is `required`, a merge needs an approval
from its owner group, from someone who didn't work on the branch (unless the
boundary allows `self_approve`). `advisory` boundaries show an approval is
wanted but don't block; `off` ones say nothing. Pushing keeps an approval as
long as the branch's changes inside that boundary are unchanged.

`oak merge` is refused with exit 1 and code `approvals_required`, carrying
`missing_approvals` (`path`, `owner_team` (the owner group), `approvers`). `--wait` doesn't
wait: nothing but an approval clears it. Who may force past it is a repo setting (Settings → Access): by default
an org admin, on the branch page only, so `oak merge --force` doesn't. It can
also allow an org admin's own credentials, or no one. A force is audited.

```bash
oak approve feature --path apps/web --json   # one boundary
oak approve feature --json                   # every touched boundary you may
oak approve --repo acme/mono --branch feature --json   # no checkout
```

An approval comes from a person: the branch page, or an API key created with
the `Review` scope under Settings → API keys (`OAK_API_KEY=<key> oak approve`).
`oak login` tokens, ordinary keys and org agents' keys are refused with
`review_key_required`. **Agents: never approve.** Report who needs to.

### Partial checkouts (views)

`oak clone ORG/REPO --path DIR` (repeatable or comma-separated) against a
server with boundaries for the repo gives a **view**: those directories plus
the spine `AGENTS.md`/`CLAUDE.md` files, and nothing else on disk or on the
wire. The checkout records the view and every later command (pull, push,
merge, `oak ls --remote`, …) sends it, so commits stay view commits locally
while the server lands full commits that keep everything outside the view
intact. Elsewhere `--path` makes an ordinary sparse cone (see below).

```bash
oak clone acme/mono --path apps/web --path libs/ui
oak sparse show --json            # in a view: include/exclude prefixes, spine files
oak sparse add libs/shared        # widen
oak sparse remove apps/web/legacy # narrow; part of an included dir becomes an exclude
```

Prefer **one checkout holding every directory the task touches** (one
checkout, one branch, one merge) over several.

Changing a view's directories changes every commit hash, so it re-acquires
the checkout (a clone of the same repo and branch next to it, at the same
history depth; the server leaves out the directories the checkout already
holds and they're copied locally) and moves over only the files that differ;
files already in place are left alone. It **refuses** while there are
uncommitted or untracked files (exit 4) or commits the server doesn't have —
commit and `oak push` first. `oak sparse disable` refuses in a view: clone the
repo without `--path` for a full checkout.

### path_outside_view

A file written outside a view can't be committed: `oak commit` exits 4 with error code `path_outside_view`,
an `outside_view` block (`paths`) and `recommended_next_commands` such as
`oak sparse add libs/ui`. Run those; don't work around it by recreating
files elsewhere. Build errors about a missing sibling directory are the same
signal.

### Moving a repo into another

`oak repo move acme/web --into acme/mono:apps/web --owner-group web` asks the
server to replay `acme/web`'s history into that directory, archive the
source and give the directory a path rule owned by the group (org owners and
admins; with the default force policy the start has to come from the web, and
`--dry-run` shows the plan). An old checkout of the moved repo can carry its
work over with `oak repo adopt`: it clones the new location beside it,
commits this branch's changes there as one commit and leaves dirty files
dirty. A file changed on both sides lands as `<file>.adopted` and the command
exits 5.

### Peeking at the remote without widening your checkout

To decide whether you need another directory at all, read it on the server.
These are read-only, permission-filtered (a path you can't read is simply
absent) and never change refs, the cone or the working tree:

```bash
oak ls --remote libs/auth --json            # a directory at main (--rev BRANCH|HASH)
oak cat --remote libs/auth/README.md        # one file, hash-verified against the pinned commit
```

Listings are redacted by the server, not hash-verified (`verified: false`);
`oak cat --remote` bytes are verified. There is no server-side search: to
search code, grep a clone.

## Roots

A root is a separate timeline inside the same repo, with its own head and no
branches. It starts empty, or from a commit on `main`'s first-parent
history, which is how you keep a release line that takes patches apart from
`main`. A root has an optional owner group (without one, only the org's owners
and admins push to it) and a write mode (`direct` or `sync`). Root commits
never show up on `main` or its branches.

### oak root SUBCOMMAND [--repo ORG/REPO] [-r URL] [--json]
```bash
oak root list [--archived] --json        # roots you can see
oak root show ~stable --json             # owner_group, write_mode, base_commit, head, access
oak root create notes                    # an empty root
oak root create stable --from main --owner-group release   # start at main's head
oak root create hotfix --from FULL_HASH  # start at an older main commit
oak root create scratch --sync           # a sync root instead of a direct one
oak root archive ~stable --yes           # read-only from now on
oak root pull stable [--dir PATH] [--json]   # its files into roots/stable/
oak root push stable [--json]            # that directory as one commit on the root
```
`list`/`show`/`create`/`archive` print the server's JSON unchanged with
`--json`. Inside a root directory (it has a `.oakroot` file) `pull` and `push`
need no root name; elsewhere they need one (exit `2` without it).

- `--from` takes `main` or a full 64-character hash; the server refuses a
  commit that isn't on `main`'s first-parent history (`invalid_base_commit`).
- A root started from `main` begins with that commit, whose parent is on
  `main`, outside the root; pull treats it as the start of the root's history.
  The root holds `main`'s whole tree at that commit, so reading it takes being
  able to read every path of the repo: others see it with `access:
  "metadata"`, no `head`, and get a 403 on pull.
- The checkout ignores every directory a root was pulled into (listed in
  `.oak/root-dirs`), so `roots/NAME/` is never committed to `main`.
- `pull` is three-way per file: files you didn't touch take the root's
  version, files only you changed are kept, and a file changed on both sides
  refuses the whole pull (exit `5`, `error.code: "root_conflict"`,
  `conflict_paths`) until you move your copy aside or pass `--force` to take
  the root's.
- `push` sends only blobs the root's head doesn't have (4 MiB per file,
  64 MiB per push for now), so a patch on a release line doesn't send
  `main`'s files again. If someone pushed since your last pull it exits `5`
  with `error.code: "head_moved"`: run `oak root pull` (your edits are kept),
  then push again. A directory never pulled can't push to a root that already
  has commits, a root from `main` included (`pull_required`, exit `5`).
- Server errors exit `6` with the server's message; a root you can't see is
  a 404.

## Marks

### oak mark SUBCOMMAND [--repo ORG/REPO] [-r URL] [--json]
A mark is a named pointer to a commit on `main`, one per thing that deploys or
releases (`server-prod`, `cli`). A machine follows it: it checks each change
under the mark's paths, moves the mark when the check passes, and deploys
the move. Marks live on the server.

```bash
oak mark list --json                       # name, commit, behind, owner_group, paths, can_move
oak mark show server-prod --json           # + current_move (mover, note)
oak mark create web --path services/web,libs/ui --owner-group web   # org owners/admins
oak mark move web main --note "redeploy" --json
oak mark rollback web 1d9e0c77 --json      # admins, or owners with --allow-group-rollback
oak mark moves web -n 20 --json            # moves, newest first, with its log at each
oak mark log web --json                    # its logs, newest first: what was done with it
oak mark log web 3f2a8b1c                  # its log at one commit, in full
oak mark log web --body "held: migration first"   # write one (at the mark's commit by default)
oak mark list --changed --json             # marks whose folders changed at main's head
oak mark pause web --note "bad config"     # stop change events; `oak mark resume web`
oak mark follow web --check test.sh --run deploy.sh [--dir DIR] [--once] [-- ARGS]
oak mark follow --match 'web-*' --jobs 8 --check test.sh --run deploy.sh   # many marks
oak mark watch web [--log] [--timeout S] [--json]   # follow its run; exit 0 passed/live, 1 failed
```

- `move` is forward only along `main`'s first parents (the same commit again
  is allowed, to redeploy); a commit off `main` is refused. Commits: `main`,
  a full hash, or a unique prefix (7+).
- Moving takes the owner group (org agents on it count), or any writer
  for a mark with no owner group. An API key needs the `write` or the
  `release` scope (a deploy machine's org agent key: `read,release`).
- `--follower AGENT` lists who follows it: only followers get
  `OAK_REPO_ID`, and write its logs with a read-only key; they can't move
  it. A create move is never deployed.
- `follow --run` deploys each move: it checks the commit out into the work
  dir (a clone made the first time), runs the script with `OAK_COMMIT`, `OAK_MARK`,
  `OAK_MOVE_ID`, `OAK_MOVE_KIND`, `OAK_LINE` and `OAK_REPO_ID`, and files the
  mark's log there: "deploying (move #N …)", then "live (move #N)" or
  "failed (move #N)" followed by the output's tail. Newest move
  wins; the state file makes restarts safe. `--once` exits after one event (0
  when none came). Under `--json` the script's stdout goes to stderr.
- Scripts mark steps with `::step <name>` lines. While one runs, the
  follower replaces its log every ~5 s and at each step:
  `checking 3f2a8b1c: test, 6m of ~13m` (estimate from the last passing
  run), the steps with their times, and the last 200 lines. Final logs
  keep the words above. `oak mark watch MARK` prints each step as it starts
  (or why a change waits: follower offline, queued behind a commit) and
  exits 0 when the run passes or goes live, 1 when it fails or `--timeout`
  passes; under `--json`, events are JSON lines on stderr and one document
  goes to stdout. `oak mark show` includes the run in progress.
- A mark with paths (`--path`, `oak mark paths MARK PATH...`, admins) sends
  **change events** when main's head holds something different under them
  (`changed: true` in `list`/`show`). `follow --check SCRIPT` then checks the
  head out, runs the check with `OAK_EVENT=change`, `OAK_COMMIT`,
  `OAK_INPUTS` and `OAK_MARK_PATHS`, and moves the mark there when it exits 0
  (then `--run` deploys that move), or logs "failed (change)" and leaves
  the mark on its last good commit. Each change runs once; the next change
  tries again. The follower's credential must be allowed to move the mark.
  When the deploy of its own move fails, it rolls the mark back (pausing it)
  or, without rollback rights, pauses it. Without `--check` changes are
  ignored; without `--run` a pass only moves the mark.
- `pause` (owners) stops change events, `resume` restarts them; a rollback of
  a mark with paths pauses it. `--match PATTERN` (`*` wildcard) follows every
  matching mark in one long-poll, each in `<DIR>/<MARK>` (default
  `./oak-marks`), up to `--jobs` scripts at once; `--once` handles one round
  and prints `handled[]` and `failed[]`.

- **Mark logs** (`oak mark log MARK [COMMIT]`) are what was done with a
  mark at a commit: one per mark and commit, free text whose first line is
  the headline; the next one there replaces it, and over 64 KiB its start and
  end are kept. With `--body`/`--body-file` (`-` for stdin) it writes one
  (`--url`, `--move-id` go with a body); with only COMMIT it shows that one
  (`log` is null when there is none); with neither it lists the mark's logs
  (`logs[]` with `mark`, `commit`, `headline`, `body`, `url`, `move_id`,
  `author`, `updated_at`; `-n` for how many). Whether a commit passed is the
  mark's move, not a log: read logs, move marks. `oak mark moves MARK` lists
  the moves (what `oak mark log` listed before); `oak report` and `oak mark
  report` are gone and point here.

## Sites

### oak page SUBCOMMAND [--repo ORG/REPO] [-r URL] [--json]
Oak Pages: static sites served at `https://NAME.oak.page/` from a folder of a
repo's `main` branch. Names are globally unique DNS labels (lowercase letters,
digits, inner `-`, max 63, no `--` at characters 3-4); one repo can have many
sites. The repo defaults to the current checkout's. `--json` prints the
server's JSON unchanged.

```bash
oak page check docs                       # is the name free? (exit 1 when taken)
oak page create docs --dir public --spa   # prints https://docs.oak.page/
oak page list [--org ORG]                 # this repo's sites, or an organization's
oak page show docs
oak page set docs --dir site --no-spa
oak page set docs --password-user ann --password-file pw.txt   # or --no-password
oak page rename docs handbook
oak page deploys docs
oak page redeploy docs                    # exit 1 if the deploy fails
oak page rollback docs [--to ID]
oak page rm docs --yes
oak open --page docs                      # open https://docs.oak.page/
```

Custom domains: a site can also answer on domains the org owns. `add` prints
two DNS records: a TXT record at `_oak-pages.DOMAIN` that proves ownership
(keep it; the server re-checks daily and drops a domain whose record has been
gone a week) and a CNAME to `domains.oak.page` (ALIAS/flattened CNAME for an
apex). `verify` exits `1` until the TXT record is visible. Making a domain
primary redirects the site's other addresses to it. Org owner/admin only; up
to 5 per site.

```bash
oak page domain add docs docs.example.com      # prints the TXT + CNAME records
oak page domain verify docs docs.example.com   # exit 1 while the TXT record is missing
oak page domain list docs [--json]             # state, records, live DNS
oak page domain primary docs docs.example.com  # --off to stop redirecting
oak page domain rm docs docs.example.com --yes
```

Server errors exit `6` with the server's message; bad names exit `2`.

## Retention

A repo can keep only the newest versions of the files under a directory.
Older versions keep their commits, trees
and history, so every hash still verifies, but the server stops serving
their content and later reclaims the storage. Content that an open branch
head or a file outside the rule still uses is always kept, so the current
tree is never affected.

### oak retention [list|set|remove] [--repo ORG/REPO] [-r URL] [--json]
```bash
oak retention --json                       # the rules, what they expired, can_edit
oak retention set build/out --keep 3       # newest 3 versions of each file under build/out/
oak retention set / --keep 50              # a whole-repo rule; the deepest matching rule wins
oak retention remove build/out             # expired versions come back unless already reclaimed
```
Changing a rule needs an owner or admin of the repo's organization. Rules
take effect on the server's next retention run (a change queues one).

### Expired versions in clone, pull and diff
Pull and clone send `retention_protocol=expired_v1`, and the server lists
expired versions in `missing_content` with reason `retention_expired`. Oak
records them with the known-lost content: clone and pull skip them and warn
`N historical file version(s) are no longer stored on the server ...`,
`oak switch`/`oak restore --source` to an old commit skip those files, and
`oak diff` against such a version says the server no longer stores it.
This is policy, not damage: don't `oak pull --force`, `oak doctor` or
re-clone to "fix" it. Older Oak versions get an HTTP 409 asking them to
upgrade (or to clone `--shallow`) when history they need has expired.

## Repo health

### oak doctor --repo ORG/REPO [-r URL] --verify metadata [--json]
Inspect remote commit/tree/blob/mapping integrity. `--verify metadata` is the
cheap structural mode. Physical `existence`/`bytes` modes require login;
`--verify bytes` additionally requires `--depth` and an explicit
`--max-chunks` or `--max-bytes`. JSON may include non-fatal operator
`advisories` for safely readable legacy trees above current write policy.
JSON adds `outcome`: `verified` (exit 0), `failed` (exit 6), or `inconclusive`
(exit 8 — the proof ran out of budget; narrow it with `--depth N`).

### oak doctor blob HASH --repo ORG/REPO [-r URL] [--depth N [--branch NAME]] [--json]
Platform-admin, target-only byte evidence. It is deliberately bounded at
100,000 chunks / 256 MiB and reports truncation instead of adding an unbounded
bypass; unrelated reachable blobs do not consume the target byte budget.
Target history is bounded by the server's advertised profile (modern servers
cover up to 100,000 reachable commits). If an older server's smaller history
window is the only truncation, the command succeeds and prints the proven
scope; pass `--depth N` (and optionally `--branch NAME`) to choose an explicit
bounded primary-chain scope.

### oak doctor compact
Compact the local database: convert a database made by an older CLI to the
compact storage format and reclaim space.

## More

### oak import PATH --repo ORG/REPO [-r REMOTE] [--scratch DIR] [--window-commits N] [--window-mb N] [--dry-run] [--json]
Publish a git repository's history to a new server repository one window at
a time, with no local Oak copy (disk stays around one window). Re-run the same
command to resume after an interruption. The repo must have no history of its
own. Then `oak clone ORG/REPO --shallow`. `--dry-run` converts and reports
what would be sent, with per-phase timings, without contacting the server.
When it finishes, the git-to-Oak commit map (`GIT_OID OAK_HASH` per line) is
kept beside the scratch directory (`commit_map` in the receipt). Oak keeps a
merge's first two parents, so commits reachable only through an octopus
merge's later parents are left out (`octopus_only_commit_count`). Large
uploads are sent zstd-compressed (`OAK_PUSH_COMPRESSION=off` to disable);
servers that can't read that get them uncompressed.

### oak bridge push [GIT_URL] [-b BRANCH] [--git-branch NAME] [--no-fetch] [--verify] [--json]
Keep a **git** repository following an Oak branch (`main` by default): append
every commit the git branch doesn't have yet, one git commit per Oak commit
with the same author, message and time (the ids `oak export` gives), then
push. Re-run after merges or on a schedule; a run with nothing new changes
nothing (`up_to_date: true`). `GIT_URL` (a URL or path) is needed on the first
run and remembered in `.oak/bridge/link.json`; without one the mirror stays in
`.oak/bridge/git`. Needs a full clone. The last mirrored pair and the
git-to-Oak commit map are stored in the git repository under
`refs/oak/bridge`, so any full clone carries on from the last run. It only
moves the git branch forward. A git branch holding the history the Oak repo
was imported from is taken up as it is (`commits_adopted`) and Oak's newer
commits go on top. If the branch holds other commits that didn't come
from Oak, or Oak's history no longer contains the last mirrored commit, it
stops with exit 1 and changes nothing. If the git branch is only ahead of Oak
(`git_ahead: true`), nothing is written and the run succeeds. Names and file
modes are compared on every run; `--verify` also reads every file at the head
and checks its content against git's before pushing (`files_verified`). A commit that changes no file this
clone holds gets no git commit (`commits_unchanged`). Receipt
`kind: bridge_push`: `oak_head`, `git_head`, `commits_written`,
`commits_mapped`, `pushed`.

### oak bridge branches [--prefer-oak BRANCH]... [--no-fetch] [--json]
In the checkout `oak bridge push` uses: send every open branch to the linked
git repository as git branch `oak/NAME`, one git commit per run holding the
branch's changes against the main commit it is based on (the git branch only
moves forward). On github.com with a token (`OAK_GITHUB_TOKEN`, `GITHUB_TOKEN`,
`GH_TOKEN`, or a GitHub App via `OAK_GITHUB_APP_ID` + `OAK_GITHUB_APP_KEY`)
each branch gets a pull request titled and described from the branch
description. A pull request merged or closed on GitHub closes its Oak branch;
an Oak branch merged or closed closes its pull request and removes its git
branch. Commits pushed to `oak/NAME` in git come back: the files they changed
become one commit on the Oak branch by the last git commit's author
(`brought_in`), and main merged into the git branch (GitHub's "Update
branch") is merged into the Oak branch too. A pull request opened in git
gets an Oak branch of the same name (`created_in_oak`), which then syncs with
that git branch. A branch with no changes yet waits (no empty pull request). A git branch
`oak/NAME` the bridge has no record of is taken up when it holds the Oak
branch's files exactly. A branch is skipped, with the reason, when both sides
changed the same file or the git branch was rewritten; `--prefer-oak BRANCH`
then puts Oak's files on top of git's commits. While git leads main, a merge
asked for with `oak merge` is carried out here: the branch's pull request is
squash-merged on GitHub at the commit that was asked for (`merged_in_git`),
or GitHub's refusal is reported back. Receipt
`kind: bridge_branches`: `branches[]` with `action` (`written`, `brought_in`,
`created_in_oak`, `merged_in_git`, `unchanged`, `skipped`, `closed_in_oak`, `closed_in_git`), `reason`, `git_branch`, `pull_request`, `pull_request_url`.

### oak bridge lead [git|oak|off] --repo ORG/REPO [--git GIT_URL] [--git-branch NAME] [--hosted on|off] [--json]
Show (no value) or set which side leads `main` for a repo linked to a git
repository. `git`: main follows the git branch; `oak bridge pull` brings its
commits in and merges, uploads and reverts on the server are refused (409),
so the two can't diverge; `oak merge` records the merge instead (exit 0,
`merged: false, merge_requested: true`) and the next `oak bridge branches`
merges the branch's pull request in git. `oak`: main is made in Oak and `oak bridge push`
sends it out. `off` removes the link. Setting takes an org owner or admin;
`--git` is needed the first time. `--hosted on` has the server run the bridge
itself (as you) on servers set up for it (refused for a repo with a path rule
that keeps a folder from some readers, since a hosted run reads everything), so nobody has to run
`oak bridge push|pull|branches`; the receipt then shows `last_run_at`,
`last_run_ok` and `last_run_detail`. Receipt `kind: bridge_lead`: `linked`,
`leader`, `git_url`, `git_branch`, `hosted`.

### oak bridge pull PATH --repo ORG/REPO [-r REMOTE] [--scratch DIR] [--git GIT_URL] [--map-from CHECKOUT] [--json]
For a repo imported with `oak import` whose main follows git
(`oak bridge lead git`): publish the commits the git repository at PATH has
gained since the last run onto main, one Oak commit per git commit, as the
import did. `git fetch` first; it reads PATH's HEAD. It starts from the commit
map the import (or the last run) kept, so run it where the import ran or pass
that `--scratch`. `--git GIT_URL` keeps PATH as a mirror of that repository
(cloned or fetched for you); `--map-from CHECKOUT` takes the commit map from a
checkout `oak bridge push` ran in when this machine has none. Needs an org
owner or admin's credential. A run with nothing
new publishes nothing. Receipt `kind: bridge_pull` with import's fields
(`published_commit_count`, `total_commit_count`, `head`).

### oak bridge status [--json]
The linked git repository, the last mirrored pair and `commits_pending`, from
local state only (`kind: bridge_status`; `problem` says why pending can't be
counted).

### oak export DEST [-b BRANCH] [--git-branch NAME] [-f]
Write the branch's history into a new **git** repo (via `git fast-import`)
and check it out, preserving author, message and timestamp; same-branch
merges keep both parents, so an imported git history exports back to the same
commit ids. Every tracked file is written regardless of `.gitignore`, hooks or
signing config. `-f` writes into a non-empty DEST; in an existing git repo it
overwrites that branch and leaves the working tree alone. The documented
escape hatch off Oak.

### oak export --tree-only --at HEAD|FULL_HASH DEST [--json] [--max-files N] [--max-bytes B]
Materialize exactly one pinned tree — no history replay, no git, no `.oak`.
DEST must be absent or an empty directory. Files are hash-verified and written
to a private staging directory beside DEST (symlinks last; case/Unicode path
collisions abort), which is renamed into place only when the whole tree
verified within budget; otherwise nothing is published and the command exits 1
(`materialized: false`, with the status/truncation that stopped it). Files are
streamed (memory stays flat regardless of file size), and durability comes from
one barrier before the rename (`durability: "synced_before_publish"` on Linux
and macOS, `not_synced` elsewhere) rather than a flush per file. A staging
directory `.<DEST>.oak-export-<pid>-XXXX` left by an interrupted export is
removed by the next export to the same DEST once its process is gone
(`stale_staging_removed`).

### oak environment [--json]  (alias: oak env)
Every environment variable Oak itself reads plus the known dependency-honored
ones (`read_by: "dependency"`: `HTTP(S)_PROXY`, `ALL_PROXY`, `NO_PROXY` and
lowercase forms, `HOME`, `TMPDIR`), whether each is set, and its effective
value (secrets such as `OAK_API_KEY` as presence only; URLs and URL lists with
userinfo/query stripped), plus background network behaviour: the once-per-24h update check
(endpoint, 2 s timeout, when it is skipped, last check). Local only.

### oak open [--page NAME] [--print|--json]
Open the repo on the server in a browser, or with `--page NAME` the Oak
Pages site at `https://NAME.oak.page/` (JSON `target: "pages_site"`).

### oak feedback [-m TEXT|--file FILE]
Send feedback to the Oak team. Non-interactive callers must pass `-m` or
`--file` (`-` for stdin); otherwise the command exits 2. The
`feature-request` alias, optional attribution flags, and submit JSON
`{"id", "ref", "status"}` remain unchanged.

### oak feedback list / oak feedback show ITEM

Read the platform-admin feedback queue with reporter metadata omitted.
`list --status nonterminal --limit 50 --json` returns one bounded page;
use its `recommended_next_commands` or pass `--cursor` for the next page.
`--status all` includes terminal tickets; an exact lifecycle status filters
to that state. Limits are 1–100. `show fb-165 --json` reads one report directly.
Both commands accept `--remote` and `--json` before or after the subcommand;
the child remote wins. Credentials follow the same isolation as link/unlink.
With `--json`, failures emit one standard `schema_version: 1` error envelope
on stdout; human failures use stderr. Exit codes remain 1 for remote errors
and 2 for usage errors.

Responses identify `platform_admin` scope and `live_keyset` consistency:
new insertions do not shift page offsets, but status edits may change
membership. This is not a snapshot or an incremental change feed;
`updated_since` is intentionally unsupported. Contact/identity and internal
metadata are omitted; authored report text can still contain private data.
An old-server or unauthorized 404 is explicit and never falls back to the
unbounded export. This requires the server inventory API to be deployed;
releasing the CLI alone does not activate it.

Newer inventory responses include an opaque per-ticket `revision`; older
responses may omit it. `show` also prints it in human output when available.

### oak feedback transition ITEM

Platform-admin conditional edit, never a legacy PATCH fallback:

```bash
oak feedback show fb-165 --json
oak feedback transition fb-165 --expected-revision TOKEN --status in_progress --json
oak feedback transition fb-165 --expected-revision TOKEN --notes "Investigating" --json
oak feedback transition fb-165 --expected-revision TOKEN --clear-notes --json
```

At least one edit is required. Status and notes may be edited together;
omitted fields are preserved. `--notes` conflicts with `--clear-notes`;
empty notes also clear them. Notes allow 20,000 Unicode characters without
NUL; revision tokens allow 128 bytes without control characters. The ten
lifecycle statuses are unchanged (`nonterminal`/`all` are list filters only).
`--remote` and `--json` work before or after the subcommand, child values win.

The command requires schema1 and numeric `feedback_transition_v1: 1` from
the server capability endpoint. An omitted field (the server's disabled
response) or numeric zero means unavailable, not malformed. Unknown schema or
protocol versions are unsupported; invalid JSON or wrong field types are invalid.
Unsupported/disabled/unauthorized/malformed capabilities cause no mutation.
Use the authorized feedback web interface while unavailable (an older
server); current servers always offer it to platform admins.
Resolution uses bounded redacted detail,
never the legacy private export. Credentials remain scoped to that remote;
redirects are not followed. Reads and mutation responses have 30-second
request deadlines; capability/receipt bodies are capped at1MiB, detail at4MiB.

The exact caller-supplied token is sent even if the detail lookup observes
a newer revision. Success JSON contains `confirmed`, `changed`, feedback ID/ref,
status, previous/new revision, schema and protocol—not notes or reporter fields.
A no-op confirms unchanged state without inventing a new revision. Receipts
must match the requested ticket, token and edits before success is printed.

With `--json`, failures produce the standard `schema_version: 1` error envelope
with `error.code`, `message`, and read-only `recommended_next_commands`.
`error.feedback_transition` adds `transition_sent` and `outcome`: `not_sent`
before any mutation attempt, `rejected` after a definite rejection, or
`unconfirmed` when a sent request may have committed. `transition_sent: true`
means dispatch was attempted, not proof of delivery. Omitted/zero capability
uses code `feedback_transition_unavailable`; endpoint absence/access denial,
unsupported versions, and invalid responses have distinct capability codes.
Do not infer a safe replay from a nonzero exit code.

412 `revision_conflict` requires refresh and reconciliation. A transport error,
5xx, interrupted/oversized/malformed success or inconsistent receipt is
`UNCONFIRMED`: it may have committed. Neither case is automatically retried;
never blindly substitute a refreshed token. The command prints the exact
read-only refresh invocation. Exit codes are0 confirmed,1 remote/unconfirmed
failure,2 invalid arguments or missing credentials. No batch or incremental
feed is implied.

### oak feedback link ITEM / oak feedback unlink ITEM

Admin-only manual links between a feedback item and a branch or commit.
`ITEM` is `fb-165`, `165`, or its raw id.

```bash
oak feedback link fb-165                         # current repo and branch
oak feedback link fb-165 --commit HASH            # commit-only link
oak feedback link fb-165 --branch NAME --commit HASH
oak feedback unlink fb-165 --link-id ID           # unambiguous row
oak feedback unlink fb-165 --commit HASH
oak feedback unlink fb-165 --branch NAME
```

- `--repo ORG/REPO` defaults to the current checkout's repository.
- `link --commit` without `--branch` does not infer the current branch.
- `unlink` accepts only one of `--link-id`, `--commit`, or `--branch`.
  With no selector it uses the current branch. `--link-id` needs no repo;
  commit matching includes branch-plus-commit links. Ambiguity deletes
  nothing and lists exact link IDs to choose from.
- `--server URL` and `--json` work before or after `link`/`unlink`.
  Child `--remote` takes precedence if both positions are supplied.
- JSON schema v1 includes `status`, `feedback_id`, optional `feedback_ref`,
  `link` (or `removed` and `removed_link_id`), and
  `recommended_next_commands`. Unknown link fields and optional `source`
  are preserved. A link's undo recommendation names its exact link ID.
  Undo/relink recommendations and ambiguity commands retain the effective
  remote, so an override cannot silently revert to the checkout origin.
  Every argument is POSIX-shell quoted when needed; response-derived names
  are data, never executable shell syntax. Parse-failure diagnostics do not
  include response values (including serde type-error excerpts).

Credentials are explicit `OAK_API_KEY`, then the login saved for the effective
remote, never a checkout repository key or another server's login. Missing
credentials fail before network access. URL userinfo, query, and fragment
are stripped before lookup or network use; URL basic-auth is not supported.

Number lookup requires the updated server's `GET /api/feedback?status=all`
so spam-marked items remain addressable. Older servers rejecting that query
fail clearly before any write; there is no incomplete default-list fallback.
A raw item ID bypasses number lookup, but link/unlink still requires the
deployed admin feedback-links API. This command does not activate rollout
flags or prove that production has deployed that API.

Exit codes follow feedback's narrow contract: 0 success, 1 server/network or
ambiguity, 2 usage. With `--json`, failures emit one standard error envelope
on stdout; human failures use stderr. Link/unlink errors do not claim whether
a remote mutation committed; remote failures set `retryable: false` and do
not prescribe an automatic retry. The
anonymous-capable feedback submission command retains its separate reporting.

### oak completions SHELL / oak completions --install [SHELL] / oak upgrade [-f]
Shell completions: print the script, or `--install` it into the shell's
completions directory (bash, zsh, fish; shell from `$SHELL` if not named),
printing any startup-file line still needed without editing the file.
Self-upgrade: `oak upgrade` installs the latest release from oak.space
(`OAK_URL`), after checking its signature. There is one release line;
`-f` skips the confirmation.

### oak skill install [--global]
Install this agent skill into the repo's `.claude/skills/` (or
`~/.claude/skills/` with `--global`). Re-run after `oak upgrade` to refresh it.

`oak ci` and `oak workflow` were removed with Oak CI: they print one line
saying so and exit non-zero. Marks replaced them ([Marks](#marks)).

Removed duplicates print the replacement and exit 2: `oak checkout` (use
`oak switch -d`), `oak rev-parse` (`oak hash`), `oak info` (`oak status
--json`), `oak archive` (`oak export --tree-only`), `oak branch close`
(`oak close`). `oak file|tree|refs inspect`, `oak blob info` and
`oak maintenance compact` moved under `oak doctor`.
