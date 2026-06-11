# Oak command reference

Authoritative source is always `oak <command> --help`. This is a working
summary for agents. Oak is **not** Git — none of these take a `-m` message.

## Inspecting & committing

| Command | What it does |
| --- | --- |
| `oak status` | Show working-tree changes. Long branch descriptions show their first line only. |
| `oak diff [PATHS] [--print] [--stat]` | Browse changes in a TUI, `--print` to dump to stdout, `--stat` for per-file `+added -removed` counts. PATHS (files or directories) scope the diff — prefer scoping over full-repo dumps. |
| `oak commit [--no-verify]` | Snapshot the working tree. **No message** — descriptions carry intent. `--no-verify` skips hooks. |
| `oak log [-n N] [-v]` | Commit history. Piped output is one line per commit and defaults to the latest 20, ending with a `... more commits` hint; `-n` widens the window, `-v` is verbose. |
| `oak hash` | Print the current HEAD commit hash (bare, for scripting). |
| `oak restore [PATHS] [-s HASH] [-f]` | Restore files from HEAD (or `-s <commit>`). |
| `oak reset [PATH] [-f]` | Discard uncommitted changes in the working tree. |
| `oak checkout <HASH>` | Detach HEAD at a commit (full hash or ≥4-char prefix). |

## Branching (flat model — everything parents onto `main`)

| Command | What it does |
| --- | --- |
| `oak switch [NAME] [-c] [--discard] [-d]` | Switch branches. No name picks interactively; `-c` creates a generated branch from latest available `main`; `-c NAME` creates a named branch from latest available `main`; both keep dirty files unless `--discard` is passed; `-d` detaches. |
| `oak desc "<text>"` | Set the **current branch's description** — the squash-merge message it lands with on `main`. |
| `oak merge [--continue\|--abort]` | Merge the current branch into `main`. Resume/abort a conflicted merge with the flags. |
| `oak close [NAME]` | Close a branch (defaults to current). |

Branches can only be parented onto `main`. Attempting to parent onto another
branch is rejected — Oak is deliberately flat (branch-per-task, each merges
back into `main`).

## Syncing with a server

| Command | What it does |
| --- | --- |
| `oak push [-f] [--repo OWNER/NAME] [-r URL]` | Push the current branch. `-f` overwrites diverged remote history. `--repo` links a fresh repo without the interactive org picker (useful for agents/CI). |
| `oak pull [-f] [--continue\|--abort] [-r URL]` | Fetch the current branch and bring it up to date (merges parent changes). `-f` discards local commits not on the remote. |
| `oak fetch [-r URL]` | Refresh the local copy of `main` without merging or touching the working tree. |
| `oak login [-r URL]` | Log in to an Oak server (default `https://oakvcs.com`). |

`OWNER` is an **organization** (your personal account or a shared org) — the
left side of `owner/repo`, e.g. `oak/oak`.

## Creating & moving repos

| Command | What it does |
| --- | --- |
| `oak init [PATH]` | Initialize a repo in the current/given dir. Offers to import existing git history and to write an `AGENTS.md` so agents know it's an Oak repo. |
| `oak clone [OWNER/NAME] [DEST] [--shallow]` | Clone from the server (interactive picker if no spec). `--shallow` skips full history. |
| `oak export DEST [-b BRANCH] [--git-branch NAME] [-f]` | Replay history into a fresh **git** repo (escape hatch off Oak), preserving author + timestamp. |
| `oak archive [-o PATH]` | Zip up the current directory. |

## Mounts & spaces (agent / large-repo workflows)

See [spaces.md](spaces.md) for the full workflow. Quick surface:

| Command | What it does |
| --- | --- |
| `oak mount <owner>/<repo> [dest]` | Mount a repo as a lazy virtual filesystem at `dest` (default `./<repo>`) on a new virtual branch. Runs detached — returns once live. |
| `oak mount` / `oak mount <owner>` | Mount everything you can see / a whole org under `~/oaktree`. |
| `oak mount list` | List active mounts and their virtual branches. |
| `oak mount end [dest] [-f]` | Unmount, drop local state, remove the dir. `-f` discards uncommitted overlay. No `dest` = end all under `~/oaktree`. |
| `oak space new <org> [dir]` | Scaffold an Oak space spanning an org's repos. Writes `AGENTS.md`, `CLAUDE.md`, `.claude/settings.json`, and `.oak-space`. A legacy `org/repo` spec is accepted but only the org segment is used. |
| `oak space repos [org]` | List the repos in a space's org. With no org, reads `.oak-space` from the current directory or an ancestor. |
| `oak space clean [dir] [-f]` | Tear down finished (clean) mounts in a space. `-f` also discards dirty ones. |

> Note: older docs may mention `oak mount start` or `oak mount status`. Those
> were removed — use `oak mount <spec> <dest>` and `oak mount list`.

## Less common

| Command | What it does |
| --- | --- |
| `oak histedit [--from BRANCH] [--plan FILE\|-] [--dry-run]` | Reorder commits and split into independent branches (like `git rebase -i` + split). `--plan` for headless use. |
| `oak open` | Open the project on oakvcs.com in a browser. |
| `oak upgrade [-f] [--canary]` | Upgrade the CLI. `--canary` tracks pre-release. |
| `oak maintenance compact` | Compact the local database (VACUUM + compact format). |
| `oak serve [-d DIR] [-p PORT] [--token T]` | Run a minimal self-hosted Oak server (SQLite, optional bearer token). |
| `oak site <enable\|disable\|show\|list>` | Pages-style static hosting for an org. |
| `oak release <new\|list\|show\|edit\|publish\|upload\|delete>` | GitHub-style releases (where enabled). |
