# Oak

Version control for agents.

## What's different

Large companies built their own version control to keep their monorepos
workable: Google's Piper, Meta's Mononoke, OpenAI's Pando, Anthropic's Scion.
Some publish a client, but none offers a server you can run yourself or sign
up for. Oak is open source, client and server, and hosted at oak.space.

- **Scale.** One repository can hold a whole company's code and history. Clone [shallow](docs/sparse-clones.md) or only the folders you need, and keep large files as ordinary files.
- **Access control inside a monorepo.** [Groups](docs/groups.md) get access to a repository, and [path rules](docs/path-permissions.md) narrow it folder by folder: who can read, write or own each part.
- **Trunk-based development.** Every branch starts from the latest `main` and lands as one squash merge. `oak commit` checkpoints without a message, and the branch description becomes the merge message. Each task gets its own worktree, so parallel agents don't collide.
- **Git interop.** Import with `oak clone <git-url>` or `oak init --import-git`, keep a GitHub repository in step, or write the history out with `oak export`. See [git](docs/git.md).

Also: [marks](docs/marks.md) for what's tested and deployed, [encrypted paths](docs/encrypted-paths.md), and `--json` output, a bundled skill and [MCP](docs/mcp.md) for agents.

## Install

```bash
curl -fsSL https://oak.space/install | sh
```

macOS (Apple Silicon / Intel) and Linux x86_64. Linux ARM64 binary: [oak-linux-arm64](https://oak.space/api/releases/latest/linux-arm64). No Windows build yet. Run `oak upgrade` to update.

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

[`docs/`](docs/) · [oak.space/oak/oak/docs](https://oak.space/oak/oak/docs) · `oak docs` · `oak <command> --help`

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
