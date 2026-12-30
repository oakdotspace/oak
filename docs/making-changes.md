# Making changes

See what changed, checkpoint it, publish it, and keep up with `main`.

## See what changed

```bash
oak status                 # modified, added, deleted files
oak status --short         # one line per path (same as --porcelain)
oak status --json --compact  # bounded JSON, for agents
```

```bash
oak diff                   # working tree vs. your last checkpoint
oak diff src/ README.md    # only these paths
oak diff --branch          # everything on this branch (commits + uncommitted) vs. where it forked from main
oak diff --stat            # per-file +/- counts
oak diff --name-only       # only the paths
oak diff --print           # plain unified diff to stdout instead of the viewer
oak diff --check           # whitespace errors and leftover conflict markers; exits 1 if any
```

On a terminal, `oak diff` opens a full-screen viewer, a file tree beside the diff, that takes arrow, vi and emacs keys; `?` lists them. `--print` prints a unified diff instead, and piped without it you get a summary of each file. `OAK_DIFF_TOOL` names an external diff tool to use instead.

`oak diff` also compares branches and commits without checking anything out; see [reviewing](reviewing.md).

## Checkpoint with oak commit

```bash
oak commit                 # snapshot every change in the working tree
oak commit src/parser/     # only changes under these paths
oak commit --push          # checkpoint, then publish the branch
```

There's no staging area and no commit message; `-m` is refused and points at `oak desc`. Commits are checkpoints you can return to, and what the branch does is written once, as its [description](branches.md). They're squashed into one commit on `main` when the branch merges.

Nothing leaves your machine until you push.

## Publish with oak push

```bash
oak push
```

Sends the branch's new commits and its description to the server. Only chunks the server doesn't have are uploaded, so a small change to a large file sends only the changed chunks.

| Situation | What to do |
|---|---|
| First push of a repository made with `oak init` | `oak push --repo <org>/<name>`, or answer the prompt on a terminal. |
| Refused because the branch moved on the server | `oak pull`, then push again. |
| Overwrite the branch on the server | `oak push --force` |
| See what would be sent | `oak push --plan --json` |

Pushing to `main` is refused; `main` changes only by [merging](merging.md).

## Stay in sync with oak pull

```bash
oak pull
```

`oak pull` brings in new commits on your branch from the server (pushed from another machine, or by an agent), then merges the latest `main` into your branch. Conflicts come up here, on your branch; see [merging](merging.md).

| Command | What it does |
|---|---|
| `oak pull` | Fetch your branch, then merge `main` into it. |
| `oak pull --branch-only` | Fetch your branch only; skip merging `main`. |
| `oak fetch` | Refresh your local copy of `main` without touching your branch or working tree. |
| `oak pull --force` | Match the remote branch. Local commits the server doesn't have move to a `<branch>.orphaned-…` branch; uncommitted changes make it refuse. |

## Undo things

```bash
oak restore path/to/file      # put a file back to your last checkpoint (asks first; -f to skip)
oak restore -s 3f9fab02 file  # …or to how it was at another commit
oak reset                     # discard every uncommitted change (asks first; -f to skip)
oak reset src/                # …or only under a path
oak undo                      # bring back what one of these threw away
```

### Get lost work back

Oak saves your uncommitted changes, files never committed included, right before a command throws them away: `oak reset`, `oak restore`, `oak switch --clean`, `oak pull --abort` and `oak conflict take`.

```bash
oak undo                      # put the files back; run it again to go further back
oak undo src/                 # …only under a path
oak undo --list               # what is saved
oak undo --to 12              # go to one save
oak undo --clear              # delete every save
```

What an undo replaces is saved first, so it can be undone with the `oak undo --to` line it prints. Commits stay: going back past one brings the older files back as uncommitted changes.

- Saves stay on this machine, in `.oak/undo`, readable only by you. They are never pushed.
- Ignored files are not saved. A secret in a file Oak doesn't ignore is, until the save is deleted. So is a file under an [encrypted path](encrypted-paths.md), readable as it is in your checkout.
- Oak deletes saves after 14 days, and the oldest ones past 200 saves or 5 GB. The newest is kept.
- On APFS, Btrfs and XFS a save takes almost no space. On file systems that can't clone files it is a copy, and a file over 100 MB is left out; Oak says so.
- Oak doesn't see what other programs do. To save before each step of an agent, [call `oak undo --save` from its hooks](agents.md#save-before-each-step).
- `oak worktree remove --force` deletes the folder and its saves.

A file you save while `oak reset`, `oak restore`, `oak switch` or `oak pull` is running is kept: the command names it and says what to do next.

`oak switch -d <hash>` puts the working tree at an earlier commit to look around or build it. A new branch starts from the latest `main`, so to work from the old files, create one and bring them back:

```bash
oak switch -c try-the-old-parser
oak restore -s 3f9fab02 . -f
```

## Ignore files

Put gitignore patterns in `.oakignore` at the repository root. Without one, Oak reads `.gitignore`, so an imported git repository keeps working. When both exist, only `.oakignore` counts.

Always ignored: `.oak/` (except [`.oak/attributes`](merging.md#files-that-keep-both-sides)), `.git` (a directory, or the file a git worktree or submodule has), and OS files such as `.DS_Store`, `._*`, `Thumbs.db` and `desktop.ini`.

## Scripts and symlinks on Windows

Windows has no executable bit, and Oak checks a symlink out there as a file holding its target. Both keep their mode in the repository when you edit and commit them. A file you add or rename on Windows is recorded as a plain file.

A tree with a name Windows can't hold, such as `aux.c` or `what?.txt`, isn't checked out there.

macOS and Windows usually can't hold two names that differ only by case, such as `README` and `readme`, in one folder. There, a checkout has one of the two, and `oak clone` lists such names. The checkout still counts as clean, and other files commit as usual. If you edit the file the two names share, `oak commit` refuses rather than record the other as deleted. Commit other work by naming its files: `oak commit PATHS`.

Oak finds changed files by their size and modified time. On Windows it misses an edit that keeps both, such as one made by a tool that puts the old time back.

## Hooks

Executable files at `.oak/hooks/<event>` run at fixed points, like Git hooks:

| Hook | When | On failure |
|---|---|---|
| `pre-commit` | Before `oak commit` writes anything | Aborts the commit |
| `post-commit` | After a successful commit | Prints a warning |

Hooks run from the repository root with `OAK_HOOK` set to the event name. They're local and never pushed; files ending in `.sample` are ignored. `oak commit --no-verify` skips them once.

On Windows a hook can also be `<event>.exe`, `.cmd`, `.bat` or `.ps1`. One without an extension is run as a shell script by the `sh` that comes with [Git for Windows](https://git-scm.com).

A typical Rust `pre-commit`:

```bash
#!/bin/sh
set -e
cargo fmt --all
cargo clippy --workspace -- -D warnings
```

## Large files

There's nothing to set up. Files are split into chunks and stored once, so pushes and pulls move only the chunks that changed. Files can be any size, and so can a push, up to your organization's [storage](limits.md). Two changes to the same text file merge line by line up to 64 MiB; past that, as with a binary file, you pick a side. To keep a file from everyone without its key, the server included, put it in an [encrypted path](encrypted-paths.md).

## Exit codes

Every command uses the same exit codes: `5` means conflicts, `3` means the repository is locked and you can retry. The table is in [cli](cli.md).
