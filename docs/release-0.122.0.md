# Oak 0.122.0

Oak 0.122.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
It adds `oak import` for publishing large git histories, makes the CLI easier
for agents to drive, and renames a few flags and JSON fields that meant two
things. Some of those renames change `--json` output: see "Breaking changes"
before you upgrade scripts that parse it.

Object hashes are unchanged, and there's no SQLite migration.

Released source: oak/oak main at the version-bump commit. The previous release,
0.121.0, was built from oak/oak main `1ff8d43f`.

## `oak import`

`oak import PATH --repo ORG/REPO` publishes a git repository's history to a new
repository on the server without building a full local Oak copy first. It
converts and uploads one window of history at a time (`--window-commits`,
default 1000, and `--window-mb`, default 1024), moves the new repository's
`main` forward after each window, and drops the uploaded file content locally
before the next one, so disk use stays at about one window. Running the same
command again after an interruption resumes where `main` stopped. `--dry-run`
converts the history and reports what would be uploaded, with the time each
phase took.

When it finishes, `oak clone ORG/REPO --shallow` gives you a checkout.
`oak init --import-git` still converts a git checkout in place.

## Easier for agents

- `oak branch list --remote` and `oak branch triage` cover open branches by
  default. On a repository with many closed branches the remote list was
  over a megabyte; `--status closed` or `--status all` gets the rest.
- Commands that only print JSON no longer refuse to run without `--json`:
  `oak agent state`, `oak status --compact`, `oak log --remote`,
  `oak branch list|show --remote`, `oak branch review`, `oak branch triage`,
  `oak merge --dry-run`, `oak close --remote` and `oak push --plan`.
- `oak whoami` with `OAK_API_KEY` set asks the server whose key it is,
  instead of saying you aren't logged in.
- `oak switch` with no name and `oak clone` with no repo, run without a
  terminal, are usage errors (exit 2) that say what to pass.
- `-y/--yes` works anywhere `-f` skips a prompt, and every `--limit` takes
  `-n`.
- Every JSON document carries `recommended_next_commands`, and
  `oak root list --json` and `oak page … --json` carry `schema_version`.

## Breaking changes

### `--server` replaces `--remote URL`

`--remote` meant a server URL on some commands (`oak push -r URL`) and "read
the server" on others (`oak log --remote`). The server URL flag is now
`--server URL` on every command that takes one: `push`, `pull`, `fetch`,
`clone`, `login`, `logout`, `whoami`, `auth status`, `import`, `repo`,
`group`, `groups`, `root`, `mark`, `report`, `feedback`, `retention`,
`access`, `owners`, `approve`, `doctor` and `page`. `--remote` is only the switch that reads from the
server, as in `oak log --remote`, `oak branch list --remote`, `oak ls --remote`
and `oak cat --remote`.

The old spellings `-r URL` and `--remote URL` still work on the commands that
took them, so existing scripts keep running, but help, docs and the commands
Oak suggests use `--server`. `OAK_REMOTE` is unchanged.

### `--timings` replaces the global `--verbose`

The global timing flag is now `oak --timings <command>`, and `OAK_TIMINGS=1`
replaces `OAK_VERBOSE=1`. `oak log -v/--verbose` keeps its meaning (show each
commit's changed files).

### JSON

Each of these documents' `schema_version` went up where its shape changed.

- `oak log --json` is one object, `{"schema_version": 2, "kind": "log",
  "commits": [...]}`, instead of a bare array.
- `oak branch list --json` (local or `--remote`) is one object,
  `{"schema_version": 2, "kind": "branch_list", "remote": ..., "branches":
  [...]}`, instead of a bare array, and its rows no longer repeat
  `schema_version`. `oak branch show --json` is unchanged.
- Commit rows from `oak log --json` and `oak log --remote --json` carry
  `description` instead of `description_or_subject`. `oak log --remote --json`
  (`schema_version` 2) drops `next_command`; use `recommended_next_commands`.
- `oak status --json` (`schema_version` 2) drops the top-level `changes`,
  which repeated `working_changes.changes`. `oak status --compact` is
  unchanged.
- `oak branch review --json` and `oak branch triage --json`
  (`schema_version` 2) drop the `checks` block, which was always empty after
  Oak CI was removed. `merge_allowed` is unchanged.
- `oak access --json` and `oak owners PATH --json` (`schema_version` 2) say
  `path_rules`, `path_rule` and `owner_group` instead of `boundaries`,
  `boundary` and `owner_team`, matching what the product calls them.
