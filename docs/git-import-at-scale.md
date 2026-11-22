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

## The full upload (2026-11-22)

The same Linux clone (HEAD `8dac6df`, 19 Nov 2026), imported into a new
repository on the hosted server with `oak import`, from the Mac Studio over a
home uplink (about 115 Mbit/s measured during the run). The CLI was built from
`main` plus the fixes below. Results so far; the run is still going.

### What broke

**Octopus merges stopped the import at 18,595 commits.** Oak keeps a merge's
first two parents, but the windows were cut by walking every git parent. A
commit reachable only through an octopus merge's third or later parent went
into a window whose tip, in Oak's history, no longer descends from it. The
server's bootstrap rule requires each window's tip to descend from every
commit in it, and refused the window with a 403. The first such merge in
Linux is in early 2006.

The ordering now walks the same two parents the conversion keeps. Commits that
only a dropped parent leads to are left out and counted
(`octopus_only_commit_count`, plus a warning). In Linux that is 33,152 of
1,507,461 commits (2.2%), so 1,474,309 are imported. The merges' trees still
hold everything those commits changed, but their authorship and messages are
not in the Oak history. Keeping them would mean splitting each octopus merge
into a chain of two-parent merges, which adds commits git never had. That's an
open decision.

### Where the time goes

Per window of about 1,000 commits (early 2006 history, about 3,500 new blobs
and 5,000 new trees):

| Phase | Time | Share |
|---|---|---|
| Converting git objects (overlapped with upload) | 0.4–0.6 s | – |
| Blob upload (about 27 requests of 128 blobs) | about 20 s | about 70% |
| Tree upload (one request) | 4–6 s | about 20% |
| Commit publication (one request) | 1.6–2.5 s | about 7% |

That's 34 commits a second, about 12 hours for the whole history.
Conversion is not the bottleneck: the git side runs ahead of the uploads the
whole time.

**Blob batches are bound by the uplink, and most of what crosses it is
overhead.** A push sends small files inline, as JSON arrays of numbers, and
the body isn't compressed. On a random sample of 639 kernel files (12.6 MB),
the JSON was 41 MB (3.26 bytes per content byte). zstd level 3 brings that
JSON down to 3.4 MB (0.27 bytes per content byte), about 12x smaller.
Raising blob requests in flight from 3 to 8 didn't help (168 vs 176 blobs a
second), and each request got slower as more ran at once. The server spent
about 0.6–0.9 s on each 128-blob request, while the client saw 1.6–2 s at 3
in flight and up to 8 s at 8.

**The server side isn't the limit.** The same import against a local server
on the Studio (same build, local disk for content, compressed bodies) ran at
183 commits a second: 60,426 commits and 4.9 GB of content in 5m 30s, about
5x the hosted rate. So the hosted rate is set by the uplink and per-request
latency, not by server work. During that run the local server's resident
memory held between 1.7 and 2.5 GB from 10k commits on, rising and falling
rather than growing: a working set (request bodies being parsed, bounded
caches), not a leak. On a small server that working set is worth knowing
about.

### What changed

- **Compressed push bodies.** The server decodes `Content-Encoding: zstd` on
  the push routes, applying the push size limit to the decoded body. The CLI
  compresses blob preload bodies over 64 KB. A server that doesn't know
  about this refuses the body as invalid JSON, and the CLI resends that
  request uncompressed and stops compressing for that server (checked
  against the production server before it had the change).
  `OAK_PUSH_COMPRESSION=off` turns it off. This needs a server deploy to help.
- **Uploads overlap publication.** While a window publishes its trees and
  commits, the next window's blobs go up at the same time. On the live run
  this took the rate from 34.1 to 41.4 commits a second (+21%).
  `OAK_IMPORT_SERIAL_UPLOAD=1` turns it off.
- **The commit map is kept.** A finished import leaves its git-to-Oak commit
  map (one `GIT_OID OAK_HASH` line per commit) beside the scratch directory,
  and names it in the receipt (`commit_map`).

### Checking the result

The kernel has 13 pairs of paths that differ only in case, so checkouts for
checking go on a case-sensitive volume (a sparse APFS image on macOS). While
the import runs, a shallow clone gets whatever window tip `main` is at. That
tip goes through the commit map to its git commit, and every path, mode
(including executables and symlinks) and git blob id is compared with
`git ls-tree -r`.

| Sample | Git commit | Entries | Result |
|---|---|---|---|
| 1 | `3f02d07` (Jan 2006) | 19,211 | identical |
| 2 | `8cf60e0` (Jun 2006) | 19,813 | identical |
| 3 | `19fd4bb` (Nov 2007) | 23,082 | identical |
| 4 | `f2fde3a` (May 2012) | 38,937 | identical |

Commit metadata spot checks (`oak log --remote --json` against `git log`)
match on author, subject and parents (mapped through the commit map). The
timestamp Oak keeps is git's committer date; the author date isn't carried.
`files_changed` reads 0 for imported commits in that output, which is worth
a look.

`oak export --tree-only --at HASH` would check any commit, but it only reads
commits already in the local store, so a shallow clone can't use it for older
history. A server-side "tree at commit" listing, or `--at` fetching what it
needs, would make history spot checks cheap.

### After the deploy

With compressed blob bodies live, a 128-blob request went from 4–8 s to
about 0.9 s, and the import from about 38 to 56–66 commits a second. Trees
became the largest phase: 6–9 s per window for about 5,000 trees, against
about 4 s of blob upload. Publication bodies (trees and commits) are now
compressed too, but only once a blob request has shown that the server reads
compressed bodies, since a publication is never resent automatically.

Two server restarts during the run each stopped the import. The first cut
off a tree request in flight. After the second, the first tree request took
more than the CLI's 60 s reply wait, and the retry took 31 s against about
6 s once warm, so a cold server is much slower to store trees. The import
now resumes by itself (up to five times, with a growing wait) when a
window's outcome is unconfirmed or the server fails transiently. The resume
reads where `main` is and settles the window that was in flight.

**The scratch store kept every tree.** Uploaded blobs were dropped after
each window, but trees weren't. A quarter of the way through Linux the
scratch store was 7.5 GB, 6.5 GB of it trees, on course for about 30 GB, and
it nearly filled the disk. Trees are now dropped once the server holds them
(the converter remembers converted git trees in memory and never reads them
back), and a resumed import clears old trees and vacuums the store. The same
scratch store went from 7.5 GB to 1.7 GB, most of it the commits table.

### Rough edges noticed along the way

- **No way to see why a publication was refused.** The 403 above was reported
  as "rejected with HTTP 403; the response body was omitted". Finding the
  cause took a rebuilt CLI that printed the server's message. A refusal's
  message, when it's the server's own error text, is worth showing.
- **Ctrl-C doesn't stop an import mid-window.** SIGINT left it running.
  SIGTERM stopped it, and the resume was clean.
- **Resuming re-checks a whole window's blobs.** 28,891 blobs took 18 s to
  check before 640 of them were sent.
- **Shallow clones download slowly here:** 19,211 files (218 MB) took 48–86 s, and 38,937 files (446 MB) took 150 s, about 3 MB/s.
- **Client memory** sits at about 2.7–3.2 GB RSS, mostly the converter's
  object caches.
- **Each window waits 0.4–6 s between the head check and publishing its
  commits.** The repo GET is timed and fast; the branch GET beside it isn't
  timed, and is the likely cost. Over 1,500 windows this adds up to about an
  hour.

### Next steps, roughly by payoff

1. Deploy the compressed push bodies. Expected to cut blob upload time
   several-fold when the uplink is the limit.
2. Compress tree and commit publication bodies too. Trees are now the next
   largest phase, and their JSON repeats hex hashes and names. This goes
   through the publication-attempt journal, so it needs more care than the
   blob requests.
3. Larger windows (fewer fixed per-window round trips), now that the window
   rule handles octopus merges.
4. Decide on octopus merges: drop (as now) or synthesize two-parent chains.
