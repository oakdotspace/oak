# Importing large git repositories

Notes from importing the Linux kernel's git history (2026-11-19), what got in
the way, what this branch changes, and where the remaining time goes on the
git side.

## The test

A local clone of the Linux kernel, imported with the CLI and published to a
new repository.

| | |
|---|---|
| Commits | 1,507,461 (2,734 with three or more parents) |
| Git objects | 7.28M trees, 3.25M blobs, 951 tags |
| Raw blob content | 141 GB (about 37 GB zstd level 3, sampled) |
| Git pack on disk | 6.5 GB |
| Machine | Mac Studio, 36 GB RAM |

Path one, `oak init --import-git` then `oak push --repo ORG/REPO`:

| Phase | Result |
|---|---|
| `oak init --import-git` | Finished: 44m 49s wall (19m user, 16m sys), 4.8 GB peak RAM |
| Local Oak store | 67 GB (`.oak/oak.db`), about 10x git's pack |
| `oak push` | Still planning after 30 min at 4.4 GB RAM; stopped by hand. From the code, it would have been refused at admission (below) |

## Rough edges

1. **A large import can't be published at all.** An imported history goes up
   as one push operation, which is capped at 100k commits, 100k trees, 250k
   blobs and 25 GB of declared content. Linux exceeds every one of those, by
   15x to 70x. The server already accepts a series of pushes to `main` during
   a bootstrap, but nothing in the CLI used that. Turning on the staged push
   protocol for first pushes raises some of these limits (250k blobs) but
   keeps a single operation's commit, tree and byte caps, so a history this
   size still needs to go up in pieces.
2. **The push does all its planning before saying no.** It walks every
   commit and tree of the history into memory, which took over 30 minutes and
   4.4 GB here, before the cap check that refuses it. The totals that decide
   the refusal can be counted far more cheaply.
3. **The local copy is 10x git's size.** Every unique file version is stored
   as its own zstd row, with no deltas, plus every tree. 67 GB for a 6.5 GB
   pack, which won't fit on many laptops.
4. **The import is slow and mostly single-threaded.** 45 minutes, with 16
   minutes of system time, much of it writing that 67 GB.
5. **No progress without a terminal.** `oak init --import-git --json` prints
   nothing for the whole 45 minutes, because the progress bar only draws on a
   TTY. An agent can't tell a slow import from a hung one.
6. **`oak push --plan` needs a linked repository.** So there's no dry run for
   the first push, which is exactly the push that's risky for an import.
7. **Files git never checked out read as deleted.** `oak init --import-git`
   leaves the checkout as it is, which is right for uncommitted git work. But
   in a `git clone --no-checkout` (or the folders a sparse checkout leaves
   out), every file of the tip showed in `oak status` as deleted, and the next
   `oak commit` would have deleted them all.
8. **An interrupted import starts over.** Both the conversion and the push
   keep their progress in memory.
9. Octopus merges keep their first two parents (2,734 commits in Linux). This
   is documented and reported in the import's output, and only noted here.

## What this branch changes

### Files git never checked out (7)

`oak init --import-git` now writes the files of the imported tip that git
itself never put on disk:

- with no git index at all (`git clone --no-checkout`), every missing file;
- otherwise, only index entries marked skip-worktree (sparse checkout).

A file the user deleted (`rm`, still in the index) or removed with `git rm`
(gone from the index) stays deleted, and nothing that exists on disk is
touched. The JSON receipt reports `git_import.checked_out_file_count`.
Regression tests in `cli/tests/it/git_interop.rs` cover a no-checkout clone
(with an executable, a symlink and nested paths), a sparse checkout with user
deletions and edits, and a full checkout that writes nothing.

### `oak import`: git straight to the server (1, 3, 5, 8)

```bash
oak import ~/src/linux --repo acme/linux
```

It reads the git history directly and publishes it in windows, without a
local Oak copy:

1. Order the history so it can be cut into windows. Commits are grouped by
   the first-parent commit of `HEAD` at which they first become reachable
   (that commit's merged-in side history, then the commit itself). A prefix
   that ends at a group boundary is exactly the ancestry of that first-parent
   commit, so each window's last commit descends from everything before it.
   This is what the server's bootstrap rule asks of each push to `main`.
2. Convert whole groups into a small scratch Oak store until the window
   reaches about 1,000 commits, 1 GB of new file content or 50k new trees.
   The converter records exactly which blobs and trees are new, so nothing
   walks the window's trees again.
3. Upload the new blobs (concurrent requests that move no head), then the new
   trees (object-only requests), then publish the window's commits onto
   `main`, guarded by the head it extends.
4. Drop the uploaded file content from the scratch store, and record the
   window's git-to-Oak commit map.

Disk use stays around one window. Progress is one line per window on stderr,
and `--json` prints one receipt at the end. If the import stops, running the
same command again resumes from the server's `main`: a window that was sent
but not recorded is recognized by its tip, and the first window after a
resume asks the server which blobs it already holds. A repository with any
branch history of its own is refused up front.

Tests in `server/crates/cli-tests/tests/it/git_import_windows.rs` publish a
branchy history (two merged side branches, an executable, a deletion, an
11 MB file that travels as chunks) in windows of four commits. They check
that clone plus `oak export` gives back the same git commit ids, that an
import stopped after two windows resumes and finishes with the same result,
and that a repository with its own history is refused.

No server change is needed. The CLI uses the bootstrap continuation rule the
server already has: pushes to `main` that extend it, while no other branch has
a head.

Not done yet: a full Linux upload. It was stopped while converting its first
window, so that the server-side work on blob uploads can land first. The git
side has been measured end to end with `--dry-run` (below).

## Speedups and measurements

All on the Mac Studio above, with the same Linux clone. `oak import --dry-run`
runs the whole git side (ordering, conversion, scratch store) without
contacting the server, and reports the time each phase took.

| Run | Commits | Wall time | Peak RAM |
|---|---|---|---|
| `oak init --import-git` (before) | 1,507,461 | 44m 49s | 4.8 GB |
| `oak import --dry-run` (after) | 1,507,461 | 25m 47s | 6.2 GB RSS, 3.1 GB footprint |

The dry run converted 3,243,629 blobs (141 GB) and 7,276,077 trees in 1,194
windows. Ordering the history took 5.6 s of that. The scratch store never held
more than a few windows, against 67 GB for the local copy before.

On the first 30k commits, the serial path (`OAK_IMPORT_SERIAL=1`) took 21.6 s
to convert and the parallel path took 13.4 s.

What changed, and what each step bought:

1. **No local copy** (`oak import`). The local import wrote 67 GB. The import
   now writes one window at a time into a scratch store and drops each one
   once the server has it.
2. **Blobs converted on every core.** Before a window's trees are built, the
   converter collects every blob it hasn't stored yet and reads, hashes and
   compresses them in parallel, with one `gix` handle per worker, in batches
   of up to 256 MB. Building the trees afterwards finds every blob already
   stored. `oak init --import-git` uses the same prefetch, 1,000 commits at a
   time.
3. **Scratch writes cut down.** A profile of the first version showed SQLite
   writes taking 56% of conversion time: raw blob rows, written to the WAL and
   checkpointed again, with an fsync per commit. Scratch rows are now
   compressed (on the worker threads), and the scratch connection skips
   fsync. A crash can only cost a re-conversion.
4. **Larger object cache** (256 MB on the converting handle, 32 MB per
   worker). Trees are read twice, once to prefetch their blobs and once to
   build them, and Linux's delta chains share bases.
5. **Commit-graph.** Ordering reads parents from git's commit-graph file when
   there is one. Without one it still only took 5.6 s for 1.5M commits, so
   this matters less than expected.
6. **Conversion overlaps upload.** The converter runs on its own thread, up to
   two windows ahead of the uploader. With a real server, total time tends
   towards the larger of conversion and upload instead of their sum.

What's left on the git side is the single-threaded tree walk (building and
storing about 7.3M trees), plus the remaining scratch writes and deletes. The
system time, 649 s of the run, is mostly those writes. Next steps if this needs
to go faster: skip the second hash and the zstd pass that storing each tree
does, and build independent subtrees in parallel.

On the server side, uploading 3.25M blobs remains the larger cost. At up to
128 blobs per request, that's about 25k upload requests, plus 1,194 window
publications. Server work on blob storage is in progress separately.

## Other fixes

- **`oak push` refuses an oversized bootstrap before planning.** When the
  server's `main` is empty and local `main` holds more commits than one
  operation can carry, push stops straight away and points to `oak import`.
  Before, it planned for over 30 minutes and then refused.
- **`oak push --plan --json --repo ORG/REPO`** plans a repository's first
  push. For a bootstrap, it reports the commit count and sets
  `publication_blocked` (`bootstrap_too_large`) when the push would be
  refused. Nothing is linked or created.
- **`oak init --import-git` prints progress without a terminal**: a line
  every 10 seconds.

## Still open

- A full Linux run of `oak import` against the server, once the blob upload
  work has landed.
