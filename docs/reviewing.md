# Reviewing branches

Reading and triaging branches without switching to them. Nothing on this page touches your working tree.

## Triage first

```bash
oak branch triage --remote                    # every open branch, scored
oak branch triage --remote --only mergeable   # only the ones ready to land
oak branch triage --remote --json             # for an agent doing the triage
```

Each row carries:

| Field | Values |
|---|---|
| Mergeability | `clean`, `conflicts` |
| Contribution | `contributes`; or `empty` / `superseded_exact` for a branch that adds nothing `main` doesn't already have |
| Recommended action | `validate_then_merge`, `resolve`, `close`, `rebuild`, `review`, `do_not_merge` |

`--only mergeable|closable|ambiguous` sorts branches into what can land, what added nothing and can be closed, and what needs a look. `--analysis-depth` trades speed for depth, `--limit N` caps how many branches get the deep pass, and `--against <branch>` compares against something other than `main`.

## Review one branch

```bash
oak branch review fix-auth--a1b2c3d4 --merge-preview
```

`oak branch review` gathers what one branch changed and what it's based on, and with `--merge-preview` whether it would merge cleanly and whether the predicted merge would undo work already on `main`. A branch that's only on the server is fetched first, without switching to it.

## Read a diff without switching

```bash
oak diff fix-auth--a1b2c3d4                     # full-screen viewer: what the branch contributes
oak branch diff fix-auth--a1b2c3d4              # summary of changed files
oak branch diff fix-auth--a1b2c3d4 --json --hunks   # the patch, as JSON
oak diff 3f9fab02 8fcf5aed                      # any two commits
```

Branch diffs come in three modes, chosen with `--diff-mode` (`oak branch diff`) or `--mode` (`oak diff`):

| Mode | Answers |
|---|---|
| `contribution` | What did the branch change since it started from `main`? |
| `tree` | How do the two heads differ now? (The default for `oak branch diff`.) |
| `net-merge` | What would `main` gain if the branch merged now? |

For large branches, `--changed-files-limit` and `--changed-files-offset` page through the files, and `--max-bytes` caps the patch text in JSON.

## The full-screen viewers

`oak diff` and `oak log` open full-screen on a terminal and take these keys:

| Style | Keys |
|---|---|
| Arrows | ↑ ↓, PgUp / PgDn, Home / End |
| less / vi | `j` `k`, Space (page down), `b` (page up), `d` / `u` (half page), `g` / `G`, `/` to search |
| emacs | `^N` / `^P`, `^V` / `M-v`, `M-<` / `M->`, `^S` to search, `^G` to cancel |

In `oak diff`, Tab or the arrow keys move between the file tree and the diff, and Space folds a directory. `?` lists every key. Pipe the output, or pass `--print` or `--json`, to skip the viewer.

## In the browser

The repository's Branches page on oak.space lists open or closed branches, a line each: title, name, whether it's ready or conflicts, who pushed last, and when. Each line has Update and Merge. Click one to open the branch's page, which has:

- its changed files and each file's diff;
- Seen by, the people who have opened the page;
- Merge, Update (merge the latest `main` into the branch), and Close or Reopen. When a merge would conflict, the page lists the files and offers a prompt for resolving them locally ([merging](merging.md)).

Select several branches on the list (Ctrl- or Cmd-click, or Shift-click for a range) and Merge selected lands them one after another.

## Then land it

```bash
oak switch fix-auth--a1b2c3d4     # fetches it if needed
oak merge                         # squash onto main
```

See [merging](merging.md).
