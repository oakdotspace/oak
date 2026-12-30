# CLI reference

Every public `oak` command, grouped by what it's for. Run `oak <command> --help` for the same information in your terminal; `oak` with no arguments prints a grouped overview.

This page follows the source on `main`, so it can be ahead of the release you have; `oak <command> --help` describes your build. Commands for Oak staff (`oak doctor blob`) are listed under Staff and recovery commands.

## Global options

| Option | Effect |
|---|---|
| `--timings` | Print per-phase timings to stderr. Goes **before** the command: `oak --timings push`. Same as `OAK_TIMINGS=1`. |
| `-h`, `--help` | Help for any command or subcommand. |
| `--version` | Print the CLI version. |

Most commands that talk to a server take `--server <URL>`. Without it they use `OAK_REMOTE`, then, for work on a checkout, the server it is linked to, then `https://oak.space`. Commands that act on the checkout's own repository there (`oak branch`, `oak ready`, `oak access`, `oak mark` and others) always use its linked server; for those, `--server` goes with `--repo`.

Most commands take `--json` for machine-readable output. Environment variables are listed in [Files and environment variables](configuration.md).

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success. |
| `1` | General error. |
| `2` | Usage error (bad flags or arguments, or an interactive prompt with no terminal). |
| `3` | Repository locked by another `oak` process; retry. |
| `4` | The working tree blocks the operation: uncommitted changes, or an interrupted update to recover first. |
| `5` | Merge or sync conflicts, or a conflict is already in progress. |
| `6` | Network, server, or authentication failure. |
| `7` | Merge prediction couldn't be certified. |
| `8` | An integrity check ran out of budget; inconclusive. |

## Setup and sign-in

### oak init

```text
oak init [PATH] [--json] [--import-git | --no-import-git] [--agents-md]
```

Create a repository in `PATH` (default: the current directory) and put you on a personal branch parented onto `main`. `--json` prints one receipt and never prompts. On a terminal it offers to import an existing `.git` history and to write an `AGENTS.md` for coding agents. Without a terminal, a directory with a `.git`, or inside a Git repository, needs `--import-git` (bring the history over, see [Git import](git.md)) or `--no-import-git` (start empty beside it). What Git has checked out becomes `main`; if that isn't its default branch, Oak asks first, or refuses without a terminal. `--agents-md` writes the `AGENTS.md` without asking; in a directory that is already a repository it does only that. Refuses to run in your home directory.

### oak clone

```text
oak clone [ORG/REPO | GIT-URL] [DEST]
```

Clone a repository and put you on a personal branch. A clone takes `main`'s history and the branch it checks out; other branches are fetched when you switch to them. With no argument, pick from a list. A bare `REPO` means your personal organization. The repository's own URL works too, also written as git writes it (`git@oak.space:ORG/REPO.git`). Any other git URL, or a path to a local git repository, is imported instead, and `oak push` and `oak pull` then [work with that git repository](git.md#work-on-a-github-repository).

| Flag | Effect |
|---|---|
| `--branch <NAME>` | Switch to this remote branch after cloning. |
| `--expected-head <HASH>` | With `--branch`, or with `--detached` for `main`: fail unless the branch is open at exactly this commit. |
| `--shallow` | Only the newest commit on the selected branch (`main` by default). |
| `--path <PREFIX>` | Only these directories. Repeatable or comma-separated. The other directories aren't in the tree at all. `--path /` takes everything. A directory with no files gets a warning. See [Sparse clones](sparse-clones.md). |
| `--detached` | Check out `main`'s head with no personal branch. |
| `--from <CHECKOUT>` | Reuse content from another local checkout of the same repo. |
| `--json` | Print a machine-readable receipt. |
| `--allow-unverified-integrity` | Continue when the server's integrity proof is inconclusive (otherwise exit 8). |
| `--allow-legacy-scope` | Permit a scoped clone on an older server that lacks the bounded integrity proof. Pull may honor the requested scope and still verifies hashes; this waives only the proof before download. |
| `--server <URL>` | Server to clone from. |

### oak login / logout / whoami

```text
oak login  [--server URL]
oak logout [--server URL]
oak whoami [--server URL] [--json]
```

`oak login` signs in through your browser, with a password or GitHub (or prints a URL and asks for a one-time code when there's no browser) and saves a token in `~/.config/oak/credentials`. `whoami` prints the signed-in username, and this machine's device fingerprint when it has one; with `OAK_API_KEY` set it asks the server whose key it is, and what an agent's key is limited to. `logout` removes the saved token and ends it on the server, and removes the key the current checkout stored for that server; it never revokes an API key. See [Install and sign in](install.md).

### oak auth status / oak auth key

```text
oak auth status [--json] [--server URL]
oak auth key list [--json] [--server URL]
oak auth key create NAME [--read-only] [--only-repo OWNER/NAME] [--org ORG [--group GROUP]...] [--expires DAYS] [--json]
oak auth key rm ID [--json]
```

`oak auth status` shows which credential the CLI would use (`OAK_API_KEY`, the checkout's key, or your login) who the server says it belongs to, and what an agent's key is limited to. It never prints the secret.

`oak auth key` lists, makes and revokes your API keys. `create` prints the new key once, alone on stdout, so it can go straight into a secret store. `--read-only` makes a key that can't change anything, `--only-repo` confines it to one repository, and `--expires` makes it stop working after that many days. `--org` with `--group` gives the key a grant: it then works only in that organization's repos and reaches only what those groups reach, never your own access. Use that for a key you hand to an agent. `rm` (or `revoke`) takes the key's id from `list`.

### oak repo

```text
oak repo list [--org ORG] [--limit N] [--json] [--server URL]
oak repo create OWNER/NAME [--public] [--description TEXT] [--folder REPO:PATH] [--json] [--server URL]
oak repo delete OWNER/NAME [--yes] [--json] [--server URL]
oak repo archive [--repo OWNER/NAME] [--json]
oak repo unarchive [--repo OWNER/NAME] [--json]
oak repo transfer NEW_OWNER [--repo OWNER/NAME] [--json]
oak repo access list [--repo OWNER/NAME] [--json]
oak repo access grant USER read|write [--repo OWNER/NAME] [--json]
oak repo access revoke USER [--repo OWNER/NAME] [--json]
```

`list` shows repositories you can see (public ones only when signed out); `--limit` defaults to 200. `create` makes an empty repository owned by an organization or by you, private unless `--public`; with `--folder company:libs/ui` it shows that folder of another of the organization's repositories instead ([A folder as its own repository](folder-repos.md)). `delete` takes it off the server; its organization's Settings page can bring it back for 30 days. `archive` makes a repository read-only and `unarchive` undoes it. `transfer` gives it to another organization, or to you (pass your username); its name stays the same. `access` lists the groups and people that can read or write it, and `access grant`/`access revoke` give one person their own Read or Write. Prefer a group (`oak group grant`); a grant to one person is for an outside collaborator. Subcommands that act on one repository use this checkout's unless `--repo` names one.

### oak skill

```text
oak skill install [--global] [--json]
oak skill status [--json]
oak skill show [FILE]
```

`oak skill install` writes the bundled `oak-vcs` agent skill into `./.claude/skills/` (or `~/.claude/skills/` with `--global`). `oak skill status` reports each installed copy as `current`, `stale` or `missing` against this CLI and names the install command that refreshes a stale one. `oak skill show` prints `SKILL.md`, or a reference file such as `commands.md`, to stdout. See [Working with agents](agents.md).

### oak upgrade

```text
oak upgrade [-f|-y]
```

Upgrade to the latest signed release. There is one release line. `-f` (or `-y`, `--yes`) skips the confirmation.

### oak completions

```text
oak completions <bash | zsh | fish | elvish | powershell>
oak completions --install [bash | zsh | fish]
```

Print a shell-completion script. `--install` writes it to the shell's completions directory instead (the shell comes from `$SHELL` if not named) and prints any startup-file line the shell still needs. Tab completes org and repo names from the server too (`oak clone zach/<Tab>`). See [Shell completion](install.md).

## Working tree

### oak status

```text
oak status [--json [--compact]] [--short | --porcelain] [--reconcile]
```

Show modified, added, and deleted files. `--short` / `--porcelain` print Git-compatible short rows; `--json` adds `recommended_next_commands`, what to run next; `--json --compact` is bounded output for agents; `--reconcile` applies any pending reconciliation after a remote merge first. Files and folders that can't be read are listed separately, with the reason, not as deleted (`unreadable` in the JSON, stderr beside the short rows); `oak commit` refuses while there are any, unless you name other paths to commit.

It also says when another open branch is [changing the same files](branches.md#who-else-is-in-a-file) (`others` in the JSON, stderr when piped).

### oak diff

```text
oak diff [REV [REV]] [PATHS...] [options]
oak diff REV..REV | REV...BRANCH [PATHS...] [options]
```

Show changes. With no revision: the working tree against your last checkpoint. One branch name: what that branch contributes, no checkout needed; a branch that's only on the server is fetched. `main`: this branch against `main`, the same as `--branch`. One commit: that commit against the working tree. Two revisions, or `REV..REV`: between them. `REV...BRANCH`: what the branch did since it left REV. A commit is a hash, a unique prefix or `HEAD`; `~N` after it, or after a branch, is the Nth one before. Older commits whose files aren't stored here are downloaded. On a terminal, opens the full-screen viewer.

| Flag | Effect |
|---|---|
| `--branch` | The whole current branch (checkpoints + uncommitted) against where it forked. |
| `--against <BRANCH>` | Base for a branch endpoint (default: its parent). |
| `--mode <contribution \| tree \| net-merge>` | Perspective for branch endpoints. See [Reviewing](reviewing.md). |
| `--print` | Print a unified diff instead of opening the viewer. |
| `--stat` | Per-file added/removed counts. |
| `--name-only` | Only the changed paths. |
| `--word-diff` | With `--print`: mark changes within lines. |
| `-U, --unified <N>` | Lines of context. |
| `--check` | Report whitespace errors and conflict markers; exit 1 if any. |
| `--exit-code` | Exit 1 if there are differences, 0 if not. |
| `-a, --text` | Treat large text files as text. |
| `--json` | Machine-readable summary. Add `--hunks` for patch text, `--max-bytes <N>` to cap it, `--changed-files-limit` / `--changed-files-offset` to page. |
| `--line-numbers` | With `--json --hunks`, each file's `hunks` carry `old_line` / `new_line` per line. With `--print`, hunk lines are prefixed with their line numbers; that output is for reading, not for `apply`. Also on `oak branch diff`. |
| `--remote <OLD> <NEW>` | Diff two exact commits on the server, with `--json` or `--print`. |

### oak commit

```text
oak commit [PATHS...] [--push] [--no-verify] [--allow-decrypt] [--json] [--quiet]
```

Save a local checkpoint of every change (or only those under `PATHS`). Takes no message: `-m` is refused; describe the branch with `oak desc`. `--push` publishes afterwards; `--no-verify` skips [hooks](making-changes.md). A commit that takes a file out of an [encrypted path](encrypted-paths.md) stops unless `--allow-decrypt` is given.

### oak restore

```text
oak restore [PATHS...] [-s COMMIT] [-f] [--json]
```

Restore files (or everything) to the last checkpoint, or to `COMMIT` (a hash, a unique prefix or `HEAD~N`). A path that is neither here nor in that commit is an error. Asks first unless `-f` (or `-y`, `--yes`); `--json` needs it.

### oak reset

```text
oak reset [PATH] [-f] [--json]
```

Discard uncommitted changes: everything, or under `PATH`. It takes no commit, and never moves the branch. Asks first unless `-f` (or `-y`, `--yes`); `--json` needs it. `oak undo` brings them back.

### oak undo

```text
oak undo [PATHS...] [--to SAVE] [--json]
oak undo --list [--json]
oak undo --save [--json]
oak undo --clear [--json]
```

Bring back uncommitted work that `oak reset`, `oak restore`, `oak switch --clean`, `oak pull --abort` or `oak conflict take` threw away: everything, or `PATHS`. Run again, it goes further back; `--to` picks a save from `--list`. It returns to the branch the save was made on, and never undoes a commit. `--save` saves the files as they are now; `--clear` deletes every save. See [get lost work back](making-changes.md#get-lost-work-back).

## Branches

### oak start

```text
oak start SUMMARY [--name NAME] [--private PATH] [--unlock PATH]... [--no-push] [--dir DIR] [--no-build-cache] [--json]
oak start SUMMARY --only FOLDER [--only FOLDER]... [--name NAME] [--dir DIR] [--json]
```

Begin a task in a new worktree: make a checkout beside this one, create a branch there from `main`'s head named after `SUMMARY`, set its description to `SUMMARY`, and push it. This checkout is left as it is. Build caches (`target/`, `node_modules/`) are copied in as reflinks where the file system allows. The receipt's `worktree` names the folder; work there, and `oak finish` there removes it. A push failure keeps the branch, and the receipt says what to retry. See [Working with agents](agents.md).

| Flag | Effect |
|---|---|
| `--name <NAME>` | Branch name to use instead of the slugified summary. |
| `--private <PATH>` | Keep the summary as the note of this [encrypted path](encrypted-paths.md), and give the branch a generated name. |
| `--unlock <PATH>` | Check out this encrypted path in the worktree. Encrypted paths are left out otherwise. With `--no-push`, or when the push fails, the worktree holds the ones this checkout does. |
| `--only <FOLDER>` | Make a checkout that holds only this folder, with an API key that reads and writes only it and pushes only this branch. Repeat it for more folders. |
| `--no-push` | Don't push the new branch. Also skipped when the checkout isn't linked to a remote yet. |
| `--dir <DIR>` | Folder for the new worktree (default: beside this checkout, named after the branch). |
| `--no-build-cache` | Don't copy build caches (`target/`, `node_modules/`) into the worktree. |
| `--json` | Print a machine-readable receipt. |

With `--only`, the checkout is a clone of its own, made with a [key for one task](api-keys.md#a-key-for-one-task) that it keeps as its credential. The key stops working when the branch is merged or closed. The receipt prints the key once, with the command that makes the same checkout in a container or on another machine. Files of the repository outside the folders aren't in the checkout or its database. It isn't listed by `oak worktree list`; delete the folder when you are done with it.

### oak worktree

```text
oak worktree add DIR [--branch NAME] [--no-build-cache] [--json]
oak worktree list [--json]
oak worktree remove DIR [--force] [--json]
oak worktree prune [--json]
```

A worktree is a second checkout of the repository, on its own branch, made from the one you're in. Use one per parallel task. `add` copies this checkout's local store (copy-on-write on APFS, btrfs and XFS) and creates a branch named after `DIR`'s folder from the latest `main`; `--branch` names the branch instead, and checks it out if it exists. Build caches (`target/`, `node_modules/`) are copied in as reflinks unless you pass `--no-build-cache`. After that the worktree is an ordinary checkout: commit, push and `oak finish` there as anywhere.

A branch can be checked out in only one worktree: `add --branch` and `oak switch` refuse one another worktree has, and say where. `list` shows this repository's checkouts and their branches. `remove` deletes a worktree folder. Unless you pass `--force`, it refuses while the worktree has uncommitted changes, or commits on any of its branches that neither the server nor another checkout has, and when it can't ask the server. Merged branches don't hold it up. `prune` forgets worktrees whose folder you deleted yourself.

Any number of `oak start` and `oak worktree add` commands can run at once from one checkout: each gets its own folder and branch name. If one is interrupted, `list` shows what it left as unfinished (`unfinished` and `interrupted` in the JSON), and `oak worktree remove --force DIR` deletes it. Worktrees are recorded in `~/.config/oak/worktrees.json`. If that file is damaged, Oak goes on with the records it can still read, warns, and keeps the damaged file beside it as `worktrees.damaged-1.json`.

### oak switch

```text
oak switch [NAME] [-c] [--clean] [-d] [--json]
```

Switch to a branch (fetching it if needed). With no name, pick from a list; that picker can't run unattended, so pass a name (or `-c`) in scripts and with `--json`.

| Flag | Effect |
|---|---|
| `-c, --create` | Create a branch off the latest `main` and switch to it. The name is optional. |
| `--clean` | Start from the latest `main` and discard working-tree changes. |
| `-d, --detach` | Treat `NAME` as a commit (full hash or a unique prefix of 4+ characters) and detach HEAD there. |
| `--json` | One receipt: the branch and head now checked out, and the ones before. |

### oak desc

```text
oak desc [DESCRIPTION | --file FILE] [--append | --private PATH] [--json]
```

Set the current branch's description, the commit message it will merge with. `--file -` reads stdin; `--append` adds a paragraph and refuses if your copy is stale. `--private PATH` sets the note of an [encrypted path](encrypted-paths.md) instead. See [Descriptions](branches.md).

### oak branch

```text
oak branch [--show-current] [--json]
oak branch list [--remote] [--ready] [--status open|closed|all] [--limit N] [--after CURSOR] [--all] [--json]
oak branch show [NAME] [--remote] [--json]
oak branch rename <OLD> <NEW>
oak branch reopen <NAME> [--repo OWNER/NAME] [--json]
```

List branches, print the current one, or show one branch's details (default: the current one). `--remote` reads the server and prints JSON; `oak branch list --remote` lists open branches unless you pass `--status closed` or `--status all`, the 1,000 most recently active by default: `--limit N` changes how many, and when more follow the JSON has a `next_cursor` to pass to `--after` (and the command for the next page in `recommended_next_commands`). `--all` reads every page. `--ready` lists only branches marked ready (see `oak ready`), and reads the server like `--remote`. `oak branch rename <old> <new>` renames a branch without altering commit hashes. To close a branch, use `oak close`; `oak branch reopen` opens a closed one again. Other `oak branch` subcommands: `triage`, `review` and `diff`.

### oak close

```text
oak close [NAME...] [--remote] [--reason TEXT] [--json]
```

Close a branch (default: the current one). After closing the current one, `oak switch -c` starts a new branch. `--remote --json` closes pushed branches without switching to them, several at once. `--reason` records why in the audit log.

To close a fleet of remote branches only if they haven't moved, pin each one to the head you reviewed:

```bash
oak close --remote --json --reason superseded \
  feature-a@FULL_64_CHAR_HEAD feature-b@FULL_64_CHAR_HEAD
```

The pin is a check, not a lock. The CLI reads each branch's remote head and refuses to close one that differs from its pin, but the server's close has no expected-head condition. A push that lands between that read and the close is not prevented; the CLI re-checks afterwards and reports `closed_after_head_moved` (exit 5), or `fence_verified: "unchecked"` (exit 6) if it couldn't re-check. Exit 0 means every branch was confirmed closed at its pin. Branches are closed independently, so some may succeed while others fail. Each branch's row says `closed`, `already_closed`, `refused_head_moved` (nothing was sent), `closed_after_head_moved`, `unknown_outcome` and so on. After any non-zero exit, read the final open-branch list (`oak branch list --remote --json`) before doing anything else, and don't retry an `unknown_outcome` blindly.

### oak ready

```text
oak ready [NAME] [--off] [--json]
```

Mark a branch (default: the current one) ready to merge, at the head this checkout has. The server refuses if that isn't the branch's head there, so push first. The next push clears it, and so do closing and merging. `oak finish` marks the branch ready once everything is published. `--off` clears it. It is a signal for whoever reads the branch list (`oak branch list --ready`, the Branches tab); merging never asks for it.

### oak finish

```text
oak finish [--desc TEXT | --desc-file FILE] [--keep-worktree] [--json]
```

Check that the branch can publish, then set the description, checkpoint, push, and mark the branch ready (see `oak ready`). Without `--desc` or `--desc-file` the branch keeps its description, and finish refuses if it has none. If the check (the preflight) refuses, finish changes nothing. In a worktree made by `oak start`, finish then removes the worktree and says where to `cd` back to; it keeps it when the branch conflicts with `main`, when another branch there has unpushed commits or files changed meanwhile, with `--keep-worktree`, or when it pushed to a [git repository](git.md#work-on-a-github-repository), which can't give the Oak branch back for changes a review asks for. The branch still has to be merged, and finish prints the command. With no description given, a branch with no commits isn't published; finish only removes the worktree.

The JSON names the phase that completed. A step that was clearly rejected may name a next command. A publication whose outcome is unconfirmed (the request may have landed but the reply was lost) names no retry command: it points at read-only checks instead. Run those, don't push again until you know. See [Working with agents](agents.md) and [Unconfirmed publications](agents.md).

## Merging and conflicts

### oak merge

```text
oak merge [BRANCH] [--dry-run [--offline]] [--json]
```

Squash-merge a branch (default: the current one) onto `main` and close it. The branch description becomes the commit message. See [Merging and conflicts](merging.md).

| Flag | Effect |
|---|---|
| `--dry-run` | Predict the merge and change nothing. Output is JSON. The prediction is certified against the server's current `main`; exit 7 means it couldn't be certified. |
| `--offline` | With `--dry-run`: make no network request. The prediction uses your local `main` and is reported uncertified (exit 7). |

### oak conflict

```text
oak conflict status [--json]
oak conflict show [--json]
oak conflict take <PATH> (--ours | --theirs) [--json]
oak conflict resolved <PATH>... [--json]
```

Inspect a conflict from `oak pull`, and resolve a file by taking one side: of every conflict block, or of the whole file where there are no markers (a binary, a file one side deleted). `resolved` says that a file without markers is settled as it is on disk. See [Resolving conflicts](merging.md).

## Syncing

### oak push

```text
oak push [--repo ORG/REPO] [-f] [--json] [--plan --json] [--server URL]
```

Publish the current branch. In a clone of a git repository this pushes a git branch and opens or updates its [pull request](git.md#work-on-a-github-repository). `--repo` (or `OAK_REPO`) links a new repo on its first push without a prompt; the organization must exist, and the repo is created. `-f` overwrites a diverged remote branch. `--plan --json` reports what would be sent without sending it; before a first push, add `--repo ORG/REPO` to name the destination (nothing is linked or created). Afterwards it names other open branches [changing the same files](branches.md#who-else-is-in-a-file), if the server has answered by then.

### oak pull

```text
oak pull [--branch-only] [-f] [--json] [--server URL]
oak pull --continue [--allow-markers] | --abort
```

Fetch new commits on your branch, then merge the latest `main` into it. `--branch-only` skips the merge; `-f` matches the server's branch: local commits it doesn't have move to a `<branch>.orphaned-…` branch, and uncommitted changes make it refuse. `--allow-markers` commits resolved files even where a line looks like a conflict marker.

### oak fetch

```text
oak fetch [--server URL] [--json]
```

Refresh your copy of `main` without touching your branch or files. It also fetches any history of your branch that is missing from this clone.

### oak sparse

```text
oak sparse [--json]
oak sparse list [--json]
oak sparse set <PREFIX...> [--json]
oak sparse add <PREFIX...> [--json]
oak sparse remove <PREFIX...> [--json]
oak sparse disable [--json]
```

Show or change the directories a [sparse checkout](sparse-clones.md) holds. In a clone made with `--path`, a change needs a clean working tree with everything pushed, and `disable` is refused.

## History and inspection

### oak log

```text
oak log [PATHS...] [-n N] [--oneline] [--verbose] [-S TERM | -G REGEX] [--json]
oak log --remote [--oneline | --json] [--branch NAME] [--from HASH] [-n N]
```

Show history, full-screen on a terminal. `-S` finds commits that add or remove a string, `-G` commits with a changed line matching a regex. Arguments are paths, not revisions; one that names no file here or in the history is an error. `--remote` reads a branch's history from the server without fetching it, as JSON unless you pass `--oneline`.

### oak show

```text
oak show [COMMIT] [PATHS...] [--stat | --name-only | --print] [--json]
oak show COMMIT:PATH
```

Show a commit's description and what it changed since the one before it. COMMIT is a hash, a unique prefix, a branch (its newest commit) or `HEAD` (the default), and `~N` after it is the Nth one before. PATHS limit the changes shown. On a terminal the changes are full hunks; elsewhere they are line counts, and `--print` gives the hunks. `--json` is the `oak diff --json` document plus `commit`, and takes the same `--hunks`, `--max-bytes`, `--changed-files-limit` and `--changed-files-offset`. `-U`/`--unified <N>` and `-a`/`--text` work as in `oak diff`.

`COMMIT:PATH` prints that file as the commit has it.

Commits and files that aren't stored here are downloaded; a commit this checkout has never seen needs its full hash.

### oak blame

```text
oak blame FILE [--rev HASH] [-L START,END] [--json]
```

Show the commit, author and date each line of a file comes from. Without `--rev` (a commit hash, unique prefix or branch) the lines are the working tree's, and ones you haven't committed say so. `-L` (`--lines`) limits it to some lines: `10,20`, `10,+5`, `10` (to the end) or `,20`. Renames are followed. Reads local history only; see [history](history.md#who-wrote-a-line).

### oak why

```text
oak why FILE:LINE [-n N] [--json]
```

Show the tasks that shaped a line, newest first, each with its description and the line as it left it. `FILE:START-END` asks about several lines, at most 100. `-n` (`--limit`) shows more than 10 tasks. Older versions of the file that aren't stored locally are downloaded; see [history](history.md#why-a-line-is-the-way-it-is).

### oak hash

```text
oak hash
```

Print the full hash of the current commit, bare, for scripts. Repository, branch, parent and remote details are in `oak status --json`.

### oak revert

```text
oak revert COMMIT [--repo OWNER/NAME] [--json]
oak revert COMMIT --branch NAME [--json]
```

Undo a commit on the server: it writes a commit that reverses COMMIT and lands it on COMMIT's own branch, usually `main`. It refuses when files the commit touched have changed since. In a checkout, COMMIT can be a unique prefix, `HEAD` or `HEAD~N`; with `--repo`, pass the full hash. Run `oak pull` afterwards to bring it here. Landing on `main` takes the `merge` scope on a scoped key.

With `--branch`, nothing changes on the server. A new branch NAME off latest `main` takes COMMIT's changes out and keeps what later work did to the same files. Where the two can't be told apart it stops with conflicts (exit `5`), like a pull: resolve them and run `oak pull --continue`. Then test it, push and merge. The checkout must have no uncommitted changes.

### oak open

```text
oak open [--page NAME] [--print | --json]
```

Open the repo on oak.space, or just print its URL. `--page NAME` opens that [Oak Pages](pages.md) site (`https://NAME.oak.page/`) instead.

## Reviewing

### oak owners / oak access

```text
oak owners PATH [--json]
oak owners --branch [--json]
oak access list [--repo OWNER/NAME] [--json]
oak access add PATH --owner GROUP [--read WHO]... [--write WHO]... [--one-branch] [--json]
oak access set PATH [--owner GROUP] [--read WHO... | --read-default] [--write WHO... | --write-default] [--one-branch | --any-branches] [--history from-now|shown | --history-span SPAN...] [--json]
oak access rm PATH [--json]
```

`oak owners PATH` shows the [path rule](path-permissions.md) that covers a path: its owner group, readers and writers. `oak owners --branch` shows what the current branch touches. `oak access` lists the repo's path rules you can see.

`oak access add` puts a folder under a group. Readers default to everyone who can read the repo, and writers to everyone who can read the folder; `--read` and `--write` narrow them to people (`@user`) and groups (`@group/web`, `@public`), repeatable or comma-separated, and `--read ""` leaves only organization owners and admins. `set` changes a rule's owner, readers or writers; `--read-default` and `--write-default` go back to the defaults. `--one-branch` lets [one open branch at a time](path-permissions.md#one-branch-at-a-time) change the folder, and `--any-branches` ends that. `--history from-now`, given with a new `--read`, keeps every commit so far readable only by the old readers, so the new readers see what comes next and not the past; `--history-span "FROM..TO WHO"` (repeatable) sets those spans by hand, each end a commit on `main`, a date or an RFC 3339 time, and `--history shown` removes them. `rm` removes a rule, and its whole history becomes readable to the repository's readers, so widen a rule with `--history from-now` instead when the past should stay hidden. Changing a path rule takes an organization owner or admin, or a maintainer of the group that owns it; a change that opens a folder to people who aren't signed in takes an owner or admin.

### oak crypt

```text
oak crypt init [--json]
oak crypt add PATH --owner GROUP [--reader WHO]... [--recovery FINGERPRINT] [--json]
oak crypt grant PATH [@USER]... [--fingerprint FINGERPRINT]... [--yes] [--json]
oak crypt grant PATH --recipient RECIPIENT [--name NAME] [--json]
oak crypt grant PATH --recovery [--fingerprint FINGERPRINT] [--json]
oak crypt revoke PATH WHO... [--json]
oak crypt rotate PATH [--rewrite] [--json]
oak crypt status [--json]
oak crypt recovery show --org ORG [--json]
oak crypt recovery set FILE --org ORG [--json]
oak crypt recovery clear --org ORG [--json]
```

[Encrypted paths](encrypted-paths.md). `init` makes this machine's device key. `add` makes a folder or file encrypted, owned by a group. `grant` gives waiting readers the key; `--fingerprint` names the ones you checked, and `--yes` skips checking. `--recipient` grants an SSH, hardware or age key instead, and `--recovery` the organization's recovery key, which `recovery` shows and sets. `revoke` takes it from a reader (`@user`, or a fingerprint) and makes a new one. `rotate` makes a new one; `--rewrite` also commits every file again under it. `status` lists the encrypted paths here, whether they're unlocked, who holds each key and who is waiting.

### oak device

```text
oak device init [--name NAME] [--server URL] [--json]
oak device list [--server URL] [--json]
oak device remove DEVICE [--server URL] [--json]
oak device new --name NAME --out FILE [--json]
oak device use FILE [--json]
oak device forget FILE [--json]
```

This machine's [device key](encrypted-paths.md) and the ones on your account. `new` writes one to a file, for an agent or to keep offline. `use` opens keys with an SSH or hardware key too, and `forget` stops.

### oak retention

```text
oak retention list [--repo OWNER/NAME] [--server URL] [--json]
oak retention [--repo OWNER/NAME] [--json]
oak retention set DIR --keep N [--json]
oak retention remove DIR [--json]
oak retention run [--json]
```

Lists or changes the repo's [retention rules](retention.md): keep only the newest N versions of each file under a directory. `run` applies the rules now instead of on the server's next pass. Changing a rule needs an organization owner or admin.

### oak forget

```text
oak forget PATH [-y|--yes] [--repo OWNER/NAME] [--server URL] [--json]
```

[Erases a file's contents](retention.md#forgetting-a-file) from every commit on every branch, for good. Commits keep their hashes. The version on `main` now stays, so remove or replace the file there first. It shows what would go and asks for the path to be typed; `--yes` skips that. Needs an organization owner or admin.

### oak groups / oak group

```text
oak groups [--org ORG] [--json]
oak group list [--org ORG] [--json]
oak group show GROUP
oak group create GROUP [--parent GROUP] [--description TEXT]
oak group set GROUP [--parent GROUP] [--description TEXT]
oak group delete GROUP
oak group add GROUP USER [--maintainer]
oak group remove GROUP USER
oak group invite GROUP USER [--maintainer]
oak group grant GROUP REPO [--role read|write]
oak group revoke GROUP REPO
oak group agent list
oak group agent add GROUP AGENT
oak group agent remove GROUP AGENT
```

`oak groups` lists the groups you're in, across your organizations. `oak group` manages your organization's [groups](groups.md): sub-groups, members and maintainers. `invite` also adds the person to the organization when they aren't in it yet. `set` changes a group's description, or moves it under another group (`--parent ""` for the top level). `delete` removes a group; one that still owns a path rule can't be deleted. `grant` and `revoke` give a group access to a repo or take it away; `oak group grant public REPO` makes a repo public. `oak team` is the old name and still works.

`oak group agent` puts an organization's agents on groups. An agent reaches what its groups reach, never its creator's access. `list` (organization owners and admins) shows each agent and its groups; `add` takes a maintainer of the group or an owner or admin, and the built-in groups (`public`, `members`) don't take agents; `remove` takes an agent off a group. Every `oak group` subcommand takes `--org ORG` (default: this checkout's; `grant` and `revoke` take it from `ORG/REPO`), `--server URL` and `--json`. `oak group add members USER` adds someone to the organization itself, and `oak group remove members USER` removes them from it and every group.

### oak org

```text
oak org list [--json]
oak org show [--org ORG] [--json]
oak org create SLUG [--description TEXT] [--json]
oak org set --description TEXT [--org ORG] [--json]
oak org members [--org ORG] [--json]
oak org role USER owner|admin|member [--org ORG] [--json]
oak org audit [--action PREFIX] [-n N] [--before ID] [--org ORG] [--json]
oak org agent list [--org ORG] [--json]
oak org agent create NAME [--display-name TEXT] [--only-repo REPO] [--json]
oak org agent disable NAME
oak org agent enable NAME
oak org agent delete NAME [--yes]
oak org agent keys NAME
oak org agent key-create NAME KEY_NAME [--scopes read,write,release]
oak org agent key-rm NAME ID
```

The organization itself. `show` prints its description, your role and its storage. `members` lists everyone in it and their role; add and remove people with `oak group add members USER` and `oak group remove members USER`, and change a role with `role` (owners and admins). `audit` reads the audit log, newest first; when there are more, the output names the `--before` to pass for the next page.

`oak org agent` manages the organization's agents: non-human accounts that reach what the groups they're on reach (`oak group agent add GROUP AGENT`). `--only-repo` confines one to a single repository. `disable` stops its keys working without deleting it. `key-create` prints a new key once, alone on stdout; its `--scopes` are a subset of `read`, `write` and `release` (default `read,write`). Every `oak org` subcommand takes `--org ORG` (default: this checkout's), `--server URL` and `--json`.

### oak webhook

```text
oak webhook list [--repo OWNER/NAME] [--json]
oak webhook add URL [--event EVENT]... [--secret-file FILE] [--audience GROUP] [--json]
oak webhook set ID (--audience GROUP | --everyone) [--json]
oak webhook rm ID [--json]
```

A webhook POSTs a JSON event to URL when something happens in the repo: `branch.created`, `push`, `merge`, `branch.closed`, `branch.reopened`, `mark.moved` or `mark.checked`. Without `--event` it hears all of them. With a secret (read from a file, or `-` for stdin), each delivery carries an `X-Oak-Signature-256` HMAC header. `--audience` limits what it hears to what that group can read; without it, it hears what every reader of the repo can. Webhooks take write access to the repo, since their URLs often hold secrets.

### oak repo visibility

```text
oak repo visibility [public | private] [--up-to MARK | --all] [--repo OWNER/NAME] [--json] [--server URL]
```

With no argument, print whether the repository is public or private (this checkout's, unless `--repo`). With `public` or `private`, change it; only owners and admins of the repository's organization can. `oak group grant public REPO` and `oak group revoke public REPO` do the same through the group commands.

`public --up-to MARK` shows the public `main` only [as of a mark](marks.md#showing-the-public-main-up-to-a-mark), and `public --all` shows them all of it again.

### oak branch triage

```text
oak branch triage [--remote] [--only mergeable|closable|ambiguous] [--against BRANCH]
                  [--status open|closed|all] [--analysis-depth summary|manifest|full] [--limit N] [--json]
```

Score the open branches at once (mergeability, contribution, recommended action) without switching. Output is JSON. `--status closed` or `--status all` covers other branches.

### oak branch review

```text
oak branch review <NAME> [--merge-preview] [--changed-files-limit N] [--changed-files-offset N] [--json]
```

Evidence for one branch: what changed, and with `--merge-preview`, whether and how safely it would merge.

### oak branch wait

```text
oak branch wait [NAME] [--timeout SECONDS] [--on-main-move] [--json]
```

Wait on a pushed branch (default: the current one) until it is merged or closed, or until `main` moves and the branch no longer merges cleanly. Then it prints one result: `merged`, `closed`, `conflicts` (exit 5, with the conflicting files and the commands that fix it), or `unpublished` when the checkout has commits the server doesn't. A clean move of `main` needs nothing, so it keeps waiting; `--on-main-move` returns then too (`main_moved`), and `--timeout` gives up after a while (`timeout`). See [Keeping a branch mergeable](agents.md).

### oak branch diff

```text
oak branch diff <NAME> [PATHS...] [--against BRANCH]
                [--diff-mode tree|contribution|net-merge] [--json [--hunks]]
                [--line-numbers] [--max-bytes N] [-U N] [-a] [--changed-files-limit N] [--changed-files-offset N]
```

A branch's diff without checking it out. Default mode is `tree`. `--max-bytes` is a byte budget across all `--hunks` patches, `-U/--unified N` sets context lines and `-a/--text` treats oversized text files as text (all three need `--hunks`), and `--changed-files-limit` / `--changed-files-offset` page the changed-file summaries. `--line-numbers` works as in `oak diff`.

## Marks

### oak mark

```text
oak mark list [--changed] [--json]
oak mark show MARK [--json]
oak mark create NAME [--commit main|HASH] [--owner-group GROUP] [--follower AGENT] [--path PATH,...] [--description TEXT] [--json]
oak mark paths MARK PATH... | --clear [--json]
oak mark set MARK [--description TEXT] [--owner-group GROUP | --writers] [--follower AGENT... | --no-followers] [--json]
oak mark move MARK COMMIT [--note TEXT] [--json]
oak mark rollback MARK COMMIT [--note TEXT] [--json]
oak mark pause MARK [--note TEXT] [--json]
oak mark resume MARK [--json]
oak mark log MARK [COMMIT] [-n N] [--json]
oak mark log MARK [COMMIT] (--body TEXT | --body-file FILE) [--url URL] [--move-id ID] [--json]
oak mark note MARK TEXT [--commit COMMIT] [--url URL] [--json]
oak mark watch MARK [--log] [--timeout SECONDS] [--json]
oak mark delete MARK --yes [--json]
oak mark follow MARK [--check SCRIPT] [--run SCRIPT] [--dir DIR] [--state-file FILE] [--once] [--no-checkout] [--json] [-- ARGS...]
oak mark follow --match PATTERN [--check SCRIPT] [--run SCRIPT] [--jobs N] [--dir DIR] [--state-file FILE] [--once] [--no-checkout] [--json] [-- ARGS...]
```

Named pointers to commits on `main`, one per thing you deploy or release. A mark names the folders it is about (`--path`, or `oak mark paths` later). `follow --check` runs the check whenever `main` changes those folders and moves the mark when it passes; `follow --run` deploys each move. `set` changes its description, who moves it (`--owner-group`, or `--writers` for everyone who can write the repo) and its followers. `pause` stops change events and `resume` starts them again; `list --changed` shows the marks whose folders hold something new at `main`'s head. `watch` follows the mark's check or deploy as it runs, a line per step (`--log` adds the script's output), and exits 0 when it passes or goes live and 1 when it fails or `--timeout` passes; under `--json` each event is a JSON line on stderr and stdout gets one document at the end. `show` includes the run in progress. `log` lists everything that happened to the mark, newest first (moves, checks, deploys, pauses, notes), or shows what was written at one commit in full; with `--body` a script records how a deploy went. `note` adds a note; see [A mark's log](marks.md#a-marks-log). Every subcommand takes `--repo OWNER/NAME` and `--server URL`. See [Marks](marks.md) for the rules (forward only, rollbacks) and the variables `follow` gives its scripts.

## Reading a remote repository

### oak ls / cat

```text
oak ls --remote [PATH] [--rev BRANCH_OR_HASH] [--max-entries N] [--json]
oak cat --remote PATH [--rev BRANCH_OR_HASH] [--max-bytes N] [--json]
```

List a directory or print a file on the server without cloning or changing your checkout. `--remote` is required. Results are limited to what you can read. `cat` is hash-verified; `ls` is not. See [Reading a repository without a clone](remote-inspection.md).

## Pages

### oak page

```text
oak page list [--org ORG]
oak page create NAME [--dir PATH] [--spa]
oak page show NAME
oak page rename NAME NEW
oak page set NAME [--dir PATH] [--spa|--no-spa] [--password-user USER --password-file FILE | --no-password]
oak page rm NAME [--yes]
oak page deploys NAME
oak page redeploy NAME
oak page rollback NAME [--to ID]
oak page check NAME
oak page domain list SITE
oak page domain add SITE DOMAIN
oak page domain verify SITE DOMAIN
oak page domain primary SITE DOMAIN [--off]
oak page domain rm SITE DOMAIN [--yes]
oak open --page NAME
```

Publish folders of the current repo as static websites at `https://NAME.oak.page/`. `oak page domain` serves a site on your own domain: `add` prints the DNS records to create, `verify` checks the TXT record and starts serving there (exit 1 if the record isn't found yet), `primary` makes a verified domain the main address so the others redirect to it (`--off` stops that), and `rm` removes it. See [Pages](pages.md). Every subcommand takes `--repo OWNER/NAME`, `--server URL` and `--json`.

## Tools

### oak export

```text
oak export <DEST> [-b BRANCH] [--git-branch NAME] [--decrypt PATH]... [-f]
```

Replay a branch's history into a new Git repo. [Encrypted paths](encrypted-paths.md) are left out; `--decrypt PATH` writes one decrypted. See [Export back to Git](git.md).

### oak import

```text
oak import <PATH> --repo ORG/REPO [--server URL] [--scratch DIR] [--window-commits N] [--window-mb N] [--dry-run] [--json]
```

Publish a Git repository's history to a new repository on the server, one window at a time, with no local Oak copy. Run it again to resume. `--dry-run` converts everything and reports what would be sent, and how long each phase took, without contacting the server. See [Import a large repository](git.md).

### oak feedback

```text
oak feedback [-m TEXT | --file FILE] [--title TITLE] [--name NAME] [--email EMAIL] [--json]
```

Send a bug report or feature request. Opens your editor on a terminal when no text is given. Alias: `oak feature-request`.

### oak docs

```text
oak docs [PAGE] [-s WORDS] [--repo OWNER/NAME] [--server URL] [--json]
```

Read a repository's docs: the Markdown and text files in the folder its settings name as its docs folder. With no `PAGE`, list the pages, each with its first sentence; `PAGE` prints one as it is, by its path in the folder without the extension (`oak docs merging`). `-s, --search WORDS` lists the pages containing every word, best first, with the line that matched. Without `--repo` it reads Oak's own docs (`oak/oak`).

| Flag | Effect |
|---|---|
| `-s, --search <WORDS>` | List the pages that contain every one of these words. |
| `--repo <OWNER/NAME>` | Whose docs (default `oak/oak`). |
| `--server <URL>` | Server URL. |
| `--json` | The pages (`name`, `title`, `description`, `url`, `raw_url`, and `line` when searching), or the page's `text`. |

### oak environment

```text
oak environment [--json]
```

List every environment variable Oak reads and its effective value (secrets shown as set/unset only). Alias: `oak env`.

### oak doctor

```text
oak doctor --repo ORG/REPO [--verify metadata|existence|bytes] [--depth N] [--max-chunks N] [--max-bytes N] [--json]
oak doctor file <PATH> --at <HEAD|HASH> [--remote | --output FILE] [--max-bytes N] [--json]
oak doctor compact
```

With `--repo`, check a repository on the server. `--verify` picks how far to go:

- `metadata` (the default) checks the history and the folders. It doesn't look for the files.
- `existence` also checks that every file is in storage. It needs you to be signed in.
- `bytes` also reads the files and checks them against their hashes. It needs you to be signed in, `--depth`, and `--max-chunks` or `--max-bytes`.

`--max-chunks` and `--max-bytes` are how many stored objects and bytes one request checks before it stops, 10,000 objects and 64 MiB unless you say otherwise. A check that stopped early is inconclusive. Exit `0` verified, `6` a problem was found, `8` inconclusive.

The subcommands check one thing each, without changing anything except `compact`:

- `oak doctor file` verifies one file's bytes at a commit. `--remote` reads it from the server, and `--at` can then be a branch; without it, `--output` also writes the verified bytes to a new file. Exits 1 if the file fails the check.
- `oak doctor compact` rewrites a local database made by an older CLI in the current storage format and reclaims disk space.

See [History and inspection](history.md). `oak doctor blob` is under Staff and recovery commands.

## Staff and recovery commands

These are listed so that the reference is complete; most people never need them.

### oak doctor blob

```text
oak doctor blob HASH --repo ORG/REPO [--depth N [--branch NAME]] [--json]
```

Privileged: prove one blob's metadata, chunk mapping, stored objects and affected paths. It needs administrator access to the server; `--depth` bounds how many of a branch's newest commits it inspects.
