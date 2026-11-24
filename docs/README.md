# Oak

Oak is version control, and the hosting around it, for people who work with coding agents. You and your agent (Claude Code, Codex, Cursor, or anything that can run a shell command) branch, commit and publish through the `oak` CLI, and oak.space holds the repositories.

Oak doesn't run agents or make AI calls on your behalf, and it doesn't train on your code.

## The ideas

1. **A branch is a task.** One unit of work, often one agent session. `oak start "summary"` makes a worktree on a new branch off `main` for each task.
2. **Commits are checkpoints.** `oak commit` takes no message. The branch description (`oak desc`) says what the change is.
3. **`main` lives on the server.** Every branch comes off `main`, and only merges reach it. Direct pushes to `main` are refused.
4. **Merging squashes.** A merged branch becomes one commit on `main` whose message is the branch description.
5. **You don't need the whole repo.** [Shallow and sparse clones](sparse-clones.md) leave out history or folders, and [`oak ls --remote` and `oak cat --remote`](remote-inspection.md) read a repo without cloning it.

Around that, oak.space has [groups](groups.md) and [path rules](path-permissions.md) for who can see and change each folder, [encrypted paths](encrypted-paths.md) for files the server can't read, [signed commits](signing.md), [marks](marks.md) for recording what passed and what's deployed, [roots](roots.md) for separate timelines, [Pages](pages.md) for static sites, [webhooks](webhooks.md) and an [HTTP API](api.md).

## Where to start

| To | Read |
|---|---|
| Install the CLI and sign in | [install](install.md) |
| Put a repo on Oak and merge a change | [quickstart](quickstart.md) |
| Map what you know from git | [coming-from-git](coming-from-git.md) |
| Set up a coding agent | [agents](agents.md) |
| Look up a command or flag | [cli](cli.md) |

## Reading these docs

Each page is a Markdown file in the `docs/` folder of the [oak/oak](https://oak.space/oak/oak) repository. Every page has a plain-text form (add `.md` to its address), and [llms.txt](https://oak.space/oak/oak/docs/llms.txt) lists them all. From a terminal, `oak docs` lists the pages and `oak docs PAGE` prints one.

## Platforms

The CLI ships for macOS (Apple Silicon and Intel), Linux x86_64 and Windows x86_64. A Linux ARM64 binary is published too, but the installer doesn't pick it yet; see [install](install.md).

## Getting your data out

`oak export` writes a repository's whole history into an ordinary git repository. See [git](git.md).
