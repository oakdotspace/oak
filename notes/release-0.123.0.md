# Oak 0.123.0

Oak 0.123.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
It adds `oak mark watch` and live progress for marks' checks and deploys, and
makes push, merge, pull and clone take fewer round trips.

Object hashes are unchanged, there's no SQLite migration, and no `--json`
field was removed or renamed.

Released source: oak/oak main at the version-bump commit. The previous release,
0.122.0, was built from oak/oak main `748af704`.

## Live mark progress

- Follower scripts can mark steps by printing `::step <name>` lines. While a
  check or deploy runs, `oak mark follow` replaces its report every few
  seconds and at each step with a headline such as
  `checking 3f2a8b1c: test, 6m of ~13m`, the steps with their times, and the
  last 200 lines of output. The estimate comes from the last passing run.
  Final reports keep their wording (`passed`, `failed`, `live`).
- `oak mark watch MARK [--log] [--timeout S] [--json]` prints each step as it
  starts, or why a change is waiting (the follower is offline, or busy with
  another commit). It exits 0 when the run passes or goes live, and 1 when it
  fails or the timeout passes. `--log` also prints the script's output. Under
  `--json`, events are JSON lines on stderr and one document goes to stdout.
- `oak mark show` includes the run in progress.

## Faster push, merge, pull and clone

- `oak merge` sends the branch's push and the merge in one request, on
  servers that support it, and stores the squash commit from the reply
  instead of fetching it. Errors, exit codes and recommended commands are
  unchanged. Against an older server it pushes and merges as before.
- A push from a branch that started before `main` moved on now checks only
  the files the branch changed. Before, it could send the whole tree's file
  hashes to the server, and in a large repository a one-file push could run
  past the client's time limit.
- Push skips its up-front presence check when the new files fit in one
  ordinary push.
- Pull fetches missing ancestor commits in batches instead of one request per
  commit. The first pull after a shallow clone of a large repository goes
  from about 1,500 sequential requests to a few dozen, and links ancestry it
  used to report as incomplete.
- Clone sends its setup probes at the same time.
