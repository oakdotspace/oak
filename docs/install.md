# Install and sign in

Install the CLI on macOS, Linux or Windows, sign in, and keep it up to date.

## Install the CLI

On **macOS** (Apple Silicon or Intel) and **Linux** (x86_64 or ARM64):

```bash
curl -fsSL https://oak.space/install | sh
```

On **Windows** (x86_64, or Windows 11 on Arm), in PowerShell:

```powershell
irm https://oak.space/install.ps1 | iex
```

The installer uses OpenSSH (`ssh-keygen -Y verify`) to verify the signed release manifest, then checks the binary against it before installing it at `~/.local/bin/oak` (`%USERPROFILE%\.local\bin\oak.exe` on Windows). If that directory isn't on your `PATH`, the installer prints the line to add; on Windows it adds it.

| Installer variable | Effect |
|---|---|
| `INSTALL_DIR` | Install somewhere else, such as `/usr/local/bin`. |
| `OAK_NO_LOGIN=1` | Skip the "Log in now?" prompt at the end. It's skipped anyway when there's no terminal. |

The Windows binary isn't code-signed yet, so Windows shows an "unknown publisher" warning if you download it in a browser instead of using the installer. Windows versions 0.123.0 and earlier can't upgrade themselves; run the installer again.

A few things differ on Windows: see [scripts and symlinks](making-changes.md#scripts-and-symlinks-on-windows).

## Sign in

```bash
oak login
oak whoami        # prints the username you're signed in as
```

`oak login` opens oak.space in your browser, where you sign in with a password or GitHub and confirm, and the page hands a token back to the CLI. It waits five minutes for you. On a machine with no browser, such as an SSH session, it prints a URL instead: open it on another device, sign in, and paste the one-time code it shows into the terminal.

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

Upgrades verify the signed manifest inside Oak. For versions 0.107.0 through 0.123.0, run `oak upgrade` twice. The first upgrade installs 0.138.0, which can verify newer releases. For 0.106.0 and earlier, rerun the installer. Those versions still check GitHub. The CLI checks for a new version at most once a day and prints a one-line notice; `OAK_NO_UPDATE_CHECK=1` turns that off.

## Shell completion

```bash
oak completions --install
```

This writes the completion script for your shell (from `$SHELL`, or name it: `oak completions --install zsh`) to where that shell loads completions from: `~/.zfunc/_oak` for zsh, `~/.local/share/bash-completion/completions/oak` for bash, `~/.config/fish/completions/oak.fish` for fish. If your startup file is missing a line the shell needs to load it, such as zsh's `fpath` and `compinit`, Oak prints the line for you to add. It doesn't edit startup files.

To print the script instead, give the shell name: `oak completions zsh`. `elvish` and `powershell` can be printed this way too.

The script asks `oak` itself what to offer, so Tab also completes org and repo names from the server: `oak clone <Tab>` lists orgs, `oak clone zach/<Tab>` lists that org's repos, and the same works for `--repo` and `--org`. The list is the repos you can see on `OAK_REMOTE`, else this checkout's remote, else oak.space. It's kept for five minutes in `~/.config/oak/completion-cache.json`, and offline Tab offers what's cached. A script installed by an older oak doesn't do this; run `oak completions --install` again.

## Teach your agent

If you use a coding agent, install the bundled skill in each repo you work in:

```bash
oak skill install            # into ./.claude/skills/; commit it
oak skill install --global   # or into ~/.claude/skills/ for every project
```

More in [agents](agents.md).

## Uninstall

Delete the binary (`~/.local/bin/oak`, or `%USERPROFILE%\.local\bin\oak.exe`) and, to drop your login and other local state, `~/.config/oak/`. Each checkout keeps its Oak data in its own `.oak/` folder.

Next: [quickstart](quickstart.md).
