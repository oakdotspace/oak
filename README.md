# Oak

Version control for agents.

## What's different

- **One worktree per task.** `oak start "<summary>"` creates a sibling worktree, branch, and description so parallel agents don't collide.
- **Zero-ceremony checkpoints.** Skip staging and per-commit messages — `oak commit` snapshots your changes, and `oak desc` writes the branch description that becomes the merge message.
- **Flat, trunk-based branches.** Every branch starts from latest `main` and lands via server-side squash merge, keeping history linear.
- **Release marks on `main`.** Track what's tested and deployed with folder-scoped [marks](docs/marks.md), automated followers, and rollbacks.
- **Folder permissions & encryption.** [Path rules](docs/path-permissions.md), [sparse views](docs/sparse-clones.md), and client-side [encrypted paths](docs/encrypted-paths.md) in one repo.
- **Built for scripts and agents.** `--json` with `recommended_next_commands`, bundled `oak-vcs` skill (`oak skill install`), and [MCP](docs/mcp.md).
- **Git interop.** Import with `oak init --import-git` or `oak clone <git-url>`; export anytime with `oak export`.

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
