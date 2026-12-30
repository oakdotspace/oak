//! Oak CLI library
//!
//! This module exposes CLI command implementations for use in integration tests.

pub mod agent_action;
pub mod atomic_file;
pub mod commands;
pub mod config_dir;
mod content;
pub mod contract;
pub mod crypt_state;
mod dir_listing;
mod early_files;
mod entry_identity;
pub mod file_permissions;
mod git_index;
pub mod http;
pub(crate) mod late_edits;
pub mod materialize;
#[cfg(test)]
mod no_ui_in_tests;
pub mod output;
mod pack_ranges;
mod path_hash;
pub mod pathutil;
mod paused_pull;
mod programs;
pub mod remote_head;
pub mod removed_worktrees;
pub mod resolve;
pub mod system_open;
mod test_waits;
pub(crate) mod transfer;
mod undo;
mod unmarked_conflicts;
mod visible;
pub mod work_state;
pub mod workdir_lock;
pub(crate) mod worktree_seed;
pub mod worktree_update;
