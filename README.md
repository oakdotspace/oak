# Oak

Version control for agents.

## What's different

Google, Meta, OpenAI and Anthropic built their own version control (Piper,
Mononoke, Pando, Scion) to scale their monorepos. Some publish a client, but none
offers a server you can run yourself or sign up for. Oak is an open source
version control system that you can use on oak.space or host your on your own.

- **[Scale](https://oak.space/oak/oak/docs/benchmarks).** One repository can hold a whole company's code and history. Clone only the files and history you need. Keep large files [as ordinary files](https://oak.space/oak/oak/docs/internals#chunks), rather than pointers or promisors.
- **[Access control](https://oak.space/oak/oak/docs/path-permissions) inside a monorepo.** [Groups](https://oak.space/oak/oak/docs/groups) get access to a repository, and [path rules](https://oak.space/oak/oak/docs/path-permissions) narrow it folder by folder: who can read, write or own each part. Built-in [encrypted paths](https://oak.space/oak/oak/docs/encrypted-paths) can be used for secrets and sensitive info.
- **[Trunk-based development](https://oak.space/oak/oak/docs/branches).** Every branch starts from the latest `main` and lands as one squash merge. `oak commit` checkpoints without a message, and the branch description becomes the merge message. Each task gets its own worktree, so parallel agents don't collide.
- **[Git interop](https://oak.space/oak/oak/docs/git).** Import with `oak clone <git-url>` or `oak init --import-git`, keep a GitHub repository in step, or write the history out with `oak export`.

Also: [marks](https://oak.space/oak/oak/docs/marks) for communicating what's tested and deployed, [encrypted paths](https://oak.space/oak/oak/docs/encrypted-paths), and `--json` output, a bundled skill and [MCP](https://oak.space/oak/oak/docs/mcp) for agents.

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
