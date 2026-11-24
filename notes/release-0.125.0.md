# Oak 0.125.0

Oak 0.125.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
It adds `oak blame`, signed commits and encrypted paths, fixes cloning some
repositories with files between 4 and 10 MB, and makes most commands do less
work in large repositories.

Object hashes are unchanged, there's no SQLite migration, and no `--json`
command was removed.

Released source: oak/oak main after the version bump. The previous release,
0.124.0, was built from oak/oak main `4790897e`.

## Cloning files between 4 and 10 MB

`oak clone` and `oak pull` failed with "chunk … does not match content hash"
when a repository held a well-compressing file of 4 to 10 MB. Stored content
was never affected; upgrading is enough.

## `oak blame`

`oak blame FILE` prints the commit, author, date and line number of every line.
It shows the working tree's version, or a commit's with `--rev`. `-L START,END`
limits the lines and `--json` pages. Renames are followed, and nothing is
fetched: lines from history a shallow clone doesn't hold are marked `^`.

## Signed commits

- `oak key use PATH` makes pushes sign their commits with `ssh-keygen`: key
  files, ssh-agent and security keys all work. `oak key add`, `list` and
  `remove` manage the public keys on your account.
- The server checks signatures on push and shows Verified or Unverified. A
  repository can require signed commits, off by default.
- A signature is carried beside its commit, so unsigned commits stay valid and
  older clients keep working. See `docs/signing.md`.

## Encrypted paths

- `oak crypt` makes a folder or file whose contents and names are encrypted on
  your machine, and grants or revokes its readers. `oak device` manages the
  keys of your machines. See `docs/encrypted-paths.md`.
- The encryption hasn't had an outside review yet. Please don't rely on it for
  sharing secrets until it has.
- There's no way to recover an encrypted path's files if every holder loses its
  key.

## Large repositories and first pushes

- A first push sends files side by side and has no 50,000-file limit. Small
  files of a push are sent together.
- `oak clone` writes files as they arrive, and downloads more at once.
- `oak pull` and `oak start` fetch `main`'s changed files together, and only
  the folders that changed.
- `oak start` and `oak worktree add` clone the source checkout's unchanged
  files where the file system can. Removing a worktree deletes its folder in
  the background.
- `status`, `diff`, `commit`, `restore`, `switch` and `log` read less and use
  more threads in large trees. Local commands start with less work.

## Changed and fixed

- A refused push says why: external contributions are off, the branch is
  someone else's, a limit was reached, a path rule restricts the path, or the
  email isn't verified. A refusal with a known reason no longer suggests
  logging in again.
- `oak restore` and `oak reset` handle tracked symlinks to directories, and
  `oak restore` no longer lists an unchanged symlink as reverted.
- `OAK_IMPORT_NO_PACKS` is removed.
- `oak --help` lists `oak crypt` and `oak device`, and help for several other
  commands is corrected.
