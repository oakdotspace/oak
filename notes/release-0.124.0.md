# Oak 0.124.0

Oak 0.124.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
It adds `oak bridge`, which keeps an Oak repository and a git repository in
step, makes `oak import` handle very large histories, and turns mark reports
into mark logs. `oak start` now always works in a new worktree.

Object hashes are unchanged and there's no SQLite migration. Some commands and
one JSON surface changed; they are listed under "Changed and removed".

Released source: oak/oak main after the version bump. The previous release,
0.123.0, was built from oak/oak main `f61129c5`.

## Git bridge

`oak bridge` connects an Oak repository to a git repository. The design, and
what is still to come, is in `notes/git-bridge.md`.

- `oak bridge push [GIT_URL]` appends the commits of an Oak branch (main by
  default) to a branch of a git repository, one git commit per Oak commit with
  the same author, message and time, and pushes it. Commit ids match what
  `oak export` gives. Later runs send only what's new, and the state is kept in
  the git repository under `refs/oak/bridge`, so any full clone can carry on.
  It only moves the git branch forward: if the git branch has commits that
  didn't come from Oak, it stops and changes nothing.
- `oak bridge status` shows the link and how far it has been sent.
- `oak bridge lead git|oak|off --repo ORG/REPO` records which side makes main.
  While git leads, `oak bridge pull PATH --repo ORG/REPO` brings the commits
  the git repository has gained onto main. `oak merge` then asks for the
  branch's pull request to be merged on GitHub and reports "merge requested";
  the next `oak bridge branches` merges it, if GitHub's checks and branch rules
  allow. Setting the link takes an organization owner or admin.
- `oak bridge lead ... --hosted on` has a server that offers it keep the link
  in step itself.
- `oak bridge branches` sends every open Oak branch to the git repository as
  `oak/NAME`. On GitHub each branch gets a pull request titled and described
  from the branch description. Merging or closing on either side ends the
  branch on the other. GitHub sign-in is a token from `OAK_GITHUB_TOKEN`,
  `GITHUB_TOKEN` or `GH_TOKEN`, or a GitHub App (`OAK_GITHUB_APP_ID`,
  `OAK_GITHUB_APP_KEY`). The token reaches git through its environment and is
  never stored.
- Commits made on a pull request's git branch come back into the Oak branch
  as one Oak commit by the last git commit's author. When both sides changed
  the same file, or the git branch was rewritten, nothing is guessed: the run
  names the files and leaves both alone. `oak bridge branches --prefer-oak
  BRANCH` puts Oak's files on top of the git branch in that case.
- GitHub's "Update branch" is brought back into the Oak branch, and a pull
  request opened in git gets an Oak branch of the same name. Forks are
  skipped.

## Importing large histories

These came from importing the Linux kernel's history (about 1.5 million
commits).

- Octopus merges no longer stop an import. Oak keeps a merge's first two
  parents; commits reachable only through a later parent are left out, counted
  in the receipt (`octopus_only_commit_count`) and named in a warning. The
  merge's tree still holds their changes.
- Push bodies are zstd-compressed: blob uploads over 64 KB, and tree and commit
  publications once the server has shown it reads compressed bodies. Against
  an older server the CLI resends uncompressed and stops compressing for that
  server. `OAK_PUSH_COMPRESSION=off` turns it off.
- The next window's files upload while the current window publishes its trees
  and commits. `OAK_IMPORT_SERIAL_UPLOAD=1` turns that off.
- An import resumes by itself, up to five times with a growing wait, after a
  dropped connection, a server error or an unconfirmed window.
- The git-to-Oak commit map is kept when an import finishes and named in the
  receipt (`commit_map`).
- Old file versions that only history names are sent to be packed together on
  the server. Clone and pull fetch packed files as byte ranges, each range
  once.
- The import's scratch store drops each window's trees once the server holds
  them, so it stays a few GB instead of growing with the history.

## Mark logs

- Reports are now mark logs: what was done with a mark at a commit (checked,
  deployed, failed and why). `oak mark log MARK [COMMIT]` lists a mark's logs,
  shows one, or writes one (at the mark's commit by default).
- The list of moves that `oak mark log` used to show is now `oak mark moves`.
- `oak mark follow` passes its scripts `OAK_REPO_ID` and no longer sets
  `OAK_GRANT*` or the old `OAK_CI_*` names. Moves are no longer signed.

## Worktrees

- `oak start` always makes a worktree beside the checkout it runs in and starts
  the task there from latest main. The checkout you ran it from keeps its
  branch and files. `--dir DIR` picks the folder. The receipt lists
  `worktree` first, and its first recommended command is `cd` there.
- `oak start` and `oak worktree add` copy ignored `target/` and
  `node_modules/` folders as reflinks where the file system supports it
  (APFS, and Linux file systems with FICLONE). `--no-build-cache` turns it off.
- `oak finish` in a worktree removes it once everything is published, and
  recommends `cd` back to the home checkout. It keeps the worktree when the
  branch conflicts with main, or with `--keep-worktree`.
- `oak branch wait` for a branch that isn't current recommends `cd` into its
  worktree instead of `oak switch`.

## Clone and branch lists at scale

- A full clone takes `main`, the branch it starts on and the selected branch.
  Other branches arrive when you switch to them. Before, a clone fetched every
  open branch's history.
- `oak clone --path` on a long history fetches file lists only for commits
  that change the folder.
- `oak branch list --remote` lists the 1,000 most recently active branches by
  default. `--limit N` changes how many, `--after CURSOR` continues from the
  `next_cursor` in the JSON, and `--all` reads every page as before.

## Signed releases

- A release now has a signed manifest: its version, the commit it was built
  from and the SHA-256 of each binary. The signature is an OpenSSH signature
  made with a hardware security key. `oak upgrade` from this version on
  installs a release only when one of the keys built into the CLI signed its
  manifest and the binary matches it.
- Binaries are still minisigned, for the installers and for upgrading from
  older versions.

## Changed and removed

- `oak report` and `oak mark report` are removed; both point at `oak mark log`.
- `oak mark log` now lists logs, not moves. Scripts that read moves should use
  `oak mark moves`.
- `oak mark follow --report-name` is removed. `--no-grant` is accepted and
  ignored.
- `oak start --worktree` and `--clean` are still accepted but hidden: every
  start is a worktree.
- `oak clone` without `--path` clones the whole repository, whatever its size.
  It no longer picks a top-level-only checkout for large repositories, and
  `OAK_PATH_CHECKOUT_MIN_FILES` is gone. Use `oak clone --path DIR` and widen
  with `oak sparse add`.
- `oak branch list --remote` returns one page by default (see above).

## Fixes

- Tests that failed on unprivileged or busy machines (file mode bits that an
  unprivileged `chmod` can't set, and tight timing bounds) now pass there.
