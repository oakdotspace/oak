# Marks

A mark is a named pointer to a commit on `main`, one for each thing you deploy or release, such as `server-prod`. A machine follows the mark: when `main` changes the mark's folders it runs your check, moves the mark when the check passes, and deploys the move. So the mark points at the last commit that passed and went out. Everything that happened to it is in the mark's [log](#a-marks-log).

Oak runs none of your code. The checks and deploys run on your machines, and the mark is how they hand a commit to each other.

## Who can do what

- Everyone who can read the repository can list marks, read their history and wait on their moves, read-only API keys included.
- A mark's **followers** are organization agents listed on it (`--follower NAME`); only the repository's writers and admins see who they are. Only followers get the repository's id with each move, and they can write the mark's logs on its moves and checks with a read-only key. Being a follower doesn't let an agent move the mark; being on its owner group does.
- The members of a mark's owner group who can write the repository move it, forward or back (agents on the group count). Organization owners and admins can too. A mark with no owner group can be moved by anyone who can write the repository. An API key needs the `write` scope, or the `release` scope, to move one. A key with only `read` and `release` moves marks and writes nothing else, which suits the machine that follows one.
- Whoever may move a mark may also pause and resume it (see Pausing).
- Owners and admins create, change and delete marks, in the repository's **Settings → Marks**, with `oak mark create`, `set`, `paths` and `delete`, or over the API. A change can name the `expected_policy_version` it was made against, and is refused when the mark changed since.

A thing that needs a person to sign off before it goes out gets an owner group of the people who sign off, and a follower with only `--run`: it deploys what they move the mark to.

## Create, move, roll back

```bash
oak mark create web --path services/web --path libs/ui --owner-group web --follower web-deploy
oak mark move web main                 # main's head
oak mark move web 3f2a8b1c --note "ship the new cache"
oak mark rollback web 1d9e0c77         # an earlier commit
oak mark list
oak mark show web
oak mark log web                       # everything that happened to it
```

The group and the agent have to exist first (`oak group create`, `oak org agent create`). A mark starts at `main`'s head unless you pass `--commit`. Creating a mark deploys nothing: followers skip its first move. Commits are `main`, a full hash, or a unique prefix of at least seven characters. Every `oak mark` command takes `--repo OWNER/NAME` (default: the checkout's repository), `--server URL` and `--json`.

The rules a move has to pass:

- **Forward only.** `move` goes to the mark's commit or a later one on `main`'s first-parent history. A commit that isn't on `main` (a branch commit) is refused. Moving to the commit the mark is already at is allowed, which is how you run a deploy again.
- **Rollback.** `rollback` goes to a commit before the mark's.

## Folders

A mark names the folders (or files) of `main` it is about with `--path` (repeatable; `oak mark paths MARK PATH...` changes them later, repo admins). Whenever `main`'s head holds something different under those paths than the mark's commit, its followers hear about it: a **change**. Oak decides what changed from the tree hashes of the paths, so two commits with the same files under them count as the same however far apart they are, and changes elsewhere in the repository never wake a follower. Name every folder the build reads: a change to a folder the mark doesn't list won't rebuild it. A mark without paths hears no changes, so `--check` never runs for it: it moves only when someone moves it. `oak mark list --changed` lists the marks whose folders hold something new at `main`'s head.

## Following a mark

```bash
oak mark follow web --repo acme/monorepo --check scripts/test.sh --run scripts/deploy.sh
```

`oak mark follow` does two jobs, one per script:

- **`--check`** runs on every change. The follower checks `main`'s head out into a work dir (`./oak-mark-<mark>` by default; a clone made the first time) and runs the check there with `OAK_EVENT=change`. When it exits 0, the follower moves the mark to that commit, unless someone moved or paused the mark while the check ran: then it stays where they left it, and the mark's log says "passed (change), not moved". When it fails, the mark's log says "failed (change)" with the end of the output, and the mark stays where it was. Each change runs once: a fix that lands after a break is the next change, and it goes out on its own.
- **`--run`** deploys every move: the one the check just made, and anyone's move or rollback by hand. It checks the move's commit out and runs the script there. When the deploy of a move the follower made itself fails, the follower rolls the mark back to the commit it came from (which pauses it, and the rollback is deployed next), or pauses the mark if its credential may not roll back.

Give both for a thing that deploys, only `--check` for one that only needs the newest commit that passed (a scheduled job that reads the mark's commit), and only `--run` for one a person moves by hand. Moving the mark takes a credential that may move it, so a follower with `--check` usually runs as an [organization agent](api-keys.md) on the mark's owner group, with a key that has the `release` scope. That key lives on the machine that follows, so the people and agents who merge never need the right to move the mark themselves.

What the follower does goes in the mark's [log](#a-marks-log): "checking (change)", then "passed" or "failed (change)"; and for a deploy "deploying (move #12 by zach)", then "live (move #12)" or "failed (move #12)", each followed by the end of the script's output. While a script runs, the follower updates its entry every few seconds (see Steps and progress), and the entry stays when the run ends. Arguments for the `--run` script go after `--`.

It handles one event at a time. If several land while a script runs, only the newest runs next. What it handled is kept in a state file (`--state-file`, default `<dir>.follow.json`), so a restart carries on from there. Without one it starts with the mark's newest move, unless that is its creation; a move or change that was running when the follower stopped is reported `failed` and not run again (move the mark again to retry a move). `--once` handles at most one event and exits, which suits a cron job or a test. `--no-checkout` runs the scripts without checking anything out. Run it as one of the mark's followers so the scripts get `OAK_REPO_ID` and its logs may be written with a read-only key.

The check runs with:

| Variable | What |
|---|---|
| `OAK_COMMIT` | `main`'s head |
| `OAK_EVENT` | `change` |
| `OAK_MARK`, `OAK_MARK_PATHS` | The mark, and its paths one per line |
| `OAK_INPUTS` | A hash of what is under the paths |
| `OAK_REPO`, `OAK_REMOTE`, `OAK_LINE` | The repository, the server, and `main` |
| `OAK_REPO_ID` | The repository's numeric id (followers only) |

The deploy runs with:

| Variable | What |
|---|---|
| `OAK_COMMIT` | The commit the mark moved to |
| `OAK_EVENT` | `move` |
| `OAK_MARK`, `OAK_MOVE_ID`, `OAK_MOVE_KIND` | The mark, the move's id, and `create`, `forward` or `rollback` |
| `OAK_REPO`, `OAK_REMOTE` | The repository and server |
| `OAK_LINE` | `main` |
| `OAK_REPO_ID` | The repository's numeric id (followers only) |

Secrets stay on the machine that follows: put them in its environment, not in Oak.

### Steps and progress

A script names its steps by printing a line `::step <name>` (on stdout or stderr) as each one starts:

```bash
echo "::step build";  cargo build --release
echo "::step test";   cargo test
echo "::step upload"; ./upload.sh
```

While a check or deploy runs, the follower updates its entry in the mark's log every five seconds or so, and at once when a step starts. Its headline says where the run is, with an estimate from the last run of the same kind that passed (the follower keeps those times in its state file):

```
checking 3f2a8b1c: test, 6m of ~13m

checkout  4s
build     2m 10s
test      3m 52s so far, ~7m 0s

<the last 200 lines of output>
```

The checkout counts as a step of its own. A script that prints no steps still gets the elapsed time and the end of its output. When the run ends the entry says "passed", "failed" or "live" as above.

### Watching a run

```bash
oak mark watch web             # a line per step; exit 0 when it passes or goes live, 1 when it fails
oak mark watch web --log       # and the script's output as it arrives
oak mark watch web --json      # events as JSON lines on stderr, one document on stdout at the end
```

`oak mark watch` follows the mark's run in progress or, when none is running, waits for the next one. `--timeout SECONDS` gives up (exit 1). `oak mark show` includes the run in progress.

While a change at `main`'s head under the mark's paths has no check running, the mark's page and `oak mark watch` say why: "waiting: follower offline since 2026-12-29 14:05 UTC" when no follower has asked for work in the last 90 seconds, "queued behind 3f2a8b1c" when the follower is busy with another commit, or "queued: the follower is busy" when it waits for a free job under `--jobs`. A mark nothing follows, such as one people move by hand, never waits. The server hears from each follower every time it waits for work and every time it writes progress, and only the repository's writers and admins see what it is doing.

### Many marks on one machine

One follower can follow every mark whose name matches a pattern (`*` stands for any run of characters), in one request to the server however many marks match:

```bash
oak mark follow --match 'web-*' --repo acme/monorepo --check scripts/test.sh --run scripts/deploy.sh --jobs 8
```

Each mark gets its own work dir under `--dir` (`./oak-marks/<MARK>` by default) and its own logs, up to `--jobs` scripts run at once, and one failing doesn't hold up the others. A mark it starts following isn't deployed until it moves again, but a change already waiting at `main`'s head is checked right away.

## Pausing and rolling back

To hold a mark, pause it: its followers stop getting change events until it's resumed, and moving or rolling it back by hand still works. A rollback of a mark with paths pauses it too, so the next change doesn't deploy straight over it.

```bash
oak mark pause web --note "bad cache config"
oak mark rollback web 1d9e0c77
oak mark resume web
```

## Showing the public main up to a mark

A public repository can show the public `main` as of a mark instead of its newest commit. Land and deploy a security fix, then move the mark, and that is when the public sees it:

```bash
oak mark create public
oak repo visibility public --up-to public --repo acme/web
oak mark move public main              # show the public everything so far
oak repo visibility public --all --repo acme/web   # stop: the public sees all of main
```

Owners and admins of the organization set it, there or in Settings → Access. Any mark will do. The public is everyone who can read the repository only because it's public: people signed out, and accounts with no [group](groups.md) that reaches it, members of the organization included.

For them the repository ends at the mark, everywhere: web pages, the API, clones and pulls, MCP, live updates and events. Nothing says there is more.

- **Branches.** They see branches that were merged by the mark, and branches from outside contributors that are built on commits they can see. The team's open branches are hidden, since work in progress can give a fix away.
- **Logs.** They see which commits a mark moved to and when, but nothing written in its [log](#a-marks-log): no notes, and no output of checks and deploys.
- **Outside contributors** branch from the commit the mark is at. A conflict with something newer shows only to the team, so tell the contributor when you move the mark. A branch name the team is using is refused as taken.
- **Webhooks** hear only what the public sees, unless **Who reads it** is a group ([Webhooks](webhooks.md#who-reads-it)).
- **GitHub sync** sends `main` up to the mark and no branches, and Oak has to be the one that makes `main`.
- **[Sites](pages.md)** are deployed from the mark's commit, again each time it moves. A site whose folder isn't there at the mark stops serving until the public sees a commit that has it.
- **Moving the mark publishes.** Give it an owner group of the people who may. Rolling it back hides the later commits again, but not from anyone who already has them, nor on GitHub.
- The mark can't be deleted while the public sees the repository up to it.
- **Making the repository private** keeps the mark, for what a private repository can still publish: its sites, GitHub sync, [folders open to everyone](path-permissions.md) and public [folder repositories](folder-repos.md) end there. Settings → Access still shows it.

It covers whole commits. To keep a folder from some readers for good, use a [path rule](path-permissions.md).

## A mark's log

A mark's log is everything that happened to it, newest first: every move, check, deploy, pause and note. Nothing in it is replaced, so a deploy that failed is still there after the one that worked.

```bash
oak mark log web                       # one line for each thing that happened
oak mark log web 3f2a8b1c              # what was written at one commit, output included
oak mark note web "Held until the migration is done"
```

```
2026-12-24 13:16  live          3f2a8b1c  4 commits  web-deploy
2026-12-24 12:50  check failed  9c41d7e2  test result: FAILED. 212 passed; 2 failed  web-deploy
2026-12-23 17:02  moved back    1d9e0c77  cache errors  3 commits  zach
2026-12-23 16:40  deployed      77ab02f9  3 commits  web-deploy
```

What belongs together is one line: a check that passed, the move it made and the deploy that followed. "Live" is what the mark's current move has running, and "deployed" is what was live before it. The count is the commits that move brought, only those touching the mark's folders when it has some. Commits you can't read aren't counted, and what happened at them isn't listed.

Anyone who can write the repository can write to a mark's log, with a key that has the `write` scope, and everyone who can read the repository can read it, except the public of a repository [shown up to a mark](#showing-the-public-main-up-to-a-mark). The note on a pause is another exception: only the repository's admins, and its writers who can read all of the mark's folders, see it. A note is about the mark's commit unless `--commit` names another.

A script that deploys without `oak mark follow` can record how it went:

```bash
oak mark log web main --body-file deploy.txt --url https://ops.example/deploys/7   # `-` reads stdin
```

That is free text, usually Markdown, whose first line is the headline. A first line that starts with "checking", "passed", "deploying", "live" or "failed" says how a run is going, and the next one from the same author about the same commit updates a run still going. It counts for the mark's current move when the mark is at that commit; `--move-id ID` names another. Over 64 KiB, its start and end are kept.

## On the web

On the History tab, a green line above a commit names the marks that are there: that commit and everything under it is out. Over the commits are the marks that moved most recently and how far behind each is, counting only commits that touch its folders. **All marks** appears when there are more, and lists every mark, with a filter and its owner groups. Signed out, a public repository's marks show without their groups.

A mark's page says where it is and since when, whether it's live, and which commits aren't out yet. While its check or deploy runs, a **Now** line says what is running, on which commit, the step, the time so far and the estimate; it opens in place to the steps and the end of the output, and keeps up without a reload. While a change waits for the follower, the line says why.

Under that is the mark's log, by day. A line opens to the commits it brought and the output of its check and deploy. If you may move the mark, **Move** takes a commit (`main`, a hash or a unique prefix), and a line's **Move back to before this** undoes that move and what came after. Going back asks first, and you can say why. The rules are the same as for `oak mark move` and `oak mark rollback`. A commit's page shows what was written about each mark there, in full.

## API

| Request | What |
|---|---|
| `GET /api/:owner/:name/marks?limit=N&after=NAME` | Every mark by name, with how far behind `main` it is (`behind`) and how many of those commits touch its folders (`not_out`). With `limit`, that many at a time: pass `next` as `after` for more. Signed out, `owner_group` is left out |
| `POST /api/:owner/:name/marks` | Create one (`name`, `description`, `commit`, `note`, `owner_group`, `followers`, `paths`) |
| `GET`, `PATCH`, `DELETE /api/:owner/:name/marks/:mark` | Show, change, delete |
| `POST /api/:owner/:name/marks/:mark/move`, `…/rollback` | `{"commit", "note"}`. With `expected_move_id`, it is refused (`mark_moved`) when the mark has moved since that move; with `unless_paused`, it is refused (`mark_paused`) while the mark is paused |
| `GET /api/:owner/:name/marks/:mark/moves` | The moves, newest first, with what was written about each |
| `GET /api/:owner/:name/marks/:mark/history?limit=N&before=TIME` | The mark's log, newest first, one row for each thing that happened: `at`, `status`, `commit`, `from`, `commits` (how many it brought), `text`, `by`, `move_id`, `url`, and with `output=true` what its check and deploy printed. `next_before` is the next page. `status` is `live`, `deployed`, `deploying`, `failed`, `checking`, `check_passed`, `check_failed`, `not_finished`, `moved`, `moved_back`, `created`, `note`, `paused` or `resumed` |
| `GET /api/:owner/:name/marks/:mark/logs?limit=N&before=ID` | What was written to the log, as it was written, newest first: `kind`, `state`, `commit`, `headline`, `body`, `url`, `move_id`, `author`, `created_at`, `updated_at`. `commit=C` for one commit |
| `POST /api/:owner/:name/marks/:mark/logs` | Write to the log: `{"commit", "body", "url", "move_id"}` (`commit` defaults to the move's, then the mark's). `"kind": "note"` makes it a note whatever its words. A follower adds `progress` (`kind`, `state`, `step`, `steps`, `started_at`, `estimate_seconds`) |
| `GET /api/:owner/:name/marks/:mark/now?after=VERSION&timeout=S&log=true` | The mark's run in progress (or its last): `run` (`kind`, `state`, `commit`, `headline`, `step`, `steps`, `elapsed_seconds`, `estimate_seconds`, with `log=true` the end of the output), `follower` (writers and admins: `online`, `seen_at`, `doing`, `commit`), `waiting` (`reason`, `text`) and `version`. With `after`, it waits up to 55 seconds for something newer |
| `GET /api/:owner/:name/marks/:mark/follow?after=ID&timeout=S` | Waits up to 55 seconds for a move newer than `after`; returns the newest move, and for the mark's followers the variables above. With `changes=true` (and `since=COMMIT`, the last change handled) it also answers with a `change` when `main`'s head changed the mark's paths. `doing` (`idle`, `running` or `queued`, with `doing_commit`) says what the follower is doing |
| `POST /api/:owner/:name/marks/follow` | The same for many marks: `{"match" or "marks", "cursors": {mark: {"after", "since"}}, "skip", "changes", "timeout", "doing": {mark: {"state", "commit"}}}`; returns `events` (one per mark with something new) and starting `cursors` for marks it had none for |
| `POST /api/:owner/:name/marks/:mark/pause`, `…/resume` | Stop or restart change events (`{"note"}` on pause) |
| `GET /api/:owner/:name/commits/:commit/logs` | What was written about every mark at a commit |

Every move also sends the `mark.moved` [webhook](webhooks.md) event, with `mark`, `move_id`, `move_kind` and `from_commit`, and every check a follower finishes sends `mark.checked`, with `mark`, `result` (`passed` or `failed`) and `headline`. The [MCP server](mcp.md) can list marks and read their logs.
