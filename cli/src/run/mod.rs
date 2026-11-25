//! What each command does with its parsed arguments. `main.rs` parses, then
//! calls one function here per command.

use std::path::Path;

use super::*;

pub(crate) mod account;
pub(crate) mod branches;
pub(crate) mod hosting;
pub(crate) mod inspect;
pub(crate) mod setup;
pub(crate) mod sync;
pub(crate) mod work;

/// One tokio runtime for all async commands, started when the first one
/// needs it.
pub(crate) type Runtime = std::cell::LazyCell<tokio::runtime::Runtime>;
