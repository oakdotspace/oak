# Working with agents

Oak doesn't run agents; you bring your own, such as Claude Code, Codex, Cursor or a script. The CLI is made to be driven by a program as well as a person.

## The model

- **One branch per session.** Begin each agent run with `oak start "<summary>"`, which makes a worktree on a new branch. A session you don't like gets closed, and `main` never sees it.
- **The agent writes the description.** Commits carry no message, so the agent's account of what it did goes in `oak desc`, and becomes the commit message on `main`.
- **The agent publishes; you merge.** The agent ends with `oak finish`, which leaves its branch pushed. You [review](reviewing.md) and [merge](merging.md), or ask the agent to.

## Install the agent skill

```bash
oak skill install            # writes .claude/skills/oak-vcs/; commit it
oak skill install --global   # or ~/.claude/ for every project on this machine
```

The `oak-vcs` skill is a `SKILL.md` plus reference files in the Agent Skills format. It teaches an agent to recognize an Oak repository (a `.oak/` directory and no `.git`), to use `oak` instead of `git`, and the workflow in these docs, including which commands need a terminal unless given a name or flag. Committed to the repository, every collaborator's agent picks it up.

The skill is built into the CLI, so it matches the version that wrote it. After `oak upgrade`, `oak skill status` says whether each installed copy is `current` or `stale`.

```bash
oak skill status --json      # each copy (this repo, user-wide) and whether it matches this CLI
oak skill show               # print SKILL.md to stdout; `oak skill show commands.md` for a reference file
```

For agents that read `AGENTS.md` rather than skills, `oak init` offers to write an `AGENTS.md` explaining Oak and a one-line `CLAUDE.md` that points at it. Any agent can run `oak skill show` to read the guide, and `oak docs PAGE` to read these docs.

## Rules to give an agent

If you'd rather put it in your own prompt or `AGENTS.md`, this is the core:

```text
This repo uses Oak (the `oak` CLI), not git. Never run git commands here.
- Begin every task with `oak start "<summary>" --json`: a new worktree on a
  branch from the latest main, described and pushed. Work in the worktree.
- main lives on the server; never try to push to it.
- `oak commit` takes no message. Describe the branch once with `oak desc "..."`;
  it becomes the commit message on main, so write it for a reviewer.
- Finish every task with `oak finish --desc-file <file> --json`.
- If `oak pull` reports a conflict, resolving it is your next action:
  `oak conflict status`, edit the listed files, `oak pull --continue`.
- Don't run `oak merge` unless you were asked to land the branch.
- Prefer --json output. Commands that open a UI or prompt (bare `oak diff`,
  `oak switch` with no name, `oak clone` with no repo, `oak split` without --plan)
  need a terminal; use `oak diff --print`/`--stat`/`--json` and pass names.
- `oak reset` / `oak restore` ask for confirmation; pass -f only after
  `oak status` shows what you'd discard.
- First push of a brand-new repo: `oak push --repo <org>/<name>`. Never guess the
  org; ask if you don't know it.
- Lost? Run `oak agent state --json --compact`.
```

## Starting a task

```bash
oak start "fix the auth redirect" --json   # --name BRANCH to choose the branch name
```

It makes a worktree beside your checkout, creates a branch there from `main`'s head named after the summary, sets the summary as the description, and pushes the branch. The receipt's first field, `worktree`, is where to work; `oak finish` there removes it. In a new repository the push waits until the [first push](quickstart.md) links it.

`oak pull` picks up changes on `main` while you work.

## JSON

Every command an agent needs takes `--json`:

| Command | Use |
|---|---|
| `oak start "<summary>" --json` | Begin a task. The receipt names the worktree, the branch, and whether the push went through (`pushed`, `push_error`). |
| `oak agent state --json --compact` | The repository, branch, what's changed, what's unpushed, and `recommended_next_commands`. |
| `oak status --json --compact` | Bounded working-tree status. |
| `oak diff --json --hunks --max-bytes N` | The diff, with a byte budget. |
| `oak commit --json`, `oak push --json`, `oak pull --json` | Receipts with what happened and what to do next. |
| `oak finish --desc-file <file> --json` | Describe, checkpoint and publish in one step (below). |
| `oak conflict status`, `oak conflict show --json` | Conflict state, file by file. |
| `oak mark list --json` | Every [mark](marks.md), such as `server-prod`, and how far behind `main` it is. |
| `oak ls`, `oak cat` with `--remote` | Read a path on the server without cloning ([remote-inspection](remote-inspection.md)). |
| `oak branch triage --remote` | Score every open branch, for review. |
| `oak docs --search WORDS --json` | Find the docs page that covers something. |

Many results include `recommended_next_commands`, exact commands for the next step. Run one of those rather than guessing flags.

Exit codes: `3` repository locked (retry), `4` working tree has changes, `5` conflicts, `6` network, server or sign-in. The table is in [cli](cli.md).

## Finishing a task in one command

```bash
oak finish --desc-file /tmp/desc.md --json
```

`oak finish` first checks that it can publish, then sets the description, checkpoints uncommitted changes and pushes. If the check refuses, nothing has changed. If a later step fails, the JSON names the step that completed and the command to run next. In a worktree made by `oak start`, a finish that publishes everything then removes the worktree.

### Unconfirmed publications

Sometimes a push was sent but the reply never came, so nobody can tell whether it landed. `oak finish` and `oak push` report this as exit 6 with `publication_unconfirmed`, and give no command to retry, since a second push on a guess can duplicate or overwrite work. Check first:

```bash
oak agent state --refresh --json --compact  # re-reads the server; shows interrupted publications
oak branch show BRANCH --remote --json      # the head the server holds
```

If the server holds your commit, it landed. If it holds the old head, it didn't, and you can push again. The local record of the interrupted push stays, and holds back push and finish advice, until you remove it with `oak agent publication forget OPERATION_ID --acknowledge-unknown --json`, which accepts that its outcome stays unknown. Checking the server never removes it.

## Keeping a branch mergeable

An agent that should keep its pushed branch mergeable until someone merges it can wait on it:

```bash
oak branch wait --json
```

It returns when the branch is merged or closed, or when `main` moves and the branch no longer merges cleanly. On a conflict (exit 5, `"event": "conflicts"`), its `recommended_next_commands` are the fix: `oak pull`, resolve, `oak pull --continue`, test, `oak push`, and wait again. A move of `main` that merges cleanly needs nothing; `--on-main-move` reports those too. `--timeout SECONDS` returns `"event": "timeout"` for agents whose commands have a time limit.

## Other ways to work

- [MCP server](mcp.md) when your agent connects to a URL instead of running commands.
- [Roots](roots.md) for release lines.

## Credentials for unattended agents

An agent on a server, in CI or in a container should use an API key instead of `oak login`:

```bash
export OAK_API_KEY=oak_...
```

Give an agent a key that can do no more than its job. A key for an agent works in one organization, reads and writes as a member of the groups you choose, and can push but never merge. An organization agent has a name of its own and reaches what its groups reach. See [api-keys](api-keys.md).

## Running many agents at once

Give each agent its own branch and its own working tree. Clone once, then start each task in a worktree beside the clone. A worktree is another checkout on its own branch, made without downloading what the clone already holds:

```bash
oak clone acme/web --shallow && cd web
oak start "fix login"     # ../web-fix-login
oak start "add search"    # ../web-add-search
claude -p "Work in ../web-fix-login, on the branch already started there ..." &
claude -p "Work in ../web-add-search, on the branch already started there ..." &
wait
oak branch triage --remote
```

`oak worktree add DIR` makes one on a new branch named after the folder, `oak worktree list` shows them all, and `oak worktree remove DIR` deletes one once its work is pushed. A branch is checked out in only one worktree at a time; `oak switch` refuses a branch another worktree has.

The [example session](example-session.md) walks through this end to end.

## Feedback from agents

`oak feedback` files a bug or feature request from the terminal and returns a reference (`fb-N`):

```bash
oak feedback -m "oak pull --json omits parent_head_after on fast-forward" --json
```

Without `-m` or `--file` it opens your editor, or fails when there's no terminal.

## Privacy

Oak makes no AI calls on your behalf and doesn't train on your code. Whatever agent you bring is its own integration, with its own data policy.
