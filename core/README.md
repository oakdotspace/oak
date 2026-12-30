# oak-core

Core version-control primitives for [Oak](https://oak.space).

`oak-core` is shared by the Oak CLI and the Oak server. It has no network or
server code, so both sides of a `push`/`pull` use the same content model and
hashing rules. Its only storage is the optional local SQLite repository (the
default `local-repo` feature), which the server leaves off.

## What's in here

- **Content hashing.** BLAKE3 content-addressed object IDs.
- **Content-defined chunking.** [`fastcdc`](https://crates.io/crates/fastcdc)
  splitting for large-file storage and deduplication.
- **Data model.** `Blob`, `Manifest`, `Commit`, `Tree`, `Branch`, and the
  wire types shared between client and server.
- **Diff and merge.** Line-level diffing and 3-way merge helpers.
- **Ignore handling.** `.oakignore` and `.gitignore` pattern matching.

Both the CLI and server build against `oak-core` so they compute the same
on-disk hashes and use the same sync wire format.

## Usage

Published on crates.io as **`oakvcs-core`** (the `oak-core` name was taken),
but the library is imported as `oak_core`:

```toml
[dependencies]
oakvcs-core = "0.140.0"
```

```rust
use oak_core::{Blob, Manifest, Commit};
```

Server-side consumers that only need the data model can skip the local
SQLite repository:

```toml
[dependencies]
oakvcs-core = { version = "0.140.0", default-features = false }
```

## License

Licensed under the [Apache License, Version 2.0](../LICENSE).
