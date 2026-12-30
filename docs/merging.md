# Merging and conflicts

Merging is the only way work reaches `main`. A merge lands a whole branch on `main` as one squash commit whose message is the [branch description](branches.md).

The [agent skill](agents.md) teaches agents to merge their own routine work once it's finished and checked, and to push without merging when you or the repository ask for a review first. An agent working under your login can merge; one with its own [key](api-keys.md) can't.

## The merge, step by step

```bash
oak desc "Cache tile lookups in the renderer"   # this becomes the commit message on main
oak push                                          # publish the branch

oak pull                       # bring main's newer commits into your branch
oak diff --branch              # last look at everything the branch changes
oak merge --dry-run --json     # would it merge cleanly? (a prediction; changes nothing)

oak merge                      # squash onto main and close the branch
```

What each step is for:

- **`oak pull` first.** It merges the current `main` into your branch, so conflicts come up on your branch rather than during the merge.
- **`oak merge --dry-run`** predicts the merge without pushing or touching files. It checks `main`'s head on the server first, so the prediction is for the `main` the merge would land on; `--offline` skips that and says the prediction is uncertified.
- **`oak merge`** asks the server to squash the branch onto `main` and close it.

Merging the branch you're on moves you to a fresh branch on the new `main`. You can also merge a branch you aren't on: `oak merge fix-login-redirect`. If it's only on the server, it is fetched first. Merging it leaves your checkout as it was: same branch, same files, same uncommitted edits. On oak.space, a branch's page has a Merge button, and the Branches list has Merge selected for landing several branches at once.

## What lands on main

One commit:

- **Message:** the branch description, or the branch name if it has none. `oak merge` asks for a description on a terminal, and otherwise prints a warning and merges.
- **Contents:** the branch's final tree, merged with `main`.
- **Ancestry:** the squash commit points at the branch's last checkpoint (`merge_parent_hash`), so the branch's own history stays reachable.

A merge to `main` fires the `merge` [webhook](webhooks.md) event.

## Resolving conflicts

A conflict comes up during `oak pull`, which merges `main` into your branch.

```bash
oak pull
# CONFLICT (content): src/render/tiles.rs

oak conflict status              # what's in progress and how much is left
oak conflict show                # per-file details for every conflicted path

$EDITOR src/render/tiles.rs      # resolve by hand: keep the lines you want, remove the markers
oak conflict take src/render/tiles.rs --theirs   # …or take one side of every block in a file
oak conflict resolved logo.png   # keep a file without markers as it is on disk now

oak pull --continue              # finish
oak pull --abort                 # …or back out; the branch is left as it was
```

`oak merge` never leaves a conflict in your files. If the branch conflicts with `main`, the merge is refused: run `oak pull`, resolve, `oak push`, then merge again.

- Markers wrap only the lines that differ, not whole files.
- Some conflicts have no markers: a binary, a symlink, a file one side deleted and the other changed, or a file on one side and a folder of the same name on the other (one conflict for all of it). `oak pull` leaves one version on disk, and `oak pull --continue` refuses until you pick for each: `oak conflict take PATH --ours` or `--theirs` (which deletes the file if that side did), or `oak conflict resolved PATH` once the file on disk, or its absence, is what you want.
- `--ours` keeps your branch's side; `--theirs` keeps `main`'s (or the remote's).
- Every `oak conflict` command takes `--json`. `oak diff --check` finds markers you forgot to remove.
- While a conflict is in progress, commands that would commit, replace, or leave the merged files (`oak commit`, `oak switch`, `oak reset`, `oak merge`, another `oak pull`) refuse and exit with code `5`. `oak start`, `oak push`, and `oak fetch` still work, and so does `oak restore PATH` on a conflicted file.
- If `oak pull --abort` can't put every file back (a folder is read-only, the remote is needed and can't be reached), it exits with code `5`, names the files that are left, and the pull stays paused. Fix the cause and run it again.
- `oak pull --continue` refuses while a conflicted file still has a marker line. If the file really contains such text, use `oak pull --continue --allow-markers`.

### Files that keep both sides

Two branches that each add a line to the top of a changelog conflict, although both lines belong there. Name such files in `.oak/attributes`, one pattern a line:

```
CHANGELOG.md merge=union
/docs/news/ merge=union
```

Where a branch and `main` both added lines at the same place, the merge then keeps them all, the branch's first, each side's exactly as written. If both added the same heading along with different lines, it's there twice. `oak pull`, `oak merge` and the Merge button on oak.space all do this, and `oak pull` names the files it settled.

- Patterns use `.oakignore` syntax: `CHANGELOG.md` matches in every folder, `/CHANGELOG.md` only at the top, and a folder covers everything in it. Write a space in a name as `\ `.
- `main`'s copy of `.oak/attributes` decides, so a new line takes effect for every branch once it's merged.
- Only added lines are settled. If either side changed or removed lines the other's edit touches, or both sides created the file, it's a conflict as usual.
- Use it for lists people only add to, not for code: nothing checks that the two additions make sense together.
- Older CLIs don't know the setting. Their `oak pull` stops at the conflict, and `oak upgrade` fixes that.

### When a pushed branch conflicts

A conflicting branch's page lists the conflicted files in place of Merge. The conflict is resolved locally, on the branch.

**With a coding agent.** Copy resolve prompt copies instructions for an agent: get the branch, pull, resolve, check and push. The agent stops there, so you still review and merge.

**By hand.** In a clone (a [shallow](sparse-clones.md) one is enough):

```bash
oak clone acme/web --shallow
cd web
oak switch fix-auth
oak pull            # conflicts appear here
# resolve, or hand the clone to an agent to resolve
oak pull --continue
oak push
```

## Tests and deploys

Oak runs none of your code, before or after a merge. Run the tests before you push. To ship, give each thing you deploy a [mark](marks.md) and a machine that follows it with `oak mark follow --check ... --run ...`: it tests each change on `main`, moves the mark when the tests pass, and deploys the move.

## Undoing a merge

Run `oak revert <commit>`, or open the commit on oak.space and press Revert: Oak lands a new commit on `main` that undoes that commit's changes, like `git revert`. `oak pull` then brings the new commit to your branch.

If a file the commit touched has changed since, the revert is refused. Then take it out on a branch, which keeps the later work, and merge that:

```bash
oak revert COMMIT --branch undo-it
```

Where the commit and the later work can't be told apart, it stops with conflicts, as a pull does: resolve them and run `oak pull --continue`.

## When a merge is refused

| What you see | Meaning | What to do |
|---|---|---|
| Conflicts (409 with `conflict_paths`) | The branch and `main` changed the same lines. | `oak pull`, resolve, push, merge again. |
| `main_moved` / `branch_moved` (409, retryable) | Someone landed on `main`, or pushed to the branch, during the merge. Nothing was merged. | Retry. |
| "Nothing to merge" | The branch has no changes from `main`. | Commit something, or leave it. |
| "This key can push but not merge" | You're using an [agent key](api-keys.md). | `oak push`, then `oak ready`, and a person merges. |
| "the server has commits on ... that aren't here" | Someone pushed to a branch you aren't on since you fetched it. Nothing was merged. | `oak diff <name>` fetches and shows them; then merge again. |
| "already closed" (400), or "already merged" | The branch was already merged or closed. | Check `oak branch show <name> --remote`. |
| "Repository isn't linked to an organization yet" | The repo has never been pushed. | `oak push --repo <org>/<name>` first. |
