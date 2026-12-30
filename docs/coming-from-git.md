# Coming from Git

Oak has repositories, branches, push, pull and diff, but some of git's defaults are turned around.

## What's different

- **No staging area.** `oak commit` takes the whole working tree, or the paths you name. There's no `add`.
- **No commit messages.** Commits are checkpoints. The branch carries the message, set with `oak desc`, and it becomes the message of the squash commit on `main`.
- **No local `main`.** `main` lives on the server, and you always work on a branch of your own. `oak switch main` is an error.
- **One kind of merge.** Merging onto `main` always squashes the branch into one commit. There's no pull-request object; the branch is what gets reviewed.
- **Pull merges.** `oak pull` merges the latest `main` into your branch and never rewrites your branch's history.
- **Large files are ordinary files.** Content is split into chunks and stored once, so there's no LFS to set up.

## Command mapping

Type a git command Oak doesn't have, such as `add` or `push origin main`, after `oak`, and it answers with the one to use.

| Git | Oak | Notes |
|---|---|---|
| `git init` | `oak init` | `--import-git` brings over an existing `.git` history. |
| `git clone <url>` | `oak clone <org>/<repo>` | The repository's URL works too, with or without `.git`. Another host's git URL works too: see [git](git.md#work-on-a-github-repository). |
| `git clone --depth 1` | `oak clone --shallow` | |
| `git sparse-checkout` | `oak clone --path <dir>`, `oak sparse` | See [sparse-clones](sparse-clones.md). |
| `git worktree add` | `oak worktree add <dir>` | A second checkout on a new branch off `main`. `oak start "…"` starts a task in one. |
| `git status` | `oak status` | `--short` and `--porcelain` print one line per path. |
| `git diff` | `oak diff` | A full-screen viewer on a terminal; `--print` for plain output. |
| `git diff --staged` | none | There is no staging area; `oak diff` shows every uncommitted change. |
| `git diff main...feature` | `oak diff feature` | What the branch changed. `oak diff --branch` for the current branch. Git's `A..B` and `A...B` work too. |
| `git add -A && git commit -m …` | `oak commit` | `-m` is refused. Describe the branch with `oak desc`. |
| `git commit --amend -m …` | `oak desc "…"` | Change what the branch says it does. |
| `git push` | `oak push` | Publishes the current branch. Pushes to `main` are refused. |
| `git pull` / `git pull --rebase` | `oak pull` | Always merges `main` into your branch. |
| `git fetch` | `oak fetch` | Refreshes your copy of `main`. |
| `git switch <b>` / `git checkout <b>` | `oak switch <b>` | Fetches the branch if you don't have it. |
| `git switch -c <b>` | `oak switch -c [<b>]` | The name is optional. To start a task, `oak start "<summary>"` makes a worktree and a described, pushed branch. |
| `git checkout <sha>` | `oak switch -d <sha>` | Detached HEAD. A unique prefix of 4+ characters works. |
| `git branch` | `oak branch` / `oak branch list` | `--remote` reads the server. |
| `git branch --show-current` | `oak branch --show-current` | |
| `git branch -d <b>` | `oak close <b>` | `oak branch reopen <b>` opens it again. |
| `git merge` / "Squash and merge" | `oak merge` | Server-side squash onto `main`. |
| `git rebase -i` | none | Branch commits aren't rewritten; they're squashed on merge. To keep pieces of work apart, do each in its own worktree. To split a branch afterwards, see [Branches](branches.md). |
| `git restore <path>` / `git checkout -- <path>` | `oak restore <path>` | `-s <commit>` to restore from elsewhere. `HEAD` and `HEAD~2` work where a commit does. |
| `git reset --hard` / `git clean -fd` | `oak reset` | Discards uncommitted changes, new files included. `oak undo` brings them back. |
| `git stash` | `oak commit` | Or `oak switch -c`, which carries uncommitted changes to a new branch. |
| `git revert <sha>` | `oak revert <sha>` | Lands on the server, usually on `main`; `oak pull` brings it here. |
| `git cherry-pick <sha>` | none | `oak restore -s <commit> <path>` takes files from another commit. |
| `git rm`, `git mv` | your shell's `rm`, `mv` | `oak commit` records it. |
| `git branch -m <old> <new>` | `oak branch rename <old> <new>` | |
| `git log` | `oak log` | `-S` / `-G` pickaxe search work as in Git. |
| `git show <commit>` | `oak show <commit>` | The description and the changes. `oak show <commit>:<path>` prints a file. |
| `git blame` | `oak blame` | `-L` works as in Git, for line numbers. |
| `git rev-parse HEAD` | `oak hash` | |
| `.gitignore` | `.oakignore` | Same syntax. Oak reads `.gitignore` when there's no `.oakignore`. |
| `merge=union` in `.gitattributes` | `merge=union` in `.oak/attributes` | The server follows it too. See [merging](merging.md#files-that-keep-both-sides). |
| `.git/hooks/pre-commit` | `.oak/hooks/pre-commit` | Local only, like Git. |
| GitHub Actions | Your own CI, plus [marks](marks.md) | Oak runs no checks. Your tests record what passed by moving a mark, and deploy machines follow one. |
| `CODEOWNERS` | Path rules | Set per folder in the repository's Settings → Access: who owns, reads and writes it. See [path-permissions](path-permissions.md). |

## What git has that Oak doesn't

- **Tags.** Refer to commits by hash, or move a [mark](marks.md).
- **Issues and review threads.** Review happens on the branch's page and with `oak branch review`.
- **Submodules.** Imports leave them out.
- **Other remotes.** A repository has one place it pushes to: an Oak server, or the git remote it was [cloned from](git.md#work-on-a-github-repository). `oak export` writes a git repository you can push anywhere, and a repository on GitHub can be [kept in step](git.md).

## Git tools and an Oak repository

Oak doesn't serve repositories to git. When a tool needs git, `oak export` writes the history into a separate directory, and a repository on GitHub can be kept in step. See [git](git.md).

Inside an Oak checkout, don't run `git`. An Oak repository has a `.oak/` directory and no `.git`.
