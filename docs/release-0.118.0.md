# Oak 0.118.0

Oak 0.118.0 is a minor release of the `oak` CLI and the `oakvcs-core` library.
The CLI's per-user files move to `~/.config/oak`, `oak site` becomes
`oak page`, `oak mcp` is removed, and `oak completions --install` is new.

Object hashes are unchanged, and there's no SQLite migration.

Released source: oak/oak main at the version-bump commit. The previous release,
0.117.0, was built from oak/oak main `44e56bba`.

## Per-user files

- The CLI keeps its per-user files in `~/.config/oak`, or in
  `$XDG_CONFIG_HOME/oak` when that variable is an absolute path:
  `credentials`, `update.json`, `version_check`, `feedback.json`,
  `auto-update.log` and `auto-update.lock`. The directory is created
  owner-only.
- Existing installs keep working. The first time a command needs one of these
  files and it exists only in `~/.oak`, the CLI moves it there, then removes
  `~/.oak` if nothing else is left in it. Other files in `~/.oak` are left
  alone. If a file is already in the new place, that copy wins.
- When your home directory is itself an Oak repository (`~/.oak/oak.db`
  exists), nothing is moved.
- Older CLIs read only `~/.oak`. If you run an older `oak` beside this one
  after the move, log in again with it or upgrade it.
- `oak environment` lists `XDG_CONFIG_HOME`.

## Commands

- `oak page` replaces `oak site` for Oak Pages sites, matching the
  `NAME.oak.page` addresses, and `oak open --page NAME` replaces
  `oak open --site NAME`. The old spellings still work as hidden aliases.
- `oak mcp` is removed. Agents with a shell use the CLI and its skill
  (`oak skill install`); MCP clients that connect to a URL use
  https://oak.space/mcp.
- `oak completions --install [SHELL]` writes the completion script to the
  shell's usual per-user location (zsh `~/.zfunc/_oak`, bash's
  bash-completion directory, fish's completions directory) and prints any line
  your shell still needs to load it. Startup files are never edited.
  `oak completions SHELL` still prints the script.

## Compatibility

Works with the current oak.space server. The nightly installers now write the
channel file to `~/.config/oak/update.json`.
