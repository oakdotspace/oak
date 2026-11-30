# Oak

Version control for agents.

## What's different

- **One worktree per task.** `oak start "<summary>"` creates a sibling worktree, branch, and description.
- **No staging area.** `oak commit` checkpoints everything (or the paths you pass).
- **No commit messages.** Describe the branch with `oak desc`; that becomes the merge message.
- **Flat branches.** Every branch comes off server-side `main`; direct pushes to `main` are refused.
- **No hosted CI.** Test locally; move [marks](docs/marks.md) on `main` to track passes and deploys.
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
- [`docs/`](docs/) — documentation

```bash
cargo install oakvcs-cli
```

Feedback: `oak feedback -m "..."`, zach@oak.space, or [Discord](https://discord.gg/UUPfUaeDnS).

## License

Apache-2.0. See [LICENSE](LICENSE).
