# Benchmarks

Figures from 2026-12-24, with Oak 0.140.0 on the command line and on oak.space. Oak is compared with git 2.54.0, jj 0.47.1, Sapling 0.2.20261103 and Mercurial 7.2.4 on the same machine, and with github.com over the same connection. Rows where Oak is behind are left in.

Times are medians in milliseconds unless marked. A ratio is Oak ÷ the other tool, so below 1 means Oak took less time.

## How we measured

- **Machine:** Mac Studio, Apple M5 Max, 18 cores, 36 GB, APFS, macOS 27.2. Release builds of the CLI and server.
- **Repositories:** ripgrep (231 files), rust-lang/rust (65k files), 1M generated files, and random binary files.
- **git:** plain, and "tuned" with `core.fsmonitor`, `core.untrackedCache` and `feature.manyFiles` where marked.
- **Local CLI:** the tools take turns, so all of them see the same machine load. 2–9 runs a row, and one for importing 1M files. Other work was running on the machine at times.
- **Hosting:** the real CLIs against oak.space and github.com over Wi-Fi, taking turns. 3–7 runs a row, and one for the first push of 65k files. Treat gaps under about 20% as ties.
- **Server at scale:** a local release server with its own Postgres and its files on disk, so network and object storage time are missing.

## Local CLI

### 65k files (rust-lang/rust)

| | git | git tuned | Oak | Oak ÷ git |
|---|---|---|---|---|
| status, clean | 224 | 21 | 60 | 0.27 |
| status, 1 change | 226 | 21 | 58 | 0.26 |
| diff, clean | 56 | 14 | 57 | 1.02 |
| diff, 10,000 changes | 2,004 | 1,968 | 226 | 0.11 |
| commit 1 file | 343 | 220 | 94 | 0.27 |
| commit 1,000 files | 1,115 | 1,026 | 209 | 0.19 |
| switch, 1,000 files differ | 527 | 479 | 362 | 0.69 |
| restore 1 file | 206 | 149 | 175 | 0.85 |
| restore 1,000 files | 502 | 441 | 341 | 0.68 |
| restore 10,000 files | 1,650 | 1,886 | 1,231 | 0.75 |
| log -n 100 | 20 | 24 | 14 | 0.70 |
| log of one file | 19 | 21 | 19 | 1.00 |
| blame | 26 | 33 | 9 | 0.35 |

### 65k files, other tools

Six checkouts taking turns. Together they hold more files than macOS keeps in its cache, so reading times are higher than above for every tool.

| | git | git tuned | jj | Sapling | Mercurial | Oak |
|---|---|---|---|---|---|---|
| import | 25.8 s | | 10.5 s | 31.6 s | 16.1 s | 1.2 s |
| status, clean | 160 | 28 | 97 | 664 | 417 | 99 |
| diff, clean | 59 | 26 | 108 | 665 | 268 | 97 |
| diff, 10,000 changes | 3,290 | 3,288 | 3,266 | 4,765 | 3,786 | 367 |
| commit 1 file | 247 | 163 | 162 | 1,384 | 571 | 116 |
| commit 1,000 files | 1,379 | 1,128 | 563 | 2,463 | 1,288 | 318 |
| switch, 1,000 files differ | 778 | 644 | 565 | 1,273 | 816 | 377 |
| restore 1,000 files | 583 | 635 | 764 | 1,138 | 835 | 377 |
| log -n 100 | 14 | 16 | 99 | 105 | 94 | 12 |
| blame | 20 | 47 | 99 | 117 | 103 | 9 |
| first status after copying the checkout | 9.6 s | 9.5 s | 277 | 1,344 | 855 | 859 |
| store size | 83 MB | 85 MB | 178 MB | 149 MB | 101 MB | 133 MB |

### 231 files (ripgrep)

| | git | git tuned | jj | Sapling | Mercurial | Oak |
|---|---|---|---|---|---|---|
| import | 160 | | 172 | 426 | 253 | 26 |
| status, clean | 10 | 12 | 10 | 25 | 92 | 9 |
| commit 1 file | 23 | 26 | 68 | 155 | 106 | 11 |
| switch, 113 files differ | 29 | 41 | 55 | 149 | 128 | 28 |
| store size | 5 MB | 7 MB | 11 MB | 8 MB | 1 MB | 7 MB |

### Eight agents at once

Each makes its own worktree, edits three files, checks status and commits. Time until the last one is done.

| | git | jj | Oak |
|---|---|---|---|
| 231 files | 226 | 1,112 | 249 |
| 65k files | 43.3 s | 43.9 s | 10.8 s |
| removing the eight worktrees, 65k files | 23.3 s | 25.6 s | 278 |

### 5,000 imported commits

| | git | jj | Oak |
|---|---|---|---|
| import from git | | 602 | 851 |
| log of one file | 15 | 22 | 74 |
| blame, busy file | 87 | 240 | 73 |
| log -n 100 | 9 | 12 | 6 |
| store size | 20 MB | 20 MB | 67 MB |

### 1M generated files

Seconds.

| | git | git tuned | jj | Oak |
|---|---|---|---|---|
| import | 469 | | 177 | 20.1 |
| status, clean | 5.2 | 0.18 | 4.4 | 1.2 |
| diff, 1 change | 4.3 | 0.16 | 4.3 | 1.2 |
| commit 1 file | 9.6 | 2.8 | 4.4 | 2.0 |
| restore 100 files | 15.8 | 18.0 | 4.6 | 2.1 |
| store size | 146 MB | 146 MB | 100 MB | 659 MB |

`log -n 100` was too noisy here to give a median. The best runs were 17 ms for Oak, 16 for git and 4.4 s for jj.

### One 100 MB binary file

Seconds.

| | git | Oak |
|---|---|---|
| commit the new file | 1.46 | 0.26 |
| commit a 1 MB edit to it | 1.47 | 0.29 |

Large files need no setup: they're [split into chunks](internals.md#chunks) for upload and download. Oak 0.140.0 can't commit a file of 1 GB or more; later versions can.

## oak.space and github.com

### ripgrep (231 files, 100 commits)

| | GitHub | Oak | Ratio |
|---|---|---|---|
| first push, fresh repo | 1,736 | 1,510 | 0.87 |
| clone | 890 | 790 | 0.89 |
| clone shallow | 554 | 426 | 0.77 |
| clone one folder | 1,320 | 447 | 0.34 |
| clone one folder with history | 1,259 | 446 | 0.35 |
| push 1 file | 1,222 | 829 | 0.68 |
| push 109 files | 1,311 | 870 | 0.66 |
| push 200 new files | 1,388 | 781 | 0.56 |
| push / pull, nothing new | 381 / 358 | 168 / 143 | 0.44 / 0.40 |
| pull 1 commit, 3 files | 540 | 324 | 0.60 |
| pull 1 commit, 150 files | 597 | 612 | 1.03 |
| fetch 1 commit | 465 | 281 | 0.60 |

### rust-lang/rust (65k files)

| | GitHub | Oak | Ratio |
|---|---|---|---|
| first push | 12.7 s | 8.8 s | 0.69 |
| clone | 6.7 s | 6.2 s | 0.93 |
| clone shallow | 6.3 s | 5.6 s | 0.89 |
| clone one folder | 2,289 | 420 | 0.18 |
| clone one folder with history | 1,862 | 385 | 0.21 |
| push 1 file | 1,171 | 732 | 0.63 |
| push 1,000 files | 2,381 | 1,789 | 0.75 |
| push 200 new files | 1,262 | 662 | 0.52 |
| push / pull, nothing new | 494 / 479 | 176 / 344 | 0.36 / 0.72 |
| pull 1 commit, 3 files | 591 | 536 | 0.91 |
| pull 1 commit, 150 files | 669 | 969 | 1.45 |
| fetch 1 commit | 489 | 411 | 0.84 |

### One agent task

Start a worktree on a new branch, edit three files, check status, commit, push, open for review, merge and clean up. On GitHub that is git, `gh pr create` and `gh pr merge --squash`.

| | ripgrep, GitHub | ripgrep, Oak | rust, GitHub | rust, Oak |
|---|---|---|---|---|
| start | 592 | 595 | 4,345 | 2,485 |
| edit to open for review | 3,204 | 936 | 3,722 | 1,133 |
| merge | 3,190 | 226 | 3,243 | 424 |
| clean up | 41 | 33 | 2,419 | 25 |
| whole task | 7,184 | 1,837 | 13,855 | 4,066 |

### One 100 MB binary file

Seconds, 4 runs each. The file is random data, and git pushes it without LFS.

| | GitHub | Oak | Ratio |
|---|---|---|---|
| first upload | 8.5 | 11.6 | 1.36 |
| clone | 3.7 | 4.3 | 1.16 |
| clone shallow | 8.2 | 3.8 | 0.46 |
| upload after a 1 MB edit | 6.9 | 3.9 | 0.57 |
| pull that edit | 2.3 | 1.3 | 0.57 |

GitHub refuses plain git files over 100 MiB.

### API calls

Signed out, with a new TLS connection per call. GitHub keeps signed-out answers at its edge for a minute, so these are times for a repository people are already asking about. For repositories we hadn't asked for before, its first answers took 190–456.

| | GitHub REST | Oak |
|---|---|---|
| repository info | 45 | 61 |
| branch list | 49 | 88 |
| log, 20 commits | 71 | 839 |
| file read | 58 | 74 |

Oak's log call is slow for signed-out readers of a repository with path rules, because the server checks one commit at a time. `oak log --remote -n 20` takes about 160 ms.

### Web pages

Headless Chromium, signed out, no throttling. Largest contentful paint. "Cold" is a first visit and "warm" a second visit in the same browser. GitHub keeps popular pages at its edge, so a first visit is shown both ways: when the page isn't there yet and when it is. Oak renders every page at its server.

| Page | Cold, GitHub | Cold, GitHub from its edge | Cold, Oak | Warm, GitHub | Warm, Oak |
|---|---|---|---|---|---|
| Overview | 628 | 242 | 168 | 116 | 88 |
| Files | 600 | 338 | 192 | 108 | 88 |
| A folder | 764 | 366 | 168 | 180 | 96 |
| File, 57 KB | 652 | 194 | 388 | 112 | 124 |
| File, 250 KB on Oak, 100 KB on GitHub | 724 | 212 | 248 | 116 | 184 |
| History | 660 | 272 | 260 | 136 | 196 |
| A large commit | 968 | 246 | 320 | 128 | 280 |

Oak's pages transfer 176–290 KB on a first visit, and GitHub's 1.8–4.6 MB.

## Server at scale

### Merges into one `main`

Each merge is a one-file branch, in runs of 15 seconds.

| Writers | Merges/s | p99 |
|---|---|---|
| 1 | 310 | 4 ms |
| 16 | 1,339–1,368 | 16–17 ms |
| 64 | 1,722–1,834 | 43–47 ms |
| 256 | 1,511 | 562 ms |
| 64, each merging a task of three commits | 814–828 | 90 ms |

The rate falls as folders fill up. With 64 writers and a new file per merge, it was about 1,100 a second after 20 seconds, 700 after 50 and 520 after 90, when 75,000 merges had landed in 200 folders. A database that hadn't gathered statistics yet managed only 430 with 16 writers and 600 with 64.

### Branches, files and path rules

| | Result |
|---|---|
| New-branch pushes, up to 100k open branches, 16 at once | 1,940–2,020/s |
| Branch list API / Branches page / `oak branch list --remote`, 100k open branches | 1 ms / 3 ms / 0.08 s |
| Full clone, 10k / 100k open branches | 0.17 s / 0.64 s |
| Clone one folder, shallow, 100k open branches | 0.07 s |
| 1M files: push (one blob per folder) | 1.5 s |
| 1M files: clone one folder | 0.09–0.12 s |
| 1M files: full clone | 25.5 s |
| 1M files: Files page | 290 ms |
| Path rules (1k users, 100 groups, 500 rules): member clone of a folder / pull / Files page | 0.09 s / 0.03 s / 246 ms, about the same as without rules |

An earlier round, on 2026-12-09, held 1M open branches in one repository: 937 new branches a second, a full clone in 13.8 s and a shallow clone of one folder in 0.18 s.

### On oak.space

From 2026-11-22, on an older version:

- Merges into one `main`: 141/s with 150 offered a second, p99 2.3 s, none refused.
- A repository with 10M files on a branch: a one-folder clone in 1.0 s shallow, 9.4 s with history.
- 5,010 path rules on one repository.

## Where Oak is behind

- **Status and diff against git with fsmonitor:** about 3–4× on 65k files, 7× on 1M. Closing it needs a file watcher.
- **Pulling a commit of 150 files into 65k files:** 1.45× GitHub.
- **First upload of a 100 MB file:** 1.36× GitHub.
- **API calls GitHub has at its edge:** 1.3–1.8×, and 12× for the signed-out log call above.
- **Repeat visits to files, History and large commits:** they paint 1.1–2.2× later than on GitHub.
- **`log` of one file on 5,000 imported commits:** 74 ms against git's 15.
- **Store size:** 1.6× git's on 65k files, 3.4× on 5,000 imported commits and 4.5× on 1M files. Oak stores no deltas.
- **First status in a copied checkout:** 3× jj's, though git takes over 9 seconds.
- **Files of 1 GB or more:** 0.140.0 can't commit them. Later versions can.
