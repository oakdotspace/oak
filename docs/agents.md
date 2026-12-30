# Working with agents

Oak doesn't run agents; bring your own (Claude Code, Codex, Cursor, or a script). The CLI is built for programs as well as people.

## The model

- **One branch per session:** `oak start "<summary>"` creates a worktree on a new branch. Unused sessions can be closed without touching `main`.
- **Branch descriptions as history:** commits have no message; the agent records what it did in `oak desc`, which becomes the squash-merge message on `main`.
- **Agents land routine work:** an agent merges its own finished, checked branch unless you or the repository ask for review first. Otherwise `oak finish` publishes the branch for you to [review](reviewing.md) and [merge](merging.md).

## Install the agent skill

```bash
oak skill install            # .claude/skills/oak-vcs/ (commit to share with collaborators)
oak skill install --global   # ~/.claude/skills/oak-vcs/ (every project on this machine)
oak skill status --json      # check whether installed copies are current or stale
oak skill show [FILE]        # print SKILL.md (or e.g. commands.md) to stdout
```

The `oak-vcs` skill (Agent Skills format) is bundled in the CLI, so it matches the installed version. It teaches agents to recognize `.oak/` repos, use `oak` instead of `git`, and pass non-interactive flags. After `oak upgrade`, check `oak skill status`.

For agents that read `AGENTS.md` instead of skills, `oak init` offers to write (and `oak init --agents-md` writes without asking) `AGENTS.md` plus a one-line `CLAUDE.md` (`@AGENTS.md`). Any agent can run `oak skill show` and `oak docs PAGE`.

## Rules to give an agent

Core rules for a system prompt or `AGENTS.md`:

```text
This repo uses Oak (`oak` CLI), not git. Never run git commands here.
- Start every task with `oak start "<summary>" --json` (new worktree + branch from main, described and pushed). Run all task commands in that worktree.
- `main` lives on the server; never push to it.
- `oak commit` takes no message. Describe the branch with `oak desc "..."` (becomes the squash-merge message on main).
- Finish with `oak finish --desc-file <file> --json`.
- On `oak pull` conflicts: `oak conflict status`, edit listed files, `oak pull --continue`.
- Merge your own routine, finished work after local checks and a clean `oak merge --dry-run --json`. Publish without merging when review is required.
- Prefer `--json`. Avoid interactive commands: use `oak diff --print`/`--stat`/`--json`, and pass names to `oak switch` and `oak clone`.
- `oak reset` / `oak restore` prompt; pass `-f` only after `oak status` confirms what will be discarded.
- First push of a new repo: `oak push --repo <org>/<name>` (ask for the org if unknown).
- Lost? Run `oak status --json --compact`.
```

## Starting and syncing

```bash
oak start "fix the auth redirect" --json   # --name BRANCH to pick the branch name
```

Creates a sibling worktree on a new branch off `main`, sets the description, and pushes (in a new unlinked repo, push waits for the [first push](quickstart.md)). Work in the receipt's `worktree` path; `oak finish` removes it when done. Run `oak pull` to merge in updates from `main`.

## JSON commands

| Command | Use |
|---|---|
| `oak start "<summary>" --json` | Begin a task (`worktree`, `branch`, `pushed`, `push_error`). |
| `oak status --json --compact` | Branch, bounded working-tree changes, `recommended_next_commands`, and `others`: open branches [changing the same files](branches.md#who-else-is-in-a-file). |
| `oak diff --json --hunks --max-bytes N` | Diff with a byte budget. |
| `oak commit --json`, `oak push --json`, `oak pull --json` | Receipts with next commands. |
| `oak finish --desc-file <file> --json` | Describe, checkpoint, and publish in one step. |
| `oak why FILE:LINE --json` | The tasks that shaped a line, with their descriptions. Useful before changing code whose reason isn't clear. |
| `oak conflict status`, `oak conflict show --json` | Per-file conflict state. |
| `oak mark list --json` | All [marks](marks.md) (e.g. `server-prod`) and how far behind `main` they are. |
| `oak ls`, `oak cat` with `--remote` | Read remote paths without cloning ([remote-inspection](remote-inspection.md)). |
| `oak branch triage --remote` | Score open branches for review. |
| `oak docs --search WORDS --json` | Search docs pages. |

Follow `recommended_next_commands` instead of guessing flags.

Exit codes: `3` repo locked (retry), `4` dirty tree, `5` conflicts, `6` network/server/auth. Full table in [cli](cli.md).

## Save before each step

`oak undo --save` saves the uncommitted files in this checkout, new ones included, so that [`oak undo`](making-changes.md#get-lost-work-back) can go back one step at a time. It does nothing when no file changed. In Claude Code, run it before each command or edit, in `.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash|Edit|Write",
        "hooks": [{ "type": "command", "command": "oak undo --save --json >/dev/null 2>&1 || true" }]
      }
    ]
  }
}
```

## Finishing a task

```bash
oak finish --desc-file /tmp/desc.md --json
```

Preflights, saves the description, checkpoints dirty files, pushes, and marks the branch [ready](branches.md) (`ready` in the JSON). A failed preflight changes nothing; a failed later phase reports what completed and the next command, and exits with the code of what it failed on (`5` when the branch needs `oak pull`, `6` for the server or network). In a worktree created by `oak start`, a completed finish deletes the worktree, except where it opens a [pull request on GitHub](git.md#work-on-a-github-repository).

### Unconfirmed publications

If a push reply is lost, `oak push` exits `6` with `publication_unconfirmed`, and `oak finish` exits `6` with `finish_phase_failed`. Neither names a retry command (retrying blindly can duplicate or overwrite work). Inspect first:

```bash
oak branch show BRANCH --remote --json  # head currently on the server
```

If the server holds your commit, it landed; if it holds the old head, push again.

## Keeping a branch mergeable

```bash
oak branch wait --json
```

Holds until the branch is merged, closed, or conflicts with `main` (exit `5`, `"event": "conflicts"`). On conflict, run its `recommended_next_commands`: `oak pull`, resolve, `oak pull --continue`, test, `oak push`, and wait again. Clean moves of `main` keep waiting unless `--on-main-move` is passed. Use `--timeout SECONDS` (`"event": "timeout"`) when commands have time limits.

## Parallel agents

Give each agent its own worktree (shares local objects without re-downloading):

```bash
oak clone acme/web --shallow && cd web
oak start "fix login"     # ../web-fix-login
oak start "add search"    # ../web-add-search
claude -p "Work in ../web-fix-login, on the branch already started there ..." &
claude -p "Work in ../web-add-search, on the branch already started there ..." &
wait
oak branch triage --remote
```

Manage worktrees with `oak worktree add DIR`, `oak worktree list`, and `oak worktree remove DIR`. A branch can be checked out in only one worktree at a time. See the [example session](example-session.md).

## Credentials, MCP, and feedback

- **Unattended credentials:** export `OAK_API_KEY=oak_...` instead of `oak login`. Scope agent keys to one org and only the needed groups; agent keys can push but never merge. See [api-keys](api-keys.md).
- **One folder, one branch:** `oak start "fix the date picker" --only apps/web` makes a checkout and a key that reach only that folder and that branch, until it is merged or closed. The receipt has the command that makes the same checkout in a container. See [a key for one task](api-keys.md#a-key-for-one-task).
- **MCP:** connect URL-based agents via the [MCP server](mcp.md).
- **Feedback:** `oak feedback -m "message" --json` (or `--file`; fails without `-m`/`--file` when non-interactive).

## Privacy

Oak makes no AI calls on your behalf and does not train on your code. Any agent you bring uses its own integration and data policy.
