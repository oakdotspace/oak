# Files and environment variables

The files Oak reads in a repository and in your home directory, and every environment variable.

## In a repository

| Path | Versioned? | Purpose |
|---|---|---|
| `.oak/` | No | The local repository: its database (`.oak/oak.db`), in-progress merge state, and hooks. |
| `.oak/hooks/pre-commit`, `post-commit` | No | Local [hooks](making-changes.md). |
| `.oakignore` | Yes | Files Oak should ignore, in `.gitignore` syntax. |
| `.gitignore` | Yes | Used only when there's no `.oakignore`. |
| `AGENTS.md`, `CLAUDE.md` | Yes | Instructions for coding agents; `oak init` offers to write them. |
| `.claude/skills/oak-vcs/` | Yes | The agent skill, from `oak skill install`. |

## In your home directory

| Path | Purpose |
|---|---|
| `~/.local/bin/oak` | The CLI, where the installer puts it. |
| `~/.config/oak/credentials` | Saved logins, one per server (from `oak login`). |
| `~/.config/oak/signing.json` | The key `oak key use` picked to sign commits. |
| `~/.config/oak/version_check` | When the CLI last checked for an update. |
| `~/.config/oak/feedback.json` | The contact email `oak feedback` remembers. |
| `~/.claude/skills/oak-vcs/` | The agent skill, from `oak skill install --global`. |

If `XDG_CONFIG_HOME` is set to an absolute path, Oak uses `$XDG_CONFIG_HOME/oak` instead of `~/.config/oak`. Versions before 0.118 kept these files in `~/.oak/`; the CLI moves each one the first time it needs it, and removes `~/.oak/` once nothing else is left in it.

## Environment variables

`oak environment` (or `oak env`) prints every variable below with its value; secrets show only whether they're set.

### Server and credentials

| Variable | Effect |
|---|---|
| `OAK_REMOTE` | Server URL for this invocation, overriding the checkout's linked server. |
| `OAK_API_KEY` | Token to authenticate with. Wins over every stored credential. See [api-keys](api-keys.md). |
| `OAK_REPO` | `org/repo` to link on a first push, the same as `oak push --repo`. |
| `OAK_BROWSER` | Command `oak login` runs to open its URL instead of the system browser. A command that fails (such as `false`) switches to pasting a code. |

### Identity

| Variable | Effect |
|---|---|
| `OAK_DEVICE_KEY` | A device key (`oak device new`) to open [encrypted paths](encrypted-paths.md) with, instead of this machine's. |
| `OAK_DEVICE_KEY_FILE` | A file holding one. |
| `OAK_AUTHOR` | Author name on commits, and the prefix of generated branch names. Defaults to your login, then `USER` / `USERNAME`. |
| `OAK_SIGNING_KEY` | Path of the SSH key that [signs the commits you push](signing.md), overriding `oak key use`. `off` signs nothing. |
| `OAK_EMAIL` | Contact email for `oak feedback`. |

### Git bridge

| Variable | Effect |
|---|---|
| `OAK_GITHUB_TOKEN` | GitHub token `oak bridge` uses for pull requests and for git over HTTPS to github.com. Falls back to `GITHUB_TOKEN`, then `GH_TOKEN`, then a GitHub App. |
| `OAK_GITHUB_APP_ID`, `OAK_GITHUB_APP_KEY` | A GitHub App's id and the path of its private key; with no token set, `oak bridge` signs in as the app's installation. The key is never sent anywhere. |
| `OAK_GITHUB_API_URL` | GitHub API address for `oak bridge branches` (default `https://api.github.com`). |

### Network

| Variable | Effect |
|---|---|
| `OAK_NO_UPDATE_CHECK` | Turn off the daily check for a new CLI version. |
| `OAK_URL` | Where `oak upgrade` and the update check download releases (default `https://oak.space`). |
| `OAK_UPLOAD_CONCURRENCY` | Parallel uploads during push. |
| `OAK_PUSH_COMPRESSION` | `off` sends large push bodies uncompressed (default: zstd when the server reads it). |
| `OAK_HTTP_READ_TIMEOUT_SECS` | How long a request may receive nothing before it fails, 1–3600 (default 300). |
| `OAK_PRELOAD_CONCURRENCY` | Content uploads in flight before a large push publishes (default 3). |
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
| `PAGER` | Pager for long output. |
| `VISUAL`, `EDITOR` | Editor for `oak feedback` (falls back to `vi`). |

### Set by Oak

| Variable | Where |
|---|---|
| `OAK_HOOK` | In [hooks](making-changes.md): the event name. |
| `OAK_COMMIT`, `OAK_MARK` and the rest | In the scripts `oak mark follow` runs; see [marks](marks.md). |

### Installer

| Variable | Effect |
|---|---|
| `INSTALL_DIR` | Where `install.sh` / `install.ps1` put the binary. |
| `OAK_NO_LOGIN` | Skip the installer's login prompt. |
