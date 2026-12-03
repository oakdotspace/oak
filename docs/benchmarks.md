# Benchmarks

Figures from our latest round, on 2026-11-30, with the fixes from that round merged. Oak is compared with git 2.54.0, jj 0.47.1 and Sapling 0.2.20261103 on the same machine, and with github.com over the same connection. Rows where Oak is behind are left in.

Times are medians in milliseconds unless marked. A ratio is Oak ÷ the other tool, so below 1 means Oak took less time.

## How we measured

- **Machine:** Mac Studio, Apple M5 Max, 18 cores, 36 GB, APFS, macOS 27.2. Release builds of the CLI and server.
- **Repositories:** ripgrep (231 files), rust-lang/rust (65k files), 1M generated files, and 20 random 50 MB binaries.
- **git:** plain, and "tuned" with `core.fsmonitor`, `core.untrackedCache` and `feature.manyFiles` where marked.
- **Local CLI:** hyperfine, with warm-ups. Oak and git were run interleaved, so both saw the same machine load.
- **Hosting:** the real CLIs against oak.space and github.com over Wi-Fi. 5 runs on small repositories, 3 on large ones.
- **Server at scale:** a local release server on its own Postgres, with 3,000 filler repositories so query plans look like a real server's.

## Local CLI

### 65k files (rust-lang/rust)

| | git | Oak | Ratio |
|---|---|---|---|
| status, clean | 191 | 73 | 0.38 |
| status, cold stat cache | 10,937 | 851 | 0.08 |
| diff, clean | 55 | 73 | 1.33 |
| commit 1 file | 254 | 86 | 0.34 |
| commit 1,000 files | 1,259 | 221 | 0.18 |
| switch, 1,000 files differ | 327 | 278 | 0.85 |
| create branch | 11 | 10 | 0.91 |
| log -n 100 | 15 | 9 | 0.6 |
| blame | 25 | 11 | 0.44 |
| restore 1 file | 209 | 181 | 0.87 |
| restore 1,000 files | 367 | 262 | 0.71 |
| restore 10,000 files | 1,654 | 1,141 | 0.69 |

Against git with fsmonitor, a clean status takes 19–33 ms, about a third of Oak's.

### 65k files, other tools

Run with other work on the machine, so absolute times are higher than above.

| | git | git tuned | jj | Sapling | Oak |
|---|---|---|---|---|---|
| import | 39.1 s | 43.0 s | 21.6 s | 95.7 s | 1.3 s |
| status, clean | 166 | 33 | 108 | 1,048 | 81 |
| diff, 10k changes | 1,925 | 2,275 | 1,312 | 12.8 s | 333 |
| new worktree | 11.6 s | 27.4 s | 48.2 s | – | 4.5 s |
| remove worktree | 4.1 s | 8.3 s | 7.9 s | – | 37 ms |
| store size | 90 MB | 90 MB | 236 MB | 173 MB | 147 MB |

### 1M generated files

Seconds.

| | git | git tuned | Oak |
|---|---|---|---|
| import | 1,149 | | 28.8 |
| status, clean | 15.7–18.4 | 0.65–0.99 | 1.06–1.31 |
| diff, 1 change | 7.3–7.6 | | 1.03–1.06 |
| commit 1 file | 13.3–27.6 | | 1.39–1.65 |
| restore 100 files | 27.6–31.9 | | 3.7 |
| full clone from a local server | 41.6–42.2 | | 22.8 |
| log -n 100 | 0.017 | | 0.041 |
| store size | 146 MB | | 659 MB |

### 20 × 50 MB binaries

| | git | Oak |
|---|---|---|
| import 1 GB | 22.5 s | 5.25 s |
| commit 1 changed binary | 0.93–1.30 s | 0.39–0.48 s |
| switch, 5 binaries differ | 0.27–0.68 s | 0.15 s |
| status, 1 binary changed | 85–204 | 34–36 |
| store size | 1,573 MB | 1,575 MB |

Large files need no setup: they're [split into chunks](internals.md#chunks) and stored once.

## oak.space and github.com

Measured on oak.space before that day's fixes were deployed there. Where a fix has a local figure, it's in the notes column.

### ripgrep (226 files, 100 commits)

| | GitHub | Oak | Ratio | Notes |
|---|---|---|---|---|
| first push, fresh repo | 2,308 | 1,939 | 0.84 | |
| clone | 853 | 831 | 0.97 | GitHub with `--single-branch` |
| clone shallow | 706 | 473 | 0.67 | |
| clone one folder | 1,346 | 679 | 0.50 | |
| clone one folder with history | 2,142 | 841 | 0.39 | |
| push 1 to 200 new files | 1,421–1,637 | 858–883 | 0.53–0.61 | |
| push 5 MB | 2,171 | 1,767 | 0.81 | |
| push 100 MB | 13.1–13.4 s | 15.7–16.9 s | 1.2 | |
| push / fetch / pull, nothing new | 349–383 | 71–165 | 0.19–0.47 | |
| pull 1 commit, 3 files | 674 | 491 | 0.73 | |
| fetch 1 commit | 698 | 358 | 0.51 | |
| pull 1 commit, 150 files | 636 | 944 | 1.48 | local server: 316 → 204 after the fix |

### rust-lang/rust (65k files)

| | GitHub | Oak | Ratio | Notes |
|---|---|---|---|---|
| first push | 11.7 s | 13.6 s | 1.16 | |
| clone | 13.9 s | 11.3 s | 0.81 | |
| clone shallow | 11.1 s | 8.2 s | 0.74 | |
| clone one folder / with history | 2,146 / 1,993 | 385 / 413 | ~0.2 | |
| push 1 to 200 new files | 1,503–1,547 | 811–936 | 0.53–0.62 | |
| push 1,000 files | 2,462 | 3,270 | 1.33 | local, 40 Mbit/s uplink: 2,627 → 1,655 after the fix |
| push 5 MB | 2,653 | 1,969 | 0.74 | |
| pull 1 commit, 3 files | 688 | 1,148 | 1.67 | local server: 618 → 337 after the fix |
| fetch 1 commit | 551 | 664 | 1.21 | same fix as above |
| pull 1 commit, 150 files | 762 | 2,107 | 2.77 | same fix as the ripgrep row |

### API calls

A new TLS connection per call, median of 5.

| | GitHub REST | Oak |
|---|---|---|
| repository info | 385 | 74 |
| branch list | 274 | 83 |
| log, 20 commits | 422 | 57 |
| file read | 216 | 81 |

### Web pages

Headless Chromium, no throttling, 7 loads per page. Oak first, GitHub second. "Cold" is a first visit and "warm" a second visit in the same browser.

| Page | Visit | Time to first byte | Largest paint | Transfer |
|---|---|---|---|---|
| Overview | cold | 82 / 544 | 168 / 888 | 189k / 2,547k |
| | warm | 50 / 18 | 68 / 84 | 21k / 34k |
| Files, deep folder | cold | 112 / 416 | 172 / 912 | 161k / 1,922k |
| | warm | 52 / 17 | 64 / 168 | 20k / 15k |
| History | cold | 163 / 678 | 240 / 1,060 | 170k / 4,137k |
| | warm | 131 / 16 | 152 / 100 | 29k / 16k |
| File, 1.2 MB | cold | 282 / 1,332 | 532 / 1,940 | 427k / 2,051k |
| | warm | 263 / 18 | 1,380 / 432 | 273k / 20k |

GitHub answers repeat visits from its edge. Oak renders every page at its server, so repeat visits are slower. Since this round, repeat visits get a 304 when nothing changed, and long files paint their first lines before the rest are highlighted.

## Server at scale

A local release server, with load from many writers at once.

### Merges into one `main`

Each merge is a one-file branch.

| Writers | Merges/s | p99 |
|---|---|---|
| 1 | 253 | 8 ms |
| 4 | 547 | 14 ms |
| 16, for 90 s | 796 (1,101 falling to 620 as the repository grows) | 50 ms |
| 64 | 1,254 | 65 ms |

For comparison, git writers pushing to one branch on `git daemon`, retrying with `pull --rebase`, landed 5.5–6.4 pushes a second at 1 to 16 writers. That isn't like for like: each git push includes client processes, while Oak's load calls the API.

### Branches, files and path rules

| | Result |
|---|---|
| New-branch pushes, 10k to 100k open branches, 16 at once | 500–720/s |
| Branch list API / Branches page / `oak branch list --remote`, 100k open branches | 4 ms / 12 ms / 0.09 s |
| Full clone, 100k open branches | 1.0 s |
| Clone one folder with history, 100k open branches | 1.29 s |
| Clone one folder, shallow, 100k open branches | 0.19 s |
| 1M files: push (one blob per folder) | 2.7 s (git 0.2 s) |
| 1M files: clone one folder | 0.13–0.22 s (git sparse 1.9 s) |
| 1M files: Files page | 300–370 ms |
| Path rules (1k users, 100 groups, 500 rules): member clone of a folder / pull / Files page | 0.13 s / 0.03 s / 218 ms, about the same as without rules |
| Path rules: member push / owner push / create a rule | 44 ms / 14 ms / 10 ms |

### On oak.space

A run against oak.space on 2026-11-22, before the round above:

- Merges into one `main`: 141/s with 150 offered a second, p99 2.3 s, none refused.
- A repository with 10M files on a branch: a one-folder clone in 1.0 s shallow, 9.4 s with history.
- A repository with 45,100 open branches: full clone 1.85 s.
- 5,010 path rules on one repository.

## Where Oak is behind

- **Status against git with fsmonitor:** about 3× on 65k files. Closing it needs a file watcher.
- **Repeat web visits:** time to first byte is 2–15× GitHub's, and very large file views paint about 3× later.
- **Store size:** 1.6–4.5× git's. Oak stores no deltas.
- **First push of 65k files to oak.space:** 1.16× GitHub.
- **Blame on long imported histories:** about 1.3× git.
- **`log -n 100` on 1M files:** 41 ms against git's 17.
- **Diff on a clean 65k checkout:** 1.33×. Oak also lists untracked files there and git doesn't.
