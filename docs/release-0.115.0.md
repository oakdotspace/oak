# Oak 0.115.0

Oak 0.115.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
`oak start` no longer hangs on a stalled server, `oak workflow rename` is new,
and `oak mount` and the Oak Mount app are gone.

Object hashes are unchanged, and there's no SQLite migration.

Released source: oak/oak main at the version-bump commit. The previous release,
0.114.0, was built from oak/oak main `46cde0ca`.

## Fixes

- `oak start` asks the server for the last good commit before branching. That
  request now has the same timeout as the head check that follows it, so a
  server that stops answering no longer hangs `oak start`; it falls back to
  `main`'s head as before.

## Workflows

- `oak workflow rename NAME NEW_NAME` renames a workflow. Its runs, settings
  and secrets stay with it.
- Help text says "workflow" throughout. `oak ci publish WORKFLOW` runs a
  protected workflow (one with settings of its own) on `main`'s head, and
  `oak ci status` shows each workflow on `main`.

## Removed

- `oak mount` and its subcommands (`list`, `finish`, `end`, `forget`), the
  Oak Mount app for macOS, and the FUSE (Linux) and ProjFS (Windows) backends.
  `oak upgrade` no longer updates the Oak Mount app, and releases no longer
  include it. Use `oak clone --shallow` (or `--path`) for a separate checkout
  per task.
- The `oak-vcs` skill's mounts reference.
- From `oakvcs-core`: `Repository::open_relaxed`.

## Compatibility

This release goes with the current oak.space server; `oak workflow rename`
needs it. A mount made by an older version keeps working until it's ended
with that version; 0.115.0 doesn't know about it. On macOS, the Oak Mount app
can be removed from Applications.
