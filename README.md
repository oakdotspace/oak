# Oak

Version control with large files, path-based permissions, and agentic workflows.

## What's different from git

- **[Scale](https://oak.space/oak/oak/docs/benchmarks).** One repository can hold a whole company's code and history. Clone only the files and history you need. Keep large files [as ordinary files](https://oak.space/oak/oak/docs/internals#chunks), rather than a separate system like Git LFS. 
- **[Access control](https://oak.space/oak/oak/docs/path-permissions) inside a monorepo.** [Groups](https://oak.space/oak/oak/docs/groups) get access to a repository, and [path rules](https://oak.space/oak/oak/docs/path-permissions) narrow it folder by folder: who can read, write or own each part. Built-in [encrypted paths](https://oak.space/oak/oak/docs/encrypted-paths) can be used to secure secrets and sensitive info.
- **[Trunk-based development](https://oak.space/oak/oak/docs/branches).** Every branch starts from the latest `main` and lands as one squash merge. `oak commit` checkpoints without a message, and the branch description becomes the merge message. Each task gets its own worktree, so parallel agents don't collide. [Marks](https://oak.space/oak/oak/docs/marks) allow tracking tested or deployed versions while main can move rapidly.
- **[Git interop](https://oak.space/oak/oak/docs/git).** Work on a GitHub repository with `oak clone <git-url>`, convert a checkout with `oak init --import-git`, keep a GitHub repository in step, or write the history out with `oak export`.

## Install

```bash
curl -fsSL https://oak.space/install | sh
```

macOS (Apple Silicon / Intel) and Linux (x86_64 / ARM64). On Windows, in PowerShell:

```powershell
irm https://oak.space/install.ps1 | iex
```

Run `oak upgrade` to update.

## Quick start

```bash
oak login
oak clone acme/app
cd app
oak start "Fix login redirect" --json
cd ../app-fix-login-redirect
# make changes, run tests
oak commit
oak finish --desc-file desc.md --json
```

Land on `main` with `oak merge <branch>`. Teach your agent with `oak skill install`.

## Docs

[`docs/`](https://oak.space/oak/oak/docs) or `oak docs` 

## This repository

- [`cli/`](cli/) — `oak` CLI (`oakvcs-cli`)
- [`core/`](core/) — VCS library (`oakvcs-core`)
- [`server/`](server/) — the oak.space server and web app ([README](server/README.md))
- [`docs/`](docs/) — documentation

```bash
cargo install oakvcs-cli
```

Feedback: `oak feedback -m "..."`, zach@oak.space, or [Discord](https://discord.gg/UUPfUaeDnS).

## License

The CLI and core library are Apache-2.0 ([LICENSE](LICENSE)). The server in
`server/` is AGPL-3.0-only ([server/LICENSE](server/LICENSE)).

The licenses cover the code, not the Oak name or logo.

Report security problems to [root@oak.space](mailto:root@oak.space)
([SECURITY.md](SECURITY.md)).
