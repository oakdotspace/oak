# Quickstart

From nothing to a change merged on `main`. This assumes you've [installed the CLI and signed in](install.md).

## 1. Get a repository

A new one:

```bash
oak init my-app
cd my-app
```

One that's already on Oak:

```bash
oak clone acme/web      # or `oak clone` to pick from a list
cd web
```

A git repository, with its history:

```bash
oak clone https://github.com/acme/web.git
cd web
```

or `oak init --import-git` inside a git checkout. See [git](git.md). For a large repository on Oak, `--shallow` leaves out the history and `--path DIR` checks out only some folders ([sparse-clones](sparse-clones.md)).

You're now on a branch of your own, such as `zdgeier-3f2a8b`, that starts from `main`. You never work on `main` directly.

### Put a new repository on oak.space

A repository from `oak init` or from git is only on your machine until its first push, so push it before starting a task. If you cloned it from Oak, skip to step 2.

In a clone of a git repository, plain `oak push` goes to that git repository, as a [pull request](git.md#work-on-a-github-repository) on GitHub. To move the repository to Oak instead, name it on the first push: `oak push --repo acme/web`. To stay with GitHub, skip to step 2.

```bash
oak commit          # save the files that are there
oak push
```

An empty folder has nothing to commit: accept the `AGENTS.md` that `oak init` offers to write, or add a file of your own first.

On a terminal, the first `oak push` asks which organization should own the repository and what to call it, and creates it. Then it offers to land your commit on `main`. Say yes, and describe it in one line, which becomes the first line of `main`'s history.

In a script or an agent run nothing is asked, so name the repository, describe the branch and merge it yourself:

```bash
oak commit
oak desc "Start the project"
oak push --repo acme/my-app       # or OAK_REPO=acme/my-app
oak merge
```

`acme` must be an organization you belong to; every account has a personal one named after its username. After this, plain `oak push` works. Agents should ask rather than guess the organization.

## 2. Start a task

```bash
oak start "Add a dark-mode toggle to the settings page"
```

This makes a worktree beside your checkout, on a new branch from the latest `main` named after the summary, sets the summary as the branch's [description](branches.md), and pushes the branch. It prints the worktree's path; `cd` there and work in it.

## 3. Make a change and checkpoint it

```bash
oak status          # what changed
oak diff            # the changes (a full-screen viewer on a terminal; --print for plain text)
oak commit          # save a checkpoint
```

`oak commit` takes no message. Commit as often as you like; the checkpoints become one commit when the branch merges.

## 4. Describe the change

```bash
oak desc "Add a dark-mode toggle to the settings page, stored per account"
```

The description becomes the message of the one commit that lands on `main`, so write it for someone reading `main`'s history later.

## 5. Publish the branch

```bash
oak push
```

The branch is now on the repository's Branches page. `oak open` opens it in a browser.

## 6. Merge it

```bash
oak merge
```

If `main` has moved since you started, `oak pull` first. You can also press Merge on the branch's page. Either way, `main` gets one commit whose message is your description, and the branch is closed. If merging `main` in hits a conflict, see [merging](merging.md).

The worktree has done its job. `oak merge` prints the command that takes you back to your first checkout and removes it. Run `oak pull` there to get the change.

## Or finish in one step

Instead of steps 4 to 6, run this in the worktree:

```bash
oak finish --desc "Add a dark-mode toggle to the settings page, stored per account"
```

It commits what's left, sets the description, pushes the branch, and removes the worktree. Without `--desc` the branch keeps the description it has. The branch still has to be merged: `oak finish` ends by printing the `oak merge` command to run from your first checkout.

## Next

- [coming-from-git](coming-from-git.md): git commands and their Oak equivalents.
- [making-changes](making-changes.md): ignore files, hooks, undoing things.
- [agents](agents.md): setting up Claude Code, Codex or Cursor.
- [marks](marks.md): recording which commit passed your tests, and deploying from it.
