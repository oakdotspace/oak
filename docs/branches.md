# Branches and descriptions

In Oak the branch is the unit of work, not the commit. A branch is one task, often one agent session, and it ends by being squash-merged onto `main` or closed.

## How branches work

- **`main` exists only on the server.** There's no local `main`, and the server refuses pushes to it. It changes only when a branch is [merged](merging.md).
- **Every other branch starts from `main`.** No branch is built on another open branch. `oak pull` keeps a branch current by merging `main` in. For pieces of work that should land separately, use one branch each, in its own worktree (`oak start` or [`oak worktree add`](cli.md)).
- **You always have a branch.** `oak init` and `oak clone` make one named `<you>-<6 hex characters>`, such as `zdgeier-3f2a8b`, so two clones never collide on push. The name comes from your login, or `USER` or `USERNAME`.
- **Branches are cheap.** Make one per task with `oak start`.

## Start a task

```bash
oak start "Fix the login redirect"                     # branch named fix-the-login-redirect
oak start "Fix the login redirect" --name login-fix    # choose the name
```

`oak start` makes a worktree beside the current checkout, creates a branch there from the latest `main` named after the summary (with `-2`, `-3` if that's taken), sets the summary as its description, and pushes it. The current checkout is left as it is. `--dir` chooses where the worktree goes, and `--no-push` skips the push. Build caches (`target/`, `node_modules/`) are copied into the worktree where the file system can do it without using more space; `--no-build-cache` skips that. `oak finish` in the worktree publishes the branch and removes the worktree. See [agents](agents.md) for working on several tasks at once.

## Create and switch

```bash
oak switch -c                       # new branch off the latest main, generated name
oak switch -c fix-login-redirect    # …with a name
oak switch -c --clean               # …and drop uncommitted changes instead of carrying them over
oak switch fix-login-redirect       # switch to an existing branch (fetched from the server if needed)
oak switch                          # pick from a list
oak switch -d 3f9fab02              # detach HEAD at a commit (full hash or unique prefix)
```

Uncommitted edits come with you when you create a branch, as with `git checkout -b`; `--clean` starts fresh instead. From a detached HEAD, if `main` has other changes to files you edited, the branch starts at the detached commit; commit, then `oak pull` merges `main`. `oak switch main` is an error.

## Descriptions

Commits carry no message. The branch description says what the branch does, and it becomes the message of the squash commit on `main`.

```bash
oak desc "Retry flaky uploads with jittered backoff"
oak desc --file description.md          # from a file
git log -1 --format=%B | oak desc --file -   # …or from stdin
oak desc --append "Also fixes #212."    # add a paragraph to the existing description
```

`oak desc` saves locally and, once the branch is pushed, updates the server too; otherwise the next `oak push` carries it. You can change it until the branch merges.

Write it for someone reading `main`'s history later: what changed and why. A first line that works as a title, then a blank line and detail. A branch merged without a description gets its name as the message.

`--append` refuses when your copy of the description is behind the server's, and says how to refresh, so several agents can add notes to one branch without losing each other's.

## List and inspect

```bash
oak branch                      # local branches
oak branch --show-current       # the current branch's name
oak branch list --remote        # open branches on the server, as JSON (1,000 at a time)
oak branch list --remote --all  # every open branch, however many pages
oak branch list --remote --status all
oak branch show fix-login-redirect --remote
oak status --json               # repo, branch, parent, remote, and linked-repo details
```

Each takes `--json`. To compare or review branches without switching to them, see [reviewing](reviewing.md).

## Who else is in a file

`oak status` says when another open branch changes the files you're changing:

```text
`fix-login` is also changing auth.rs
```

It compares against what other people have pushed, so work that is only on someone's machine doesn't show. It looks through the 1,000 most recently active open branches, and leaves out branches that change more than 4,096 files. A branch you aren't allowed to see is never named.

Status doesn't wait for the server. It shows the last answer, up to 15 minutes old, and asks again in the background at most once a minute, so the first status on a branch may say nothing yet. It works the same offline. `oak push` asks too, and shows the answer if it is back when the push is done.

What's sent is file names: the files your branch has committed changes to, and tracked files you've edited. New files you haven't committed and files in [encrypted paths](encrypted-paths.md) aren't sent, and neither is any content. `OAK_NO_OVERLAP_CHECK=1` turns it off.

For files that can't be merged, a folder can be limited to [one branch at a time](path-permissions.md#one-branch-at-a-time).

## Ready

A branch can be marked ready: its author says the work is done and it can be merged. `oak finish` marks it once everything is published.

```bash
oak ready                       # mark the current branch ready, at the head you pushed
oak ready --off                 # clear it
oak branch list --ready         # ready branches on the server, as JSON
```

Ready holds for the head it was set on. The next push clears it, and so do closing and merging. The Branches tab shows the word next to ready branches. Merging never asks for it.

## Close and reopen

```bash
oak close                                   # close the current branch
oak close old-experiment --remote --json    # close a pushed branch without switching to it
oak close old-experiment --remote --reason "superseded by fix-login-redirect"
```

To close several pushed branches only if they haven't moved since you looked, pin each to its head: `oak close --remote --json A@FULL_HEAD B@FULL_HEAD --reason superseded`. The pin is checked before the close, not by the server's close itself, so a push in between isn't prevented; the CLI checks again afterward and reports `closed_after_head_moved` if the head moved.

Merging closes a branch. Closing keeps everything, and a closed branch can be reopened with `oak branch reopen NAME` or from its page on oak.space.

## Split a branch by hand

Oak doesn't rewrite a branch's commits. When one branch did two unrelated things, move one of them to a new branch:

```bash
oak log --oneline                             # find the head commit of the big branch
oak switch -c docs-cleanup --clean            # new branch off latest main
oak restore -s <head> docs/ -f                # bring over the files that belong here
oak commit
```

Then remove those changes from the original branch (`oak restore -s <main> docs/ -f` there, using `main`'s head from `oak log --remote`) and commit. Next time, start each piece in its own worktree from the beginning.

## Branch names

Names can't contain whitespace, control characters, `/` or `\`, and `main` is reserved.

`oak branch rename OLD NEW` renames a branch, here and on the server. The branch has to be in this checkout; `oak switch OLD` fetches it. Other checkouts pick up the new name on their next `oak pull`.
