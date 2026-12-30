# History and inspection

Reading the log, searching it, and reading files at any commit.

## The log

```bash
oak log                        # full-screen viewer on a terminal: commit list + detail pane
oak log -n 20 --oneline        # the last 20, one per line
oak log --verbose              # include each commit's changed files
oak log src/parser/            # only commits touching these paths
oak log --json                 # machine-readable
```

On your branch, the log shows your checkpoints. `main`'s history (the History tab on oak.space, or `oak log --remote`) is one squash commit per merged branch, with that branch's description as its message.

A commit is by the account that pushed it, which the server records; a commit can't say who it's by. On `main` that is the account that pushed the merged branch, and whoever merged it when that's someone else. Imported Git history keeps its Git authors beside who imported it. `oak log --remote` and oak.space show this. Commits on your own branch name nobody until they're pushed, and commits from before the server recorded accounts show the name they were made with.

The viewer takes arrow, vi and emacs keys; `?` lists them. See [reviewing](reviewing.md).

### One commit

```bash
oak show                       # the current commit: its description and changes
oak show 1a2b3c4d              # another one
oak show main~2 src/           # two before main's newest, only under src/
oak show 1a2b3c4d:src/lib.rs   # a file as that commit has it
```

Older commits often come without their files, and `oak show` downloads what it needs.

### Search history

```bash
oak log -S parse_header        # commits that add or remove the literal string (like git log -S)
oak log -G 'fn parse_\w+'      # commits with an added/removed line matching a regex (like git log -G)
```

### Who wrote a line

```bash
oak blame src/parser/mod.rs            # commit, author and date of every line
oak blame src/parser/mod.rs -L 40,60   # only lines 40 to 60
oak blame src/parser/mod.rs --rev 1a2b3c4d
oak blame src/parser/mod.rs --json     # machine-readable
```

Lines you haven't committed are marked `Not committed`. A line that reached `main` through a merge belongs to that squash commit; a line of your own branch belongs to your checkpoint, which names nobody. Renamed files are followed back through their old names.

Blame uses the history you have. In a shallow clone, lines from before its oldest commit are marked `^` and carry that commit; a clone without `--shallow` has the rest.

### Why a line is the way it is

```bash
oak why src/auth.rs:40          # every task that changed line 40, and its description
oak why src/auth.rs:40-45       # several lines, at most 100
oak why src/auth.rs:40 --json   # machine-readable
```

`oak blame` names the last commit to touch a line. `oak why` goes on from there: it finds the line that one replaced, then what changed that, back to where the line began. Each task is shown with its description and the line as that task left it, newest first, ten at a time (`-n` for more). A commit on `main` is one task; so is your own unmerged branch, with its description and any uncommitted edits.

It follows a line through edits, renames of the file, and moves within the file or from another file of the same type. A line that was rewritten beyond recognition, or copied from code that stayed where it was, is where the trail ends.

`oak pull` keeps `main`'s history but not every old version of every file, so `oak why` downloads the versions it needs, and keeps them. Offline, it shows what it can and says older changes are missing.

### Read a remote branch's history without fetching it

```bash
oak log --remote --oneline             # main
oak log --remote --json --branch fix-auth -n 50
```

A bounded walk of the branch's history on the server, `main` by default. Each row is checked against its hash; when the list stops early, the output says so and gives a `--from <hash>` to continue from.

## Where am I?

```bash
oak hash                       # current HEAD commit
oak branch --show-current      # current branch name
oak status --json              # repo, branch, parent, remote, and linked-repo details
oak open                       # open this repo on oak.space (--print prints the URL instead)
```

## Inspect a file at a commit

This reads committed content without changing your working tree.

```bash
oak doctor file src/main.rs --at <full-hash>           # check one file at a commit
oak doctor file src/main.rs --at HEAD --output /tmp/main.rs   # and write it out
oak doctor file src/main.rs --at <full-hash> --remote  # from the server, run in any checkout of the repository
```

`oak doctor file` caps output at 16 MiB by default (`--max-bytes` to change it). It takes `--json`.

## Browse files at any commit

`oak switch -d <hash>` puts your working tree at an old commit. On oak.space, a commit's page has **Browse files at this commit**, and the API serves trees and files by commit (`GET /api/{owner}/{name}/tree/{commit}` and `/raw/{commit}/{path}`; see [api](api.md)).
