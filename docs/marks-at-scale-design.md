# Marks for many deploys in one repo

Status: phases 1–3 are built (folders, change events, pause, many marks per
follower), and the check-then-deploy split below replaced `--on`. oak/oak
moves over (phase 6) with runbook 19 (internal). Phases 4 and 5 are not built.

## What we want

A repo can hold thousands of things that deploy on their own: a folder with
its own build and its own deploy. For a repo like that we want:

1. A change merges as soon as it is up to date with `main` (merge first, fix
   forward). Nothing here gates a merge.
2. Each one ships the newest commit that builds and passes its tests, without
   anyone moving a mark by hand, and keeps the last good commit live when a
   change breaks it.
3. Teammates ship by merging. Nobody needs a person's `release` rights.
4. It stays cheap with thousands of them and `main` moving every few minutes:
   nothing wakes for a folder a commit didn't touch, and nothing is stored per
   folder per commit.
5. A new task starts from a commit where what it touches is known good, so a
   broken `main` doesn't spread into new branches.

All with **one mark per deployable thing** and no new concept in the VCS. A
mark stays a named, movable piece of metadata on a commit. It learns which
folders it's about, and its followers hear when those folders change.

## What exists today

Marks (`docs-pages/marks.md`, migration 0185, `oak_storage::marks`,
`server::marks`, `server::api::marks`) are named pointers to a commit on
`main`'s first-parent history, with an owner and followers (organization
agents). `requires` and required approvers existed for mark chains and were
dropped (migration 0200). Moves are forward-only, rollback takes an
admin or the owner group with `allow_group_rollback`, and every move is
appended to `mark_moves` and signed as an `oak-release-grant-v1` grant.
`oak mark follow MARK --run SCRIPT` long-polls one mark and runs the script
when the mark **moves**. History reads only the marks at the commits on screen,
so thousands of marks are already fine there.

oak/oak used two or three marks per thing: someone ran the tests and moved
`server-good`, then a person with release rights moved `server-prod`, which
the deploy machine followed. For thousands of deploys that means twice the
marks, a person in every deploy, and a long-poll per mark.

## The change

### A mark names folders

```bash
oak mark create api --path services/api --path libs/http --follower api-deploy
```

`paths` is a list of directories (like path rules: no globs). A mark without
paths covers the whole repo, as today.

**A mark's inputs at a commit** are the tree hashes of its folders there,
hashed together. Trees are content-addressed, so equal inputs mean
byte-identical files in every folder the mark names. Oak computes this from
trees it already stores, and caches it for commits someone asks about.

A mark is **behind** when its inputs at `main`'s head differ from its inputs
at its own commit. A mark whose folders didn't change since its commit is
current, however far `main` has moved.

Folders are what the mark declares it depends on. Oak doesn't read build
files; if `api` reads `libs/http`, list it. Listing too much only rebuilds
more. Listing too little means a change there won't rebuild, the same risk as
a wrong path filter in any CI.

### Followers hear about changes, not only moves

`oak mark follow` gets a second kind of event:

- **move**: the mark moved (as today; a rollback is a move).
- **change**: `main`'s head now has different inputs for the mark than the
  last commit the follower was told about (or the mark's own commit, to start).

Nothing is stored for this. The follow request carries the follower's cursor
(the last move id and the last commit it was told about), and the server
answers when either the mark moved past the cursor, or `main` moved and the
mark's inputs at the new head differ from its inputs at the cursor commit.
Changes elsewhere in the repo never wake it. Changes coalesce: a follower that
was busy hears only about the newest head.

### One follower checks, moves and deploys

```bash
oak mark follow api --check scripts/test.sh --run scripts/deploy.sh
```

On a **change** event the follower checks the new head out and runs the
check:

- if it exits 0, moves the mark to that commit, then runs `--run` for that
  move with its grant, like any move;
- if it fails, files a failing report on that commit (the end of the log) and
  leaves the mark where it is, on the last commit that worked.

The next change tries again from the newest head, so a fix that lands after a
break deploys on its own. On a **move** event (someone rolled back, or moved
it by hand) the follower deploys the mark's commit. When the deploy of a move
the follower made itself fails, it rolls the mark back to where it was, which
pauses it (or pauses it, when it may not roll back).

Splitting the check from the deploy is what lets a deploy that checks a
grant work: the check needs no grant, the move makes one, and the deploy
gets it. So the mark's commit always means "passed and went out", the
reports on the commits after it say why they didn't, and there's one mark
per deployable thing. The scripts decide what "tests" and "deploy" mean; Oak
only sees the move or the report. Without `--check` the follower deploys only
what people move; without `--run` a pass only moves the mark.

### Holding, rolling back, signing off

- **Pause** stops a mark's change events: `oak mark pause api --note "..."`,
  `oak mark resume api`. A paused mark still moves and rolls back by hand.
  Resuming sends one change event if the mark is behind.
- **Rollback** is the existing rollback. It pauses the mark too, so the next
  change doesn't redeploy what was just rolled back.
- **Sign-off.** A thing that needs a person to look first gets a follower
  with only `--run`, and an owner group of the people who sign off.

### Who moves the mark

The follower moves the mark, so the follower's agent needs to be allowed to:
it's on the mark's owner group. For a protected mark (approvers or a fixed
grant identity) the agent's key needs the `release` scope, which organization
agents can hold and a person's agent key can't. That key lives on the deploy
machine, so teammates and their agents ship by merging and never need release
rights of their own. Who may pause, resume and roll back is the owner group,
as today.

### Many marks on one machine

```bash
oak mark follow --match 'web-*' --run scripts/deploy.sh --jobs 8
```

One long-poll covers every mark matching the pattern (or a list of names)
that the caller follows. The server answers with every mark that has an event
past its cursor. Events coalesce per mark, marks run independently up to
`--jobs` at a time, and one failing doesn't hold up the others. The cursors
live in the follower's state file, keyed by mark.

The script gets `OAK_MARK`, `OAK_MARK_PATHS`, `OAK_INPUTS`, `OAK_EVENT`
(`change` or `move`) and the current `OAK_COMMIT`, `OAK_MOVE_ID`, `OAK_GRANT`.
On a change event there's no move yet, so no grant: a deploy that needs one
asks for it with the move the follower makes before activating (see Phases).

## Starting work from a good commit

`oak start` branches from `main`'s head today. With folder marks it can pick
a base where no mark covering the task's folders has a failing change after
it:

- The folders come from a sparse checkout's paths, or `--path`. A full clone
  with neither starts from `main`'s head, and `oak start` names the marks
  whose newest change failed.
- The base is the newest `main` commit at which every mark covering those
  folders has the inputs of its own commit. Usually that's `main`'s head.
- The task merges as usual; `oak pull` brings it up to date first, and merging
  never waits on any of this.

## Storage

Nothing per mark per commit.

- `marks` gains `paths text[]`, `paused`, `paused_note`.
- `mark_inputs (mark_id, commit_hash, inputs_hash)`: a cache for the commits
  someone asked about (heads, mark commits, follower cursors). Derived and
  droppable.
- Follow wakes on any move of `main` or of a mark in the repo. For a change it
  computes inputs at the new head only for the marks being followed, and only
  for marks whose folders overlap the head commit's changed paths, so the cost
  is per change, not per mark.
- "At or after" checks use `commit_main_reach` positions (migration 0190)
  instead of walking the chain.

## Grants

A move made by a follower after a change is signed like any move. Moves of
marks with paths also name the inputs hash, which `oak-release-grant-v1`
doesn't carry, so they use `oak-release-grant-v2` (the v1 fields renamed for
marks, plus `inputs`). v1 stays frozen for marks without paths and the
machines that check it.

A deploy that must check a grant before activating (oak.space's own server
does) needs the move before it activates: the follower builds and tests,
moves the mark, gets the grant, then activates; if activation fails it rolls
the mark back and reports. `--move-before-activate` names that order and
`OAK_ACTIVATE` tells the script which half it's in.

## On the web

A mark's page shows its folders and whether it's paused (Pause / Resume next
to Move here and Roll back here), and the failing reports on the commits after
it. "All marks" gets a "behind" filter. Settings → Marks edits paths in place
in each mark's row.

## oak/oak itself

`server-prod` has the folders `server/` and `core/`; its follower checks each
change, moves the mark when the build and tests pass, and deploys the move.
`cli` has `cli/` and `core/`; its follower only checks and moves, and the
2 PM daily release ships `cli`'s commit (a release is versioned and
published once a day rather than deployed per change). `server-good`,
`cli-good`, `cli-approved` and `cli-released` go away. How the machines
change over is in the internal runbooks, not here.

## Phases

1. **Folders on marks.** `paths`, inputs, behind, the behind filter, pause and
   resume.
2. **Change events.** `oak mark follow` hears changes, coalesces them, checks
   out only the mark's folders at the exact commit, moves the mark on success
   and reports on failure. `--on`.
3. **Many marks per follower.** `--match` and lists, one long-poll, `--jobs`,
   per-mark cursors.
4. **Grants v2 and move-before-activate.**
5. **Starting from good.** `oak start` picks its base from the marks covering
   the task's folders.
6. **oak/oak moves over.** `server-prod` with folders, change events, then
   `server-good` retired.

## Open questions

- **Declaring thousands of marks.** A script calling `oak mark create` works.
  Is a bulk form worth it (`oak mark create --each services/`, one ordinary
  mark per child folder)?
- **Dependencies by folder** are simple but easy to get wrong in a big repo. A
  script could later report the folders a build actually read, and Oak warn
  when the mark doesn't list them.
- **Flaky tests.** Retrying before giving up is the script's business. A
  failure leaves the mark where it was, and the next change tries again.
- **A follower that's down** misses nothing: its cursor is behind, so the next
  request answers at once with the newest head.
