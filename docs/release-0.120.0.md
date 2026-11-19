# Oak 0.120.0

Oak 0.120.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
Marks are now one per deployable thing: a mark's follower can check each
change under the mark's folders, move the mark when the check passes, and
deploy the move.

Object hashes are unchanged, and there's no SQLite migration.

Released source: oak/oak main at the version-bump commit. The previous release,
0.119.0, was built from oak/oak main `53fb4071`.

## One mark per deployable thing

- Marks no longer chain: `oak mark create` drops `--requires` and
  `--approver`. Sign-off is a mark whose owner group is the people who sign
  off.
- `oak mark create --path` and `oak mark paths <MARK> <PATH>...` (or
  `--clear`) set the folders a mark is about. Its followers hear when main's
  head changes what is under them.
- `oak mark pause` and `oak mark resume` stop and restart those change
  events. Moving or rolling back by hand still works, and a rollback pauses
  the mark.
- `oak mark follow --check` checks main's head when it changes the mark's
  paths and moves the mark when the check passes. `--run` deploys each move,
  and rolls the mark back (pausing it) when the deploy of its own move fails.
- `oak mark follow --match PATTERN` follows every matching mark in one
  long-poll, each in its own work dir, up to `--jobs` at a time.
- `oak mark list --changed` lists only marks whose paths differ at main's
  head.

Needs a server with migration 0200 (oak.space has it).
