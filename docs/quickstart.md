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

or `oak init --import-git` inside a git checkout. See [git](git.md). For a large repository, `--shallow` leaves out the history and `--path DIR` checks out only some folders ([sparse-clones](sparse-clones.md)).

You're now on a branch of your own, such as `zdgeier-3f2a8b`, that starts from `main`. You never work on `main` directly.

## 2. Start a task

```bash
oak start "Add a dark-mode toggle to the settings page"
```

This makes a worktree beside your checkout, on a new branch from the latest `main` named after the summary, sets the summary as the branch's [description](branches.md), and pushes the branch. It prints the worktree's path; `cd` there and work in it. In a repository made with `oak init`, the push waits until step 5 links it to the server.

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

The first push of a repository made with `oak init` (or imported from git) also creates it on oak.space, so Oak needs to know which organization owns it. On a terminal, `oak push` asks. In a script or an agent run, name it:

```bash
oak push --repo acme/my-app       # or OAK_REPO=acme/my-app
```

`acme` must be an organization you can publish to; every account has a personal one named after its username. After this, plain `oak push` works. Agents should ask rather than guess the organization.

The branch is now on the repository's Branches page. `oak open` opens it in a browser.

## 6. Merge it

```bash
oak merge
```

If `main` has moved since you started, `oak pull` first. You can also press Merge on the branch's page. Either way, `main` gets one commit whose message is your description, and the branch is closed. If merging `main` in hits a conflict, see [merging](merging.md).

`oak finish --desc-file desc.md` does steps 4 and 5 at once, and removes the worktree `oak start` made.

## Next

- [coming-from-git](coming-from-git.md): git commands and their Oak equivalents.
- [making-changes](making-changes.md): ignore files, hooks, undoing things.
- [agents](agents.md): setting up Claude Code, Codex or Cursor.
- [marks](marks.md): recording which commit passed your tests, and deploying from it.
