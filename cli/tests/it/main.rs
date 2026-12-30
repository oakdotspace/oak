//! oak-cli's integration tests, compiled as ONE test binary.
//!
//! Each file here used to be its own `tests/*.rs` target, and every target
//! statically linked oak-cli and oak-core: ~80 links of the same code and ~2 GB
//! of near-identical executables per debug build. One binary links once.
//!
//! Isolation is unchanged under nextest (`cargo nextest run`): every test still
//! runs in its own process. Under plain `cargo test` the files now
//! share one process, so process-global state (env vars, statics) set by
//! one file is visible to the others.
//!
//! Add a new test file by dropping it in this directory and listing it below.

mod access_remote;
mod agent_json;
mod blame;
mod blob_fetch;
mod branch_assessment_robustness;
mod case_renames;
mod clean_guards;
mod clone_admission_token;
mod clone_receipt;
mod close_many;
mod close_many_adversarial;
mod contract_surface;
mod credential_origin_scope;
mod desc_sync;
mod description_ack_fence;
mod description_race;
mod diff_evidence;
mod diff_patch_fidelity;
mod discard_and_status_cache;
mod file_inspect;
mod git_habits;
mod git_interop;
mod git_remote;
mod help_surface;
mod hooks;
mod integration;
mod integrity_clone;
mod integrity_evidence;
mod large_files;
mod late_edits;
mod local_inspection;
mod main_head_stub;
mod materialize;
mod merge_json_framing;
mod metadata_sync_outcomes;
mod name_completion;
mod older_stores;
mod pages_site;
mod paused_pull;
mod pinned_detached_clone;
mod piped_output;
mod pull;
mod pull_receipts;
mod pull_tree_diff;
mod push;
mod push_blob_preload;
mod push_merge_check;
mod qa1_head_only_merge_base;
mod qa_l1_findings;
mod qa_l1_round2;
mod qa_l1_round3;
mod qa_l6_bounds;
mod qa_l7_probe;
mod receipts_identity;
mod reconcile_dirty_merged_branch;
mod redirect;
mod remote_analysis_snapshot;
mod remote_diff_hydration;
mod remote_head_observation;
mod remote_read;
mod repo_credential_precedence;
mod repo_visibility;
mod restore_head;
mod retention;
mod review_evidence_ergonomics;
mod shallow_parent_refresh;
mod show;
mod sparse;
mod sparse_restricted;
mod stalled_server;
mod subdirectory;
mod support;
#[cfg(unix)]
mod terminal_output;
mod tree_merge;
mod undo;
mod unmarked_conflicts;
mod why;
mod windows;
mod worktree_moves;
mod worktree_seed;
mod zero_byte_blobs;
