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

### Read a remote branch's history without fetching it

```bash
oak log --remote --json --branch fix-auth--a1b2c3d4 -n 50
```

A bounded walk of the branch's history on the server, `main` by default. Each row is checked against its hash; when the list stops early, the output says so and gives a `--from <hash>` to continue from.

## Where am I?

```bash
oak hash                       # current HEAD commit
oak branch --show-current      # current branch name
oak status --json              # repo, branch, parent, remote, and linked-repo details
oak open                       # open this repo on oak.space (--print to just print the URL)
```

## Inspect files and trees at a commit

These read committed content without changing your working tree.

```bash
oak doctor file src/main.rs --at <full-hash>           # one file at a commit
oak doctor file src/main.rs --at HEAD --output /tmp/main.rs
oak doctor file src/main.rs --at <full-hash> --remote  # from the server, no clone needed

oak doctor tree --at HEAD --max-files 500 --json       # a commit's whole tree, bounded
oak doctor refs --json                                 # every local branch and its head
```

`oak doctor file` caps output at 16 MiB by default (`--max-bytes` to change it). All three take `--json`.

## Browse files at any commit

`oak switch -d <hash>` puts your working tree at an old commit. On oak.space, a commit's page has **Browse files at this commit**, and the API serves trees and files by commit (`GET /api/{owner}/{name}/tree/{commit}` and `/raw/{commit}/{path}`; see [api](api.md)).

## Save uncommitted work without committing

```bash
oak change capture --json                    # snapshot uncommitted changes as immutable objects
oak change capture src/ --json               # …or only part of them
oak change export <capture-id> --output work.zip
```

`oak change capture` stores your uncommitted changes without touching the working tree or any branch, and prints a capture id. `oak change export` writes a capture out as a zip of a manifest and the changed files.
