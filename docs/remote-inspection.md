# Reading a repository without a clone

`oak ls --remote` and `oak cat --remote` read a repository on the server. They don't change your branch, refs or files, so they work from any checkout of the repository, including a [sparse clone](sparse-clones.md) that doesn't hold the path. Both need `--remote`; there is no local `oak ls`.

The server leaves out what you can't read, as if it didn't exist.

```bash
oak ls --remote                         # the root of main
oak ls --remote src/api --rev my-branch --json
oak cat --remote src/api/mod.rs --rev my-branch
```

## ls

`oak ls --remote [PATH] [--rev REV] [--max-entries N] [--json]` lists one directory. `--rev` is a branch name or a full 64-character commit hash (default `main`). `--max-entries` defaults to 1000, and the JSON says `truncated` when it stopped early.

## cat

`oak cat --remote PATH [--rev REV] [--max-bytes N] [--json]` prints one file, checked against the commit's content hash. A file larger than `--max-bytes` (default 16 MiB) is reported, not printed.

## What is verified

`cat` verifies the bytes it prints. A listing is filtered by the server, not proved, so its JSON says `"verified": false`; `cat` a file when its content matters.

To compare two commits without checking them out, use `oak diff --remote` ([cli](cli.md)).

There is no code search on the server. Clone the repository (`oak clone ORG/REPO --shallow DIR`) and search there.
