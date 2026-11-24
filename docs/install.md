# Install and sign in

Install the CLI on macOS, Linux or Windows, sign in, and keep it up to date.

## Install the CLI

On **macOS** (Apple Silicon or Intel) and **Linux x86_64**:

```bash
curl -fsSL https://oak.space/install | sh
```

On **Windows x86_64**, from PowerShell:

```powershell
irm https://oak.space/install.ps1 | iex
```

The installer picks the native binary for your machine, verifies its minisign signature, and puts it at `~/.local/bin/oak` (`%USERPROFILE%\.local\bin\oak.exe` on Windows). If that directory isn't on your `PATH`, the installer prints the line to add.

| Installer variable | Effect |
|---|---|
| `INSTALL_DIR` | Install somewhere else, such as `/usr/local/bin`. |
| `OAK_NO_LOGIN=1` | Skip the "Log in now?" prompt at the end. It's skipped anyway when there's no terminal. |

> **Linux ARM64:** a binary is published, but the installer doesn't select it yet. Download it from <https://oak.space/api/releases/latest/linux-arm64>, rename it to `oak`, make it executable, and put it on your `PATH`.

## Sign in

```bash
oak login
oak whoami        # prints the username you're signed in as
```

`oak login` opens oak.space in your browser, where you sign in with a password, GitHub or a [passkey](sign-in.md), and the page hands a token back to the CLI. On a machine with no browser, such as an SSH session, it prints a URL instead: open it on another device, approve, and paste the one-time code it shows into the terminal.

The token is saved in `~/.config/oak/credentials` and lasts 90 days. Run `oak login` again to refresh it, or `oak logout` to remove it.

To see which credential the CLI is using, for example when a push answers 404 on a repo you know exists:

```bash
oak auth status
```

It shows where the credential came from (never the secret), which server, and who the server says you are.

### Non-interactive machines and CI

For scripts, CI jobs and long-running agents, use an API key instead of `oak login`:

```bash
export OAK_API_KEY=oak_...
```

`OAK_API_KEY` wins over every stored credential. Keys can be read-only, or confined to one repository or to some of your groups; see [api-keys](api-keys.md).

### Other servers

Every command that talks to a server takes `--server <URL>` (default `https://oak.space`). You can also set `OAK_REMOTE` for a whole shell. Once a checkout is linked to a server, it remembers which one.

## Keep it up to date

```bash
oak upgrade
```

Upgrades are signature-checked like the installer. The CLI checks for a new version at most once a day and prints a one-line notice; `OAK_NO_UPDATE_CHECK=1` turns that off.

## Shell completion

```bash
oak completions --install
```

This writes the completion script for your shell (from `$SHELL`, or name it: `oak completions --install zsh`) to where that shell loads completions from: `~/.zfunc/_oak` for zsh, `~/.local/share/bash-completion/completions/oak` for bash, `~/.config/fish/completions/oak.fish` for fish. If your startup file is missing a line the shell needs to load it, such as zsh's `fpath` and `compinit`, Oak prints the line for you to add. It doesn't edit startup files.

To print the script instead, give the shell name: `oak completions zsh`. `elvish` and `powershell` can be printed this way too.

## Teach your agent

If you use a coding agent, install the bundled skill in each repo you work in:

```bash
oak skill install            # into ./.claude/skills/; commit it
oak skill install --global   # or into ~/.claude/skills/ for every project
```

More in [agents](agents.md).

## Uninstall

Delete the binary (`~/.local/bin/oak`) and, to drop your login and other local state, `~/.config/oak/`. Each checkout keeps its Oak data in its own `.oak/` folder.

Next: [quickstart](quickstart.md).
