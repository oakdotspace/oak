# Oak 0.119.0

Oak 0.119.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
There is now one release line, `oak clone` checks out only the top level of a
very large repo, and the remote modes of `oak branch diff` and
`oak branch review` are removed.

Object hashes are unchanged, and there's no SQLite migration.

Released source: oak/oak main at the version-bump commit. The previous release,
0.118.0, was built from oak/oak main `c06bcb01`.

## One release line

- During the beta there is one release line, with no stable or nightly
  channels. `oak upgrade` always installs the latest release.
- The update-channel setting (`update.json`), `--canary` and the nightly
  background auto-update are gone. `--channel` and `--canary` are hidden and
  ignored, so old scripts keep working.
- The installers ignore `OAK_CHANNEL` and always install the latest release.
- A binary on the retired nightly channel doesn't move to the single line by
  itself. Run the installer once.

## Path checkouts for large repos

- `oak clone` without `--path` checks out only the top-level files of a repo
  with 100,000 files or more, and prints its top-level directories.
  `--json` adds a `partial_checkout` block with the `oak sparse add` commands
  to run. `--path /` checks out everything. `OAK_PATH_CHECKOUT_MIN_FILES`
  changes the threshold.
- In such a checkout, `oak status` and `oak commit` cost only the checked-out
  paths, and `oak sparse add`, `set` and `remove` fetch only the new
  directories.
- A sparse cone on a full checkout (`oak sparse set`) also costs only its
  paths in `oak status` and `oak commit`.

## Branch review

- `oak branch diff` loses `--remote`, `--print` and `--repo`, and
  `oak branch review` loses `--remote` and `--repo`. Both read the branch
  from the checkout. For a branch that isn't checked out, use
  `oak branch show NAME --remote --json`.
- The conflict check after `oak push`, `oak commit --push`, `oak finish` and
  `oak branch wait` uses the server's new conflicts route. Against an older
  server it stays quiet, as before.

## Compatibility

Works with the current oak.space server. Tree entries can carry a file size
beside the hash. It isn't part of the hash, and older CLIs and servers ignore
it.
