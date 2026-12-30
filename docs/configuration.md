# Files and environment variables

The files Oak reads in a repository and in your home directory, and every environment variable.

## In a repository

| Path | Versioned? | Purpose |
|---|---|---|
| `.oak/` | No, but for `.oak/attributes` | The local repository: its database (`.oak/oak.db`), in-progress conflict state, saves for `oak undo` (`.oak/undo/`), and hooks. |
| `.oak/hooks/pre-commit`, `post-commit` | No | Local [hooks](making-changes.md). |
| `.oakignore` | Yes | Files Oak should ignore, in `.gitignore` syntax. |
| `.oak/attributes` | Yes | Files whose merges [keep both sides](merging.md#files-that-keep-both-sides). |
| `.gitignore` | Yes | Used only when there's no `.oakignore`. |
| `AGENTS.md`, `CLAUDE.md` | Yes | Instructions for coding agents; `oak init` offers to write them. |
| `.claude/skills/oak-vcs/` | Yes | The agent skill, from `oak skill install`. |

## In your home directory

| Path | Purpose |
|---|---|
| `~/.local/bin/oak` | The CLI, where the installer puts it. On Windows, `~` is `%USERPROFILE%` and the file is `oak.exe`. |
| `~/.config/oak/credentials` | Saved logins, one per server (from `oak login`). |
| `~/.config/oak/version_check` | When the CLI last checked for an update. |
| `~/.config/oak/feedback.json` | The contact email `oak feedback` remembers. |
| `~/.config/oak/device/` | This machine's [device key](encrypted-paths.md). |
| `~/.config/oak/worktrees.json` | The [worktrees](cli.md#oak-worktree) made on this machine. |
| `~/.config/oak/completion-cache.json` | Org and repo names for [shell completion](install.md), kept for five minutes. |
| `~/.claude/skills/oak-vcs/` | The agent skill, from `oak skill install --global`. |

If `XDG_CONFIG_HOME` is set to an absolute path, Oak uses `$XDG_CONFIG_HOME/oak` instead of `~/.config/oak`. Versions before 0.118 kept these files in `~/.oak/`; the CLI moves each one the first time it needs it, and removes `~/.oak/` once nothing else is left in it.

## Environment variables

`oak environment` (or `oak env`) prints the variables the CLI reads with their values; secrets show only whether they're set.

### Server and credentials

| Variable | Effect |
|---|---|
| `OAK_REMOTE` | Server URL, instead of `https://oak.space`, or of the checkout's linked server for `oak push`, `oak pull` and `oak fetch`. Some commands [always use the linked server](cli.md#global-options). It needs the `http://` or `https://`. |
| `OAK_API_KEY` | Token to authenticate with. Wins over every stored credential. `oak clone` doesn't send it to a server that only the address names, and neither do commands in that clone. See [api-keys](api-keys.md). |
| `OAK_REPO` | `org/repo` to link on a first push, the same as `oak push --repo`. |
| `OAK_BROWSER` | Command `oak login` runs to open its URL instead of the system browser. A command that fails (such as `false`) switches to pasting a code. |

### Identity

| Variable | Effect |
|---|---|
| `OAK_DEVICE_KEY` | A device key (`oak device new`) to open [encrypted paths](encrypted-paths.md) with, instead of this machine's. |
| `OAK_DEVICE_KEY_FILE` | A file holding one. |
| `OAK_EMAIL` | Contact email for `oak feedback`. |

### Network

| Variable | Effect |
|---|---|
| `OAK_NO_UPDATE_CHECK` | Turn off the daily check for a new CLI version. |
| `OAK_NO_OVERLAP_CHECK` | Turn off asking the server which other branches [change the same files](branches.md#who-else-is-in-a-file). |
| `OAK_URL` | Where `oak upgrade` and the update check download releases (default `https://oak.space`). |
| `OAK_UPLOAD_CONCURRENCY` | Parallel uploads during push (default 32). |
| `OAK_PUSH_COMPRESSION` | `off` sends large push bodies uncompressed (default: zstd when the server reads it). |
| `OAK_HTTP_READ_TIMEOUT_SECS` | How long a request may receive nothing before it fails, 1–3600 (default 300). |
| `OAK_PRELOAD_CONCURRENCY` | Content uploads in flight before a large push publishes (default 8, and at least that; 3 on an older server). |
| `OAK_DOWNLOAD_CONCURRENCY` | Parallel downloads during clone and pull (default 32). |
| `OAK_PROBE_TIMEOUT_SECS` | Timeout in seconds for read-only server probes, 1–300 (default 20; 5 for the `main` head check in `oak start`, `oak switch -c` and `oak merge --dry-run`). |
| `OAK_ALLOW_PARTIAL_CLONE` | Recovery only: skip files the server can't send instead of failing. |
| `OAK_IMPORT_SERIAL_UPLOAD` | `1` makes `oak import` send each batch only after the previous one published (for measuring). |
| `OAK_TRUSTED_REMOTES` | Comma-separated extra servers a moved remote may be updated to automatically (for tests). |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | Standard proxy settings (lowercase forms too). |

### Output

| Variable | Effect |
|---|---|
| `OAK_TIMINGS` | Print per-phase timings, like `--timings`. |
| `OAK_LOG` | Log filter for debugging (for example `OAK_LOG=debug`). |
| `OAK_PROGRESS` | `always`, `never`, or `auto` progress display. |
| `OAK_SPINNER` | Spinner style: `line`, `pulse`, `arc`, `minimal`, `oak`. |
| `NO_COLOR`, `CLICOLOR_FORCE` | Disable or force color. |
| `CI` | When set, progress display is off by default. |
| `TMPDIR` | Where temporary files go. |

### Tools

| Variable | Effect |
|---|---|
| `OAK_DIFF_TOOL` | External program to use instead of `oak diff`'s viewer. |
| `PAGER` | Pager for `oak diff --print` (default `less`). |
| `VISUAL`, `EDITOR` | Editor for `oak feedback` (falls back to `vi`, or Notepad on Windows). |

### Set by Oak

| Variable | Where |
|---|---|
| `OAK_HOOK` | In [hooks](making-changes.md): the event name. |
| `OAK_COMMIT`, `OAK_MARK` and the rest | In the scripts `oak mark follow` runs; see [marks](marks.md). |

### Installer

| Variable | Effect |
|---|---|
| `INSTALL_DIR` | Where the installer puts the binary. |
| `OAK_NO_LOGIN` | Skip the installer's login prompt. |
