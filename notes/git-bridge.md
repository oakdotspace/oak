# The git bridge

The bridge lets a git repository and an Oak repository hold the same history,
so a team can use Oak while the tools they already have keep reading git. It
is being built in phases. This page says what exists, how it works, and what
comes next.

## What exists: a one-way mirror

`oak bridge push` appends the commits of an Oak branch (`main` by default) to
a branch of a git repository and pushes it.

```bash
oak clone ORG/REPO            # a full clone, not --shallow
cd REPO
oak bridge push git@example.com:team/repo.git
oak bridge push               # later runs: only what is new
oak bridge status
```

- One git commit per Oak commit, with the same author, message and time.
  On `main` that is one git commit per merged branch, with the branch's
  description as its message.
- The first run needs the git repository (a URL or a path) and remembers it
  in `.oak/bridge/link.json`. The git branch must be empty, one the bridge
  wrote, or the history the Oak repository was imported from (see "Taking up
  an existing git repository").
- A run with nothing new changes nothing, so it can run after every merge or
  on a schedule.
- It needs a full clone, because the first run reads every commit's files.

### How it works

- **One conversion.** The bridge writes commits through the same function
  `oak export` uses (`export::write_commit`). The same Oak commit on the same
  git parent is the same git commit whoever runs the bridge, and a mirror has
  exactly the commit ids `oak export --branch main` gives. Tests hold it to
  that.
- **Changes, not trees.** A new commit is written to `git fast-import` as its
  parent's git commit plus the files that changed. The bridge never needs the
  git id of a file it didn't change, so there is no map of files or trees
  anywhere.
- **A cache, not a second store.** A bare git repository is kept in
  `.oak/bridge/git`. With a remote it is fetched without file contents where
  the remote allows that. It can be deleted at any time; the next run fetches
  what it needs.
- **State travels with the mirror.** The git repository holds a ref of its
  own, `refs/oak/bridge`, with two things: `cursor.json` (the last Oak commit
  mirrored and its git commit) and `map/`, the git-to-Oak commit map as fixed
  width records (git id, then Oak hash) in files of 16,384 commits. Only the
  last file changes on a sync. The ref is one parentless commit, replaced on
  each push, so it doesn't grow a history. Forges list branches and tags, so
  the ref stays out of the way.
- **Forward only.** The bridge never rewrites the git branch. It stops, and
  changes nothing, when the git branch holds commits that didn't come from
  Oak, or when the Oak branch's history no longer contains the last commit
  that was mirrored.
- **A stopped run repairs itself.** If a run stops after writing the branch
  and before writing the state, the next run finds its own commits on the
  branch, pairs them with the Oak commits they came from, and records them.
- **A check on every run.** After writing, the bridge compares the files of
  the Oak head with the files of its git commit (paths and modes) and refuses
  to push if they differ. `--verify` goes further: it reads every file at the
  head, computes the id git would give its bytes, and compares that with the
  id in git's tree. It needs none of git's file contents, so it works in the
  cache as it is.

### Taking up an existing git repository

A team that imports its git repository into Oak wants the bridge to carry on
in that same repository, without rewriting it. Oak doesn't keep everything a
git commit holds (a separate committer, a time zone, a signature, a third
parent), so writing an imported commit back out can give a different id. The
bridge therefore never writes imported history again. On the first run
against a git branch that has history and no bridge state, it pairs the two
histories instead:

- the git tip must be a commit on the Oak branch's first-parent line, found
  by its time and message;
- from there back, the two histories must have the same shape, commit for
  commit, with the same times and messages;
- the files at the tip must be the same paths with the same modes.

If all of that holds, every pair goes in the map (`commits_adopted` in the
receipt), the git commits stay exactly as they are, and Oak's newer commits go
on top. If any of it fails, the bridge stops with "the git branch holds
commits that didn't come from this Oak branch".

A repository with paths Oak can't track isn't taken up yet, because the files
at the tip then differ.

### Path rules

The bridge mirrors what the clone it runs in holds. A clone made by an
account that can't read some folders is a view: it holds commits over trees
with those folders left out, and that is all the bridge can write to git. So
the account the bridge runs as decides what the git repository contains, and
no separate rule needs to be kept in step.

Two things follow:

- A commit that only touched folders the clone can't read has the same files
  as its parent. The bridge writes no git commit for it and maps it to its
  parent's, so the git history doesn't show that anything happened.
  (`commits_unchanged` in the receipt.)
- If a path rule changes what the account may read, the clone's history is a
  different view, and the bridge stops with "the history no longer contains
  the last commit that was mirrored". Git can't take back what it was given,
  so what happens next is a person's decision: start a new mirror, or stop.

### Measured

On oak/oak's `main` (779 commits, 2026-11-22), from a fresh full clone on an
M-series Mac: first run 10.5 s, a run with nothing new under a second, and the
head commit id equal to `oak export --branch main`. The cache was 101 MB.

### Limits

- One Oak branch to one git branch. Other branches aren't mirrored yet.
- A file larger than the git host allows fails the push, with git's message.
- The commit map is read into memory on each run (52 bytes a commit on disk).
  That is fine into the low millions of commits and wants an index beyond.

## What exists: following a git repository

The other direction, for a team that still merges in git. The repository is
imported with `oak import`, an organization owner or admin says git leads
`main`, and new git commits are brought in as they land:

```bash
git clone --mirror git@example.com:team/repo.git repo.git
oak import repo.git --repo ORG/REPO
oak bridge lead git --repo ORG/REPO --git git@example.com:team/repo.git

git -C repo.git fetch
oak bridge pull repo.git --repo ORG/REPO
```

- **`oak bridge pull` is the import, carried on.** It reads the git history,
  skips what the commit map says is already published, converts the rest one
  commit at a time and publishes it onto `main` in the import's windows. The
  commits are the ones a fresh import of the longer history would make. The
  map is the file the import keeps when it finishes; each run picks it up and
  leaves it again.
- **The link is one row on the server**: the git URL, the git branch, and
  which side leads. `oak bridge lead` shows and sets it.
- **While git leads, only the bridge writes `main`.** A push that advances
  `main` is accepted from an organization owner or admin, with the same proof
  an import's later windows give (the pushed commits lead from the current
  head). Merges, uploads and reverts are refused with a message that says
  changes land in git. So `main` can't diverge: one side writes it first.
- **While Oak leads, the link is a record.** Merges work, git's commits are
  refused as before, and `oak bridge push` sends `main` out. Because push
  takes up the history Oak was imported from, it can write to the same git
  repository the import came from.
- **`oak merge` while git leads** is a request. The merge endpoint records
  it (the branch and the head asked for) and answers with a typed 409,
  `merge_requested_in_git`, which the CLI reports as "merge requested" and
  exit 0. `oak bridge branches` reads the pending requests, squash-merges
  each branch's pull request on GitHub at the git commit that head was sent
  as, and writes back what happened. Git's checks and branch rules decide;
  a refusal is stored with GitHub's reason and shown on the next request.
  A request for a head the branch has moved past is answered as failed, so
  nothing is merged that wasn't asked for.
- **Switching leader** is a person's call, to be made when both sides are at
  the same commit. The server doesn't check that yet.

Limits of this step:

- Two maps. `oak bridge pull` keeps the import's text map beside its scratch
  directory, on the machine that runs it; `oak bridge push` keeps its map in
  the git repository. One map, kept in one place, comes with the hosted
  runner.
- While git leads, everything on `main` comes from git. Folders that exist
  only in Oak (hidden from the git side by a path rule) aren't supported in
  this mode yet: a commit from git would not carry them.
- Branches and pull requests aren't linked. A branch pushed to Oak stays in
  Oak.

## What exists: branches as pull requests

`oak bridge branches`, run in the checkout `oak bridge push` uses, sends every
open Oak branch to the git repository as `oak/<name>`, and on GitHub opens a
pull request for it.

- **Tip to tip.** A branch is sent as the files at its head. Each run writes
  one git commit: the branch's changes against the `main` commit it forks
  from. Its parents are that commit's git commit and the git branch's previous
  tip. So the git branch only moves forward, a merge of `main` into the Oak
  branch needs no special handling, and the pull request's diff is the
  branch's own changes.
- **State.** `refs/oak/bridge` gains `branches.json`: for each linked branch,
  the Oak head that was sent, the git commit it was sent as, the pull request
  number and the description last sent.
- **Pull requests** need a GitHub repository and a token: `OAK_GITHUB_TOKEN`
  (or `GITHUB_TOKEN`, `GH_TOKEN`, which is what a GitHub Action has), or a
  GitHub App through `OAK_GITHUB_APP_ID` and `OAK_GITHUB_APP_KEY`. For an app
  the CLI signs a short-lived token with the app's key and exchanges it for
  an installation token for the repository, which also authenticates git over
  HTTPS. The token is passed to git in its environment, never on a command
  line, and is never written down.
- **Ending a branch on either side ends it on the other.** A pull request
  merged or closed on GitHub closes its Oak branch. An Oak branch merged or
  closed closes its pull request, with a comment, and removes its git branch.
- **Commits made in git come back.** When `oak/<name>` moved without the
  bridge (someone pushed to the pull request), the files those commits
  changed are written over the Oak branch's head in a throwaway checkout and
  published as one Oak commit carrying the last git commit's author (Oak
  shows the account the bridge pushes with). The git branch
  is not touched: its tip and the new Oak head are recorded as a pair.
- **Both sides moved.** If they changed different files, git's commits come
  in and then Oak's head goes out on top of git's tip. If they changed the
  same file, nothing is guessed: both are left as they are and the run names
  the files. The same goes for a git branch that was rewritten (a force
  push). `--prefer-oak <name>` is the way out: Oak's files go on top of
  whatever the git branch holds, and git's commits stay as history.
- **`main` merged into the git branch** (GitHub's "Update branch"). Those
  commits hold `main`'s changes as well as the branch's own, so they aren't
  applied as a diff. The bridge merges `main` into the Oak branch (`oak pull`
  in a throwaway clone seeded from its own store), then makes the branch's
  files the git tip's: what the tip holds beyond `main` is written, and a file
  the Oak branch changed that the tip no longer does goes back to `main`'s.
  This needs Oak's `main` to be at the commit git merged and the Oak branch
  not to have moved too; otherwise the branch waits, with the reason.
- **Pull requests opened in git.** An open pull request into the linked
  branch whose head isn't `oak/...` gets an Oak branch of the same name: a
  branch from `main`'s head holding the pull request's own changes, described
  by its title and body, by the author of its last commit. The link records
  the git branch, so later runs sync that branch both ways like any other,
  but the bridge never retitles the pull request or deletes the branch,
  which are its author's. A pull request based on an older `main` is taken
  only if `main` hasn't since changed the files it changes. Forks are skipped.
- **A started branch waits.** A branch with no changes against `main` yet
  isn't sent, so starting one doesn't open an empty pull request.
- **Lost records.** If the bridge has no record of a git branch `oak/<name>`
  (its state was lost), it compares the branch's files with the Oak branch's,
  content included. The same files means the branch is taken up as it is and
  its pull request found again. Different files means it is left alone, and
  `--prefer-oak` puts Oak's version on top.
- **The map follows git.** When git's branch is ahead of the last sync and
  Oak has the same commits (they came in through `oak bridge pull`), the
  bridge pairs them the way it takes up an imported history. When git is
  ahead of Oak, it pairs up to Oak's head and writes nothing to `main`.

Tried against a GitHub repository on 2026-11-22: an imported repository was
taken up, the state ref was accepted under `refs/oak/bridge`, and an Oak
branch arrived as a pull request with its one changed file.

## What exists: hosted links

Everything above is commands someone has to run. A link can instead be
marked hosted (`oak bridge lead ... --hosted on`), and the server then runs
them itself.

- **The CLI does the work.** For each hosted link, when a run is due, the
  server hands it to a worker, which starts `oak bridge push`, `oak bridge
  pull` (when git leads) and `oak bridge branches` in a working folder of the
  link's own. There is one implementation of the bridge, and hosting adds
  only "when" and "where". When git leads and Oak's `main` is empty, the
  first run starts with the pull, which is the import.
- **The worker is a process of its own,** with a user and limits of its own
  and none of the server's secrets, because it runs git on repositories
  anyone may have written. It asks the server for work over HTTP, reports
  that a run is still going, and reports how it ended.
- **It acts as a person, in one repository.** A run uses an API key made for
  it, for the owner or admin who connected the repository, which reaches that
  repository only, expires, and is deleted when the run ends. The key is also
  what names the run: deleting it (disconnecting, changing the link) stops
  the run.
- **Only repositories the person administers on GitHub.** The GitHub App can
  reach every repository it is installed on, whoever installed it. So the
  server asks GitHub, through the app, whether the person's linked GitHub
  account (by its id) is an admin of that repository, when it is connected
  and before every run. The GitHub token a run gets is limited to that one
  repository. Both sides have to be public or both private.
- **A run is due** when one was asked for (a GitHub webhook, a branch that
  changed in Oak, a merge requested in Oak, "Sync now") or the last one is
  older than an interval. Several links run at once; one link runs once.
- **The webhook is only a nudge.** `POST /api/github/webhook` checks GitHub's
  signature and, if the delivery names a repository a hosted link points at,
  asks for a run. What the run does comes from reading git and GitHub.
- **The lead changes only in step.** Which side leads a hosted link can be
  changed only when its last run was clean and none is waiting.
- **State.** The link's row records when the last run was, whether it
  worked, and each step's receipt or error. The working folder is a cache.
- **Not where a path rule hides a folder.** A hosted run acts as an owner or
  admin, who reads every folder, so it would send a hidden folder to git.
  Hosting is refused for a repository with a path rule that keeps a folder
  from some readers, and a link that was hosted before such a rule existed
  stops running and says why. There, someone runs the bridge themselves as an
  account that reads only what git should hold.

Two pieces of the CLI exist for this. `oak bridge pull --git URL` keeps its
own mirror (clone, then fetch), and `--map-from CHECKOUT` rebuilds the pull's
commit map from the pairs `oak bridge push` keeps in the git repository, so a
machine that didn't do the import can carry it on. And `oak bridge push` no
longer fails when the git branch is only ahead of Oak: it records the pairing
and reports `git_ahead`.

## What comes next

The aim is a two-way bridge with a forge such as GitHub, so that adopting Oak
is a trial and not a migration. The design rests on three rules.

1. **Every ref has one leader.** During a trial the git side leads `main`:
   `oak merge` on a linked branch merges its pull request on the forge, and
   Oak's `main` follows. Later the team switches so Oak leads, and can then
   detach. Because only one side writes `main` first, `main` can't diverge.
2. **Main maps commit for commit; branches map tip to tip.** A linked branch
   is synced as "the files at its head", one commit per sync on the following
   side. Rebases and force pushes in git, and Oak's message-less checkpoints,
   never have to line up.
3. **The bridge reads one view,** as above.

Phases:

1. Done: shared conversion, the one-way mirror, taking up an imported git
   repository, the link with its leader, and `main` following git.
2. Two-way with a forge while git leads `main`. Done: Oak branches as git
   branches and pull requests, GitHub App sign-in, commits made on a pull
   request's git branch coming back into the Oak branch (`main` merged in
   git included), pull requests opened in git becoming Oak branches, and
   `oak merge` merging the pull request, hosted links with a page in repo
   Settings. Still to build: pull requests from forks, and a service account
   as a hosted run's identity, which would let a repository with path rules
   be hosted.
3. Oak leads `main`, and detach.
4. By demand: other forges, large files through LFS pointers, keeping raw git
   commit headers so `oak export` reproduces every original git id after a
   detach, and serving git from Oak with stock `git upload-pack` over the
   bridge's cache.

How it is tested: end-to-end tests drive the real CLI against a real server
and real git, with a stand-in for GitHub's pull request API. One of them runs
the bridge as someone outside the group that owns a folder and then searches
every object of the git repository, the bridge's own state included, for the
folder's names, contents, change descriptions and branch names. Another makes
many commits of many shapes from a seed and ends with a byte-for-byte
comparison of a git checkout and the Oak working tree.

Known gaps:

- Taking up a git repository that has paths Oak can't track, or submodules
  whose folders Oak left out.
