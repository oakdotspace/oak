use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use oak_core::{
    ChangeType, DiffLine, FileChange, FileDiff, FileMode, Hash, Manifest, ManifestEntry,
    MergeConflict, OakError, RenameConfig, Repository, Result, DEFAULT_BRANCH,
};
use serde::Serialize;

use crate::commands::merge_safety;
use crate::commands::triage::{
    apply_checks, derive_branch_triage, guard_dirty_current_worktree, BranchTriageInput,
    BranchTriageJson, ChecksJson, CiEvidence, ContributionState, Mergeability, RecommendedAction,
    TargetRisk, UniqueContributionJson,
};
use crate::output;
use crate::remote_head::{
    self, ObserveOptions, ObservePolicy, RemoteHeadObservation, RemoteHeadSource,
};

#[cfg(test)]
use oak_core::SqliteRepository;

const SCHEMA_VERSION: u32 = crate::work_state::SCHEMA_VERSION;
const MAX_STAT_BYTES: usize = oak_core::MAX_TEXT_DIFF_BYTES;
const IDENTICAL_SAMPLE_LIMIT: usize = 50;

pub(crate) mod hunks;
pub(crate) mod remote_content;
mod remote_endpoint;
pub mod server_review;
pub mod train;

pub use remote_endpoint::remote_endpoint_diff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffMode {
    Tree,
    Contribution,
    NetMerge,
}

impl DiffMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "tree" => Ok(Self::Tree),
            "contribution" => Ok(Self::Contribution),
            "net-merge" => Ok(Self::NetMerge),
            _ => Err(OakError::InvalidArgument(format!(
                "unknown --diff-mode '{value}'; expected tree, contribution, or net-merge"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Contribution => "contribution",
            Self::NetMerge => "net-merge",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_commands_shell_quote_branch_names() {
        let hostile = "x;touch${IFS}pwned";
        let quoted = "'x;touch${IFS}pwned'";
        let commands = merge_next_commands(hostile, false, false, MergeReadiness::Conflicts);
        assert_eq!(
            commands,
            vec![
                format!("oak switch {quoted}"),
                "oak pull".to_string(),
                format!("oak merge {quoted}"),
            ]
        );
        for command in branch_diff_recommendations(hostile, "main", false, DiffMode::Tree)
            .into_iter()
            .chain([review_page_command(hostile, true, true, 10, 20)])
            .chain([diff_page_command(
                hostile,
                "m$(id)",
                false,
                DiffMode::Tree,
                1,
                2,
            )])
        {
            assert!(command.contains(quoted), "{command}");
            assert!(!command.contains(&format!(" {hostile}")), "{command}");
        }
        assert!(
            diff_page_command("b", "m$(id)", false, DiffMode::Tree, 1, 2)
                .contains("--against 'm$(id)'")
        );
        // Plain names are unchanged.
        assert_eq!(
            merge_next_commands("feature-1", true, false, MergeReadiness::Clean),
            vec!["oak merge feature-1".to_string()]
        );
    }

    // ---- fork point / merge base certification on partial graphs -----------

    use crate::commands::merge::merge_base_fixtures as fx;
    use crate::commands::merge::{
        resolve_merge_base_identity_from_heads, MergeBaseIdentity, MergeBaseUnavailable,
    };

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Resolved {
        Base(Hash),
        Unavailable(Vec<Hash>),
        Other(String),
    }

    fn fork_point(repo: &dyn Repository, a: &Hash, b: &Hash) -> Resolved {
        match first_common_ancestor(repo, a, b).unwrap() {
            ForkPointResolution::Found(hash) => Resolved::Base(hash),
            ForkPointResolution::Unavailable { missing } => Resolved::Unavailable(missing),
            ForkPointResolution::None => Resolved::Other("none".into()),
        }
    }

    fn merge_base(repo: &dyn Repository, a: &Hash, b: &Hash) -> Resolved {
        match resolve_merge_base_identity_from_heads(repo, "a", Some(a), None, "b", Some(b))
            .unwrap()
        {
            MergeBaseIdentity::Commit(hash) => Resolved::Base(hash),
            MergeBaseIdentity::Unavailable(MergeBaseUnavailable::IncompleteAncestry {
                missing,
                ..
            }) => Resolved::Unavailable(missing),
            MergeBaseIdentity::Unavailable(other) => Resolved::Other(format!("{other:?}")),
            MergeBaseIdentity::DeclaredRoot => Resolved::Other("declared-root".into()),
        }
    }

    #[test]
    fn fork_point_partial_graph_never_certifies_stale_base_behind_target_gap() {
        let s = fx::squash_revert();
        let (_full_dir, full) = s.graph.materialize(|_| true);
        assert_eq!(fork_point(&full, &s.a1, &s.h), Resolved::Base(s.x.clone()));
        for dropped in [
            vec![s.m[6].clone()],
            std::iter::once(s.r.clone())
                .chain(s.m[..7].iter().cloned())
                .collect::<Vec<_>>(),
        ] {
            let (_dir, partial) = s.graph.materialize(|c| !dropped.contains(&c.hash));
            match fork_point(&partial, &s.a1, &s.h) {
                Resolved::Base(base) => {
                    assert_ne!(base, s.c, "review fork point certified stale base C");
                    assert_eq!(base, s.x);
                }
                Resolved::Unavailable(missing) => {
                    assert!(dropped.iter().any(|d| missing.contains(d)), "{missing:?}")
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// Differential property: on seeded random Oak-shaped DAGs with random
    /// shallow boundaries and holes, the bounded (partial-graph) result of
    /// both resolvers is the complete-graph result or unavailable; the
    /// complete-graph result is a best common ancestor (independent oracle);
    /// and replaying the review hydration loop (fetch the reported gaps,
    /// retry) converges on the complete-graph result.
    #[test]
    fn partial_graph_merge_base_is_full_graph_result_or_unavailable() {
        // 64 seeds keep CI fast; set OAK_MERGE_BASE_PROPERTY_SEEDS for a soak.
        let seeds: u64 = std::env::var("OAK_MERGE_BASE_PROPERTY_SEEDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(64);
        let mut violations: Vec<String> = Vec::new();
        let mut stats = [0usize; 4]; // [pairs, bounded-certified, bounded-unavailable, hydration rounds]
        for seed in 0..seeds {
            let mut rng = fx::Rng::new(0x0a4b_5eed ^ seed);
            let dag = fx::random_oak_dag(&mut rng);
            let (_full_dir, full) = dag.graph.materialize(|_| true);
            let main_head = dag.main.last().unwrap().clone();
            let mut pairs: Vec<(Hash, Hash)> = dag
                .branch_heads
                .iter()
                .map(|head| (head.clone(), main_head.clone()))
                .collect();
            if dag.branch_heads.len() >= 2 {
                let i = rng.below(dag.branch_heads.len());
                let j = rng.below(dag.branch_heads.len());
                pairs.push((dag.branch_heads[i].clone(), dag.branch_heads[j].clone()));
            }
            if let Some(head) = dag.branch_heads.first() {
                pairs.push((main_head.clone(), head.clone()));
            }
            let n = dag.graph.commits.len();
            for (a, b) in pairs {
                stats[0] += 1;
                let best = dag.graph.best_common_ancestors(&a, &b);
                let full_mb = merge_base(&full, &a, &b);
                let full_fp = fork_point(&full, &a, &b);
                if full_mb != full_fp {
                    violations.push(format!(
                        "seed {seed}: full merge base {full_mb:?} != fork point {full_fp:?}"
                    ));
                }
                let Resolved::Base(truth) = full_mb.clone() else {
                    violations.push(format!(
                        "seed {seed}: full graph did not resolve: {full_mb:?}"
                    ));
                    continue;
                };
                if !best.contains(&truth) {
                    violations.push(format!(
                        "seed {seed}: full-graph base {} is not a best common ancestor",
                        truth.short()
                    ));
                }
                // Partial shapes: shallow boundary, random holes, both.
                for variant in 0..3 {
                    let cutoff = if variant != 1 { rng.below(n) } else { 0 };
                    let hole_pct = if variant != 0 {
                        10 + rng.below(30) as u64
                    } else {
                        0
                    };
                    let dropped: std::collections::HashSet<Hash> = dag
                        .graph
                        .commits
                        .iter()
                        .enumerate()
                        .filter(|(i, c)| {
                            c.hash != a && c.hash != b && (*i < cutoff || rng.chance(hole_pct))
                        })
                        .map(|(_, c)| c.hash.clone())
                        .collect();
                    let (_dir, partial) = dag.graph.materialize(|c| !dropped.contains(&c.hash));
                    for (name, bounded) in [
                        ("merge base", merge_base(&partial, &a, &b)),
                        ("fork point", fork_point(&partial, &a, &b)),
                    ] {
                        match &bounded {
                            Resolved::Base(base) if *base == truth => stats[1] += 1,
                            Resolved::Unavailable(_) => stats[2] += 1,
                            other => violations.push(format!(
                                "seed {seed} variant {variant} {name}: bounded {other:?} but full graph {} ({} of {n} rows dropped)",
                                truth.short(),
                                dropped.len()
                            )),
                        }
                    }
                    // Hydration loop convergence (review preparation policy).
                    let rounds = match fx::hydrate_like_review(&dag.graph, &partial, &a, &b, n + 2)
                    {
                        Ok((MergeBaseIdentity::Commit(base), rounds)) => {
                            if base != truth {
                                violations.push(format!(
                                    "seed {seed} variant {variant}: hydration certified {} not {}",
                                    base.short(),
                                    truth.short()
                                ));
                            }
                            rounds
                        }
                        Ok((_, rounds)) => {
                            violations.push(format!(
                                "seed {seed} variant {variant}: hydration did not resolve a commit"
                            ));
                            rounds
                        }
                        Err(error) => {
                            violations.push(format!("seed {seed} variant {variant}: {error}"));
                            0
                        }
                    };
                    stats[3] += rounds;
                }
            }
        }
        eprintln!(
            "pairs={} bounded_certified={} bounded_unavailable={} hydration_rounds={} violations={}",
            stats[0],
            stats[1],
            stats[2],
            stats[3],
            violations.len()
        );
        assert!(
            violations.is_empty(),
            "{} violations; first 10:\n{}",
            violations.len(),
            violations
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        // The property must exercise both outcomes to be meaningful.
        assert!(
            stats[1] > 0 && stats[2] > 0,
            "degenerate coverage: {stats:?}"
        );
    }

    fn manifest_entry(repo: &dyn Repository, path: &str, content: &str) -> (ManifestEntry, Hash) {
        let blob_hash = repo.put_blob(content.as_bytes().to_vec()).unwrap();
        (
            ManifestEntry {
                path: path.to_string(),
                blob_hash: blob_hash.clone(),
                mode: FileMode::Regular,
            },
            blob_hash,
        )
    }

    fn merge_preview(clean: Option<bool>) -> ReviewMergePreviewJson {
        ReviewMergePreviewJson {
            schema_version: SCHEMA_VERSION,
            branch: "remote-feature".to_string(),
            parent: Some("main".to_string()),
            branch_head: Some("branch-head".to_string()),
            parent_head: Some("main-head".to_string()),
            prediction_available: true,
            prediction_method: "three_way_manifest",
            evidence_kind: EVIDENCE_PREDICTED_MERGE,
            clean,
            conflict_file_count: if clean == Some(false) { 1 } else { 0 },
            conflict_files: if clean == Some(false) {
                vec![ConflictFileJson {
                    path: "tracked.txt".to_string(),
                    conflict_type: "content",
                }]
            } else {
                Vec::new()
            },
            changed_file_count: None,
            changed_files: None,
            changed_files_page: None,
            invariant_violations: Some(Vec::new()),
            // A certified block: this helper models an ordinary healthy
            // preview, and a claimed prediction without a block now fails
            // closed as uncertified.
            merge_safety: Some(crate::commands::merge_safety::MergeSafetyJson {
                assessment_kind: "four_tree",
                certified: true,
                verdict: "safe",
                uncertified_cause: None,
                target_head_source: "live_remote_fetch",
                assessed_target: "main".to_string(),
                fetched_target: Some("main".to_string()),
                fetched_target_head: Some("main-head".to_string()),
                fork_base_commit: Some("fork".to_string()),
                branch_head: Some("branch-head".to_string()),
                target_head: Some("main-head".to_string()),
                target_head_observed_at: None,
                invariant_violation_count: 0,
                invariant_violations_sample: Vec::new(),
                overlap_count: 0,
                overlap_paths_sample: Vec::new(),
                reasons: Vec::new(),
                server: None,
            }),
            merge_would_succeed: None,
            merge_lineage_evidence: LineageJson {
                branch_parent: Some("main".to_string()),
                branch_own_head: Some("branch-head".to_string()),
                branch_effective_head: Some("branch-head".to_string()),
                against_head: Some("main-head".to_string()),
                comparison_head: Some("main-head".to_string()),
                comparison_source: "against".to_string(),
                fork_point: Some("fork".to_string()),
                branch_commit_count: 1,
                caveats: Vec::new(),
            },
            caveats: Vec::new(),
            recommended_next_commands: Vec::new(),
        }
    }

    #[test]
    fn remote_conflict_review_recommends_non_destructive_switch() {
        assert_eq!(
            review_recommendations(
                "remote-feature",
                true,
                Some(&merge_preview(Some(false))),
                RecommendedAction::Resolve,
                "oak switch remote-feature",
            ),
            vec![
                "oak switch remote-feature",
                "oak pull",
                "oak merge remote-feature"
            ]
        );
    }

    #[test]
    fn remote_branch_diff_recommends_non_destructive_switch() {
        assert_eq!(
            branch_diff_recommendations("remote-feature", "main", true, DiffMode::Tree),
            vec![
                "oak branch diff remote-feature --remote --against main --diff-mode net-merge --json",
                "oak branch review remote-feature --remote --merge-preview --json",
                "oak switch remote-feature",
            ]
        );
    }

    #[test]
    fn merge_preview_degrades_when_parent_ancestry_is_incomplete() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_merge_parent = Hash("ab".repeat(32));
        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head.clone()),
                Some(missing_merge_parent),
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let preview = local_preview(&repo, "feature");
        assert!(!preview.prediction_available);
        assert_eq!(preview.clean, None);
        assert!(
            preview
                .caveats
                .iter()
                .any(|caveat| caveat.contains("parent ancestry incomplete locally")),
            "expected incomplete ancestry caveat, got {:?}",
            preview.caveats
        );
        assert_eq!(
            preview.recommended_next_commands,
            vec![
                "oak fetch".to_string(),
                "oak merge --dry-run feature --json".to_string()
            ]
        );
    }

    #[test]
    fn merge_preview_degrades_when_no_verified_common_ancestor() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_root_entry, _) = manifest_entry(&repo, "feature-root.txt", "feature root\n");
        let feature_root_manifest = repo.put_manifest(vec![feature_root_entry]).unwrap();
        let feature_root = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_root_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (foreign_root_entry, _) = manifest_entry(&repo, "foreign-root.txt", "foreign root\n");
        let foreign_root_manifest = repo.put_manifest(vec![foreign_root_entry]).unwrap();
        let foreign_root = repo
            .put_commit(
                "other".to_string(),
                None,
                None,
                foreign_root_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(feature_root),
                Some(foreign_root),
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let preview = local_preview(&repo, "feature");
        assert!(!preview.prediction_available);
        assert_eq!(preview.clean, None);
        assert!(
            preview
                .caveats
                .iter()
                .any(|caveat| caveat.contains("No verified common ancestor")),
            "expected no-common-ancestor caveat, got {:?}",
            preview.caveats
        );
    }

    #[test]
    fn merge_preview_degrades_when_parent_head_commit_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        let missing_main_head = Hash("aa".repeat(32));
        repo.set_foreign_keys(false).unwrap();
        repo.set_branch_head("main", &missing_main_head).unwrap();
        repo.set_foreign_keys(true).unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let preview = local_preview(&repo, "feature");
        assert!(!preview.prediction_available);
        assert_eq!(preview.clean, None);
        assert!(
            preview
                .caveats
                .iter()
                .any(|caveat| caveat.contains("snapshot is incomplete locally")),
            "expected missing snapshot caveat, got {:?}",
            preview.caveats
        );
    }

    #[test]
    fn merge_preview_degrades_when_branch_head_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_feature_manifest = Hash("bc".repeat(32));
        let feature_commit = oak_core::Commit::with_timestamp(
            "feature".to_string(),
            Some(main_head.clone()),
            None,
            missing_feature_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let feature_head = feature_commit.hash.clone();
        repo.store_commit(&feature_commit).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let preview = local_preview(&repo, "feature");
        assert!(!preview.prediction_available);
        assert_eq!(preview.clean, None);
        assert!(
            preview
                .caveats
                .iter()
                .any(|caveat| caveat.contains("Branch 'feature' snapshot is incomplete locally")),
            "expected missing branch snapshot caveat, got {:?}",
            preview.caveats
        );
    }

    #[test]
    fn merge_preview_degrades_when_parent_head_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let missing_main_manifest = Hash("bd".repeat(32));
        let main_commit = oak_core::Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_main_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let main_head = main_commit.hash.clone();
        repo.store_commit(&main_commit).unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let preview = local_preview(&repo, "feature");
        assert!(!preview.prediction_available);
        assert_eq!(preview.clean, None);
        assert!(
            preview
                .caveats
                .iter()
                .any(|caveat| caveat.contains("Parent 'main' snapshot is incomplete locally")),
            "expected missing parent snapshot caveat, got {:?}",
            preview.caveats
        );
    }

    #[test]
    fn merge_preview_degrades_when_common_ancestor_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let missing_base_manifest = Hash("cc".repeat(32));
        let base_commit = oak_core::Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_base_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let base_head = base_commit.hash.clone();
        repo.store_commit(&base_commit).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                Some(base_head.clone()),
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let preview = local_preview(&repo, "feature");
        assert!(!preview.prediction_available);
        assert_eq!(preview.clean, None);
        assert!(
            preview
                .caveats
                .iter()
                .any(|caveat| caveat.contains("manifest data is incomplete locally")),
            "expected incomplete manifest caveat, got {:?}",
            preview.caveats
        );
    }

    /// Fixture for modify/modify previews: a base commit on main holds
    /// `core.rs` with `base_content` (plus an untouched bystander file),
    /// then main advances to `parent_content` while `feature` (parented on
    /// the base commit) rewrites it to `branch_content`.
    fn modify_modify_fixture(
        repo: &SqliteRepository,
        base_content: &str,
        branch_content: &str,
        parent_content: &str,
    ) {
        let (untouched, _) = manifest_entry(repo, "untouched.txt", "same\n");
        let (base_entry, _) = manifest_entry(repo, "core.rs", base_content);
        let base_manifest_hash = repo
            .put_manifest(vec![untouched.clone(), base_entry])
            .unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (main_entry, _) = manifest_entry(repo, "core.rs", parent_content);
        let main_manifest_hash = repo
            .put_manifest(vec![untouched.clone(), main_entry])
            .unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                Some(base_head.clone()),
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(repo, "core.rs", branch_content);
        let feature_manifest_hash = repo.put_manifest(vec![untouched, feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
    }

    #[test]
    fn merge_preview_reports_clean_modify_modify_as_modified() {
        // fb-28: branch and main both modified the same file in disjoint
        // regions. The content merge is clean, so the predicted merged tree
        // carries the merged file — changed_files must report it as
        // "modified" with sane counts, not as a deletion of the whole file.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let base = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let branch = "BRANCH1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let parent = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nPARENT8\n";
        modify_modify_fixture(&repo, base, branch, parent);

        let preview = local_preview(&repo, "feature");
        assert!(preview.prediction_available);
        assert_eq!(preview.clean, Some(true));
        assert!(
            preview.conflict_files.is_empty(),
            "disjoint edits must not predict conflicts: {:?}",
            preview.conflict_files
        );
        assert_eq!(preview.changed_file_count, Some(1));
        let file = &preview.changed_files[0];
        assert_eq!(file.path, "core.rs");
        assert_eq!(
            file.status, "modified",
            "clean modify/modify must not be misreported: {file:?}"
        );
        // Relative to main's head the predicted merged tree differs only by
        // the branch's own one-line edit; main's edit is already on the
        // parent side, so nothing close to the whole file is "deleted".
        assert_eq!(file.additions, Some(1));
        assert_eq!(file.deletions, Some(1));
    }

    #[test]
    fn merge_preview_conflicts_are_not_reported_as_deletions() {
        // Overlapping edits: the path belongs in conflict_files and must not
        // leak into changed_files as a phantom deletion.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let base = "line1\nline2\nline3\n";
        let branch = "line1\nBRANCH\nline3\n";
        let parent = "line1\nPARENT\nline3\n";
        modify_modify_fixture(&repo, base, branch, parent);

        let preview = local_preview(&repo, "feature");
        assert!(preview.prediction_available);
        assert_eq!(preview.clean, Some(false));
        assert_eq!(preview.conflict_file_count, 1);
        assert_eq!(preview.conflict_files[0].path, "core.rs");
        assert_eq!(preview.conflict_files[0].conflict_type, "content");
        assert!(
            preview
                .changed_files
                .iter()
                .all(|file| file.path != "core.rs"),
            "predicted-conflict file must not appear in changed_files: {:?}",
            preview.changed_files
        );
        assert_eq!(preview.changed_file_count, Some(0));
    }

    /// Record a verified observation of the local main head, as a fetch a
    /// moment ago would have.
    fn mark_main_fresh(repo: &SqliteRepository) {
        repo.set_metadata(oak_core::MetadataKey::RemoteUrl, "http://127.0.0.1:1")
            .unwrap();
        let head = repo.get_branch_head("main").unwrap();
        crate::remote_head::record_verified(repo, head.as_ref());
    }

    /// The preview a command with no network produces: main as on record.
    fn local_preview(repo: &SqliteRepository, branch: &str) -> MergePreviewJson {
        merge_preview_for_branch(repo, branch, &remote_head::on_record(repo).unwrap()).unwrap()
    }

    /// The preview a command produces after verifying main against the
    /// remote in this invocation and finding the local head current.
    fn verified_preview(repo: &SqliteRepository, branch: &str) -> MergePreviewJson {
        let target = RemoteHeadObservation {
            branch: "main".to_string(),
            head: repo.get_branch_head("main").unwrap(),
            observed_at: Some(1),
            source: RemoteHeadSource::VerifiedRemote,
        };
        merge_preview_for_branch(repo, branch, &target).unwrap()
    }

    /// fb-650: no recommendation computed for a branch may act on whatever
    /// branch is current. Every command names the branch, is the
    /// branch-independent `oak fetch`, or is an `oak pull` that either runs
    /// on the branch or follows an explicit switch to it.
    #[test]
    fn every_merge_next_command_names_its_branch() {
        let readiness = [
            MergeReadiness::Violation,
            MergeReadiness::Clean,
            MergeReadiness::Conflicts,
            MergeReadiness::Uncertified {
                repair_history: false,
                conflicts: false,
            },
            MergeReadiness::Uncertified {
                repair_history: true,
                conflicts: false,
            },
            MergeReadiness::Uncertified {
                repair_history: false,
                conflicts: true,
            },
            MergeReadiness::Uncertified {
                repair_history: true,
                conflicts: true,
            },
        ];
        for readiness in readiness {
            for on_branch in [true, false] {
                for remote in [true, false] {
                    let commands = merge_next_commands("topic", on_branch, remote, readiness);
                    assert!(!commands.is_empty(), "{readiness:?}");
                    let mut switched = on_branch;
                    for command in &commands {
                        let names_branch = command.split_whitespace().any(|part| part == "topic");
                        match command.as_str() {
                            "oak fetch" => {}
                            "oak pull" => assert!(
                                switched,
                                "{readiness:?} on_branch={on_branch}: pull before switch: {commands:?}"
                            ),
                            _ => assert!(
                                names_branch,
                                "{readiness:?} on_branch={on_branch} remote={remote}: \
                                 branch-less command {command:?} in {commands:?}"
                            ),
                        }
                        if command == "oak switch topic" {
                            switched = true;
                        }
                    }
                    let merges = commands
                        .iter()
                        .any(|command| command.starts_with("oak merge topic"));
                    assert_eq!(
                        merges,
                        matches!(readiness, MergeReadiness::Clean | MergeReadiness::Conflicts),
                        "only a certified prediction recommends the merge: {commands:?}"
                    );
                }
            }
        }
    }

    /// fb-629: a main verified by an *earlier* command — however recently —
    /// is cached evidence. It keeps its `fresh_local` label and no longer
    /// certifies; only this invocation's own verification does.
    #[test]
    fn a_recently_fetched_main_is_cached_evidence_and_never_certifies() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        intentional_deletion_fixture(&repo);
        mark_main_fresh(&repo);

        let preview = local_preview(&repo, "feature");
        let safety = preview.merge_safety.as_ref().unwrap();
        assert_eq!(safety.target_head_source, "fresh_local");
        assert!(!safety.certified);
        assert_eq!(safety.verdict, "uncertified");
        assert_eq!(safety.uncertified_cause, Some("cached_local_target"));
        assert!(safety.target_head_observed_at.is_some());
        assert_eq!(
            preview.recommended_next_commands,
            vec!["oak merge --dry-run feature --json".to_string()],
            "the recommendation is the command that verifies the target head"
        );

        // A failed verification is reported as such, with the reason.
        let target = RemoteHeadObservation {
            source: RemoteHeadSource::Unverified {
                error: "connection refused".to_string(),
            },
            ..remote_head::on_record(&repo).unwrap()
        };
        let preview = merge_preview_for_branch(&repo, "feature", &target).unwrap();
        let safety = preview.merge_safety.as_ref().unwrap();
        assert!(!safety.certified);
        assert!(safety
            .reasons
            .iter()
            .any(|reason| reason.contains("connection refused")));
    }

    /// main: base commit (kept.rs + removed.rs), then advances by adding
    /// new_on_main.rs. feature forks at the base commit and intentionally
    /// deletes removed.rs.
    fn intentional_deletion_fixture(repo: &SqliteRepository) {
        let (kept, _) = manifest_entry(repo, "kept.rs", "kept\n");
        let (removed, _) = manifest_entry(repo, "removed.rs", "removed\n");
        let base_manifest_hash = repo
            .put_manifest(vec![kept.clone(), removed.clone()])
            .unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (new_on_main, _) = manifest_entry(repo, "new_on_main.rs", "added after fork\n");
        let main_manifest_hash = repo
            .put_manifest(vec![kept.clone(), removed, new_on_main])
            .unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                Some(base_head.clone()),
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let feature_manifest_hash = repo.put_manifest(vec![kept]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();
    }

    #[test]
    fn merge_preview_certifies_intentional_deletion_against_fresh_target() {
        // fb-105 category 2: the branch deleted a file the target has not
        // touched since the fork — a valid contribution, no violation, and
        // the target-only new file survives into the predicted result.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        intentional_deletion_fixture(&repo);
        let preview = verified_preview(&repo, "feature");
        assert_eq!(preview.clean, Some(true));
        assert_eq!(preview.invariant_violations, Some(Vec::new()));
        let safety = preview.merge_safety.as_ref().unwrap();
        assert!(safety.certified);
        assert_eq!(safety.verdict, "safe");
        assert_eq!(safety.target_head_source, "live_remote_fetch");
        assert!(safety.target_head_observed_at.is_some());
        assert_eq!(safety.assessed_target, "main");
        assert_eq!(safety.invariant_violation_count, 0);
        let deletion = preview
            .changed_files
            .iter()
            .find(|file| file.path == "removed.rs")
            .expect("intentional deletion appears in changed_files");
        assert_eq!(deletion.status, "deleted");
        assert_eq!(deletion.merge_safety, Some("branch_change"));
        assert!(
            preview
                .changed_files
                .iter()
                .all(|file| file.path != "new_on_main.rs"),
            "target-only file must survive the predicted merge: {:?}",
            preview.changed_files
        );
        assert_eq!(preview.recommended_next_commands, vec!["oak merge feature"]);
    }

    #[test]
    fn merge_preview_marks_both_sides_changed_as_overlap_warning() {
        // fb-105 category 3: both sides changed the same file since the
        // fork; the clean content merge is allowed but flagged as overlap.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let base = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let branch = "BRANCH1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let parent = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nPARENT8\n";
        modify_modify_fixture(&repo, base, branch, parent);
        let preview = verified_preview(&repo, "feature");
        assert_eq!(preview.clean, Some(true));
        assert_eq!(preview.invariant_violations, Some(Vec::new()));
        let safety = preview.merge_safety.as_ref().unwrap();
        assert_eq!(safety.verdict, "safe");
        assert_eq!(safety.overlap_count, 1);
        assert_eq!(safety.overlap_paths_sample, vec!["core.rs".to_string()]);
        let file = &preview.changed_files[0];
        assert_eq!(file.path, "core.rs");
        assert_eq!(file.merge_safety, Some("overlap"));
        assert!(
            safety
                .reasons
                .iter()
                .any(|reason| reason.contains("core.rs") && reason.contains("both sides")),
            "overlap reason must name the file: {:?}",
            safety.reasons
        );
    }

    #[test]
    fn merge_preview_refuses_to_certify_against_stale_local_target() {
        // fb-105 stale-local-target fixture: without a verified-fresh local
        // main the preview must say so and refuse to certify — never
        // silently classify against a possibly stale target head.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        intentional_deletion_fixture(&repo);
        // No MainLastCheckedAt metadata: local main is unverified.

        let preview = local_preview(&repo, "feature");
        assert_eq!(preview.clean, Some(true));
        let safety = preview.merge_safety.as_ref().unwrap();
        assert!(!safety.certified);
        assert_eq!(safety.verdict, "uncertified");
        assert_eq!(safety.uncertified_cause, Some("stale_local_target"));
        assert_eq!(safety.target_head_source, "stale_local");
        assert!(
            safety
                .reasons
                .iter()
                .any(|reason| reason.contains("refusing to certify")),
            "stale target must be named explicitly: {:?}",
            safety.reasons
        );
        assert_eq!(
            preview.recommended_next_commands,
            vec!["oak merge --dry-run feature --json"],
            "an uncertified preview must steer to the verifying dry run, not straight to merge"
        );
    }

    /// True when a recommended command would actually perform a merge, as
    /// opposed to previewing one. `oak merge --dry-run --json` is a
    /// read-only prediction and is exactly what an uncertified verdict is
    /// supposed to steer back to, so a plain `contains("oak merge")` check
    /// cannot express the invariant.
    fn is_merge_executing(command: &str) -> bool {
        (command == "oak merge" || command.starts_with("oak merge "))
            && !command.contains("--dry-run")
    }

    #[test]
    fn uncertified_conflicted_preview_never_recommends_merge() {
        // fb-105 fail-closed regression: the uncertified-AND-conflicted
        // cell. A stale local target (no MainLastCheckedAt) plus predicted
        // conflicts used to recommend `oak fetch` / `oak pull` / `oak
        // merge` — an actual merge over a prediction that nothing
        // authoritative certified. Refresh, reconcile, then dry-run again.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let base = "line1\nline2\nline3\n";
        let branch = "line1\nBRANCH\nline3\n";
        let parent = "line1\nPARENT\nline3\n";
        modify_modify_fixture(&repo, base, branch, parent);
        // No MainLastCheckedAt metadata: local main is unverified.

        let preview = local_preview(&repo, "feature");
        assert_eq!(preview.clean, Some(false), "the fixture must conflict");
        let safety = preview.merge_safety.as_ref().unwrap();
        assert!(!safety.certified);
        assert_eq!(safety.verdict, "uncertified");
        assert_eq!(safety.uncertified_cause, Some("stale_local_target"));
        assert_eq!(
            preview.recommended_next_commands,
            vec![
                "oak switch feature",
                "oak pull",
                "oak merge --dry-run feature --json"
            ],
            "uncertified + conflicted must re-run the dry run, never merge"
        );
        assert!(
            !preview
                .recommended_next_commands
                .iter()
                .any(|command| is_merge_executing(command)),
            "an uncertified preview must not recommend any merge-executing command: {:?}",
            preview.recommended_next_commands
        );
    }

    #[test]
    fn uncertified_preview_never_recommends_merge_for_any_clean_shape() {
        // Generalization of the assertion above over the whole uncertified
        // table: certified=false crossed with clean ∈ {true, false,
        // unknown}, driven through the real preview builder. Every cell
        // must steer back to a dry run; none may execute a merge.
        for (base, branch, parent, expected_clean) in [
            // Disjoint edits: clean content merge, still uncertified.
            (
                "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
                "BRANCH1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
                "line1\nline2\nline3\nline4\nline5\nline6\nline7\nPARENT8\n",
                Some(true),
            ),
            // Overlapping edits: predicted conflict, uncertified.
            (
                "line1\nline2\nline3\n",
                "line1\nBRANCH\nline3\n",
                "line1\nPARENT\nline3\n",
                Some(false),
            ),
        ] {
            let temp = tempfile::TempDir::new().unwrap();
            let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
            modify_modify_fixture(&repo, base, branch, parent);
            // No MainLastCheckedAt metadata: local main is unverified.

            let preview = local_preview(&repo, "feature");
            assert_eq!(preview.clean, expected_clean);
            assert!(!preview.merge_safety.as_ref().unwrap().certified);
            assert!(
                !preview
                    .recommended_next_commands
                    .iter()
                    .any(|command| is_merge_executing(command)),
                "uncertified (clean={expected_clean:?}) must not recommend a merge: {:?}",
                preview.recommended_next_commands
            );
            assert_eq!(
                preview.recommended_next_commands.last().map(String::as_str),
                Some("oak merge --dry-run feature --json"),
                "every uncertified shape must end on a dry run: {:?}",
                preview.recommended_next_commands
            );
        }
    }

    #[test]
    fn live_target_fetch_certifies_without_local_freshness_metadata() {
        // The checkout-free --remote review path fetches the target head
        // live; that authority certifies even without MainLastCheckedAt —
        // but only when the fetch covered exactly the assessed target at
        // exactly the assessed head.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        intentional_deletion_fixture(&repo);
        let main_head = repo.get_branch_head("main").unwrap().unwrap();

        let preview = merge_preview_for_branch_from(
            &repo,
            "feature",
            &merge_safety::TargetDataOrigin::LiveFetched {
                target: "main",
                head: Some(&main_head),
            },
        )
        .unwrap();
        let safety = preview.merge_safety.as_ref().unwrap();
        assert!(safety.certified);
        assert_eq!(safety.verdict, "safe");
        assert_eq!(safety.target_head_source, "live_remote_fetch");
        assert_eq!(safety.fetched_target.as_deref(), Some("main"));
        assert_eq!(safety.fetched_target_head, Some(main_head.to_string()));
    }

    #[test]
    fn live_fetch_of_other_target_does_not_certify_recorded_parent() {
        // fb-105 authority binding: the caller fetched --against some other
        // branch, but the preview assesses the branch's RECORDED PARENT
        // (main). The fetch's authority must not transfer — uncertified
        // with an explicit mismatch, never a false live_remote_fetch.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        intentional_deletion_fixture(&repo);
        let other_head = Hash("dd".repeat(32));

        let preview = merge_preview_for_branch_from(
            &repo,
            "feature",
            &merge_safety::TargetDataOrigin::LiveFetched {
                target: "release-branch",
                head: Some(&other_head),
            },
        )
        .unwrap();
        let safety = preview.merge_safety.as_ref().unwrap();
        assert!(!safety.certified);
        assert_eq!(safety.verdict, "uncertified");
        assert_eq!(safety.uncertified_cause, Some("target_authority_mismatch"));
        assert_eq!(safety.target_head_source, "live_fetch_mismatch");
        assert_eq!(safety.assessed_target, "main");
        assert_eq!(safety.fetched_target.as_deref(), Some("release-branch"));
        assert!(
            safety
                .reasons
                .iter()
                .any(|reason| reason.contains("target authority mismatch")
                    && reason.contains("release-branch")),
            "mismatch must be named: {:?}",
            safety.reasons
        );
        assert!(
            !preview
                .recommended_next_commands
                .iter()
                .any(|command| command == "oak merge"),
            "an uncertified preview must not recommend a bare merge: {:?}",
            preview.recommended_next_commands
        );
    }

    fn preview_with_violation(path: &str) -> MergePreviewJson {
        MergePreviewJson {
            schema_version: SCHEMA_VERSION,
            branch: "feature".to_string(),
            parent: Some("main".to_string()),
            branch_head: Some("bb".repeat(32)),
            parent_head: Some("cc".repeat(32)),
            prediction_available: true,
            prediction_method: "local_manifest_three_way",
            clean: Some(true),
            target_risk: TargetRisk::None,
            conflict_file_count: 0,
            conflict_files: Vec::new(),
            changed_file_count: Some(1),
            changed_files: Vec::new(),
            invariant_violations: Some(vec![path.to_string()]),
            merge_safety: Some(merge_safety::MergeSafetyJson {
                assessment_kind: "four_tree",
                certified: false,
                verdict: "do_not_merge",
                uncertified_cause: None,
                target_head_source: "live_remote_fetch",
                assessed_target: "main".to_string(),
                fetched_target: Some("main".to_string()),
                fetched_target_head: Some("cc".repeat(32)),
                fork_base_commit: Some("aa".repeat(32)),
                branch_head: Some("bb".repeat(32)),
                target_head: Some("cc".repeat(32)),
                target_head_observed_at: None,
                invariant_violation_count: 1,
                invariant_violations_sample: vec![path.to_string()],
                overlap_count: 0,
                overlap_paths_sample: Vec::new(),
                reasons: vec![format!("merge invariant violation: '{path}' ...")],
                server: None,
            }),
            merge_would_succeed: Some(false),
            merge_lineage_evidence: LineageJson {
                branch_parent: Some("main".to_string()),
                branch_own_head: None,
                branch_effective_head: None,
                against_head: None,
                comparison_head: None,
                comparison_source: "test".to_string(),
                fork_point: Some("aa".repeat(32)),
                branch_commit_count: 1,
                caveats: Vec::new(),
            },
            caveats: Vec::new(),
            recommended_next_commands: Vec::new(),
        }
    }

    #[test]
    fn triage_turns_invariant_violation_into_do_not_merge() {
        // A predicted invariant violation must produce an explicit blocking
        // verdict: recommendation do_not_merge, reason naming the file and
        // the tree evidence, and vcs_merge_safe forced to false even though
        // the prediction itself reported "clean".
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let (entry, _) = manifest_entry(&repo, "kept.rs", "kept\n");
        let branch_manifest = Manifest::new(vec![entry.clone()]);
        let against_manifest = Manifest::new(vec![entry]);
        let preview = preview_with_violation("src/new_module.rs");

        let changes: Vec<FileChange> = Vec::new();
        let triage = derive_branch_triage(
            &repo,
            BranchTriageInput {
                branch: "feature",
                remote: false,
                branch_commit_count: 1,
                changed_files: &changes,
                branch_manifest: &branch_manifest,
                against_manifest: &against_manifest,
                missing_blob_paths: &[],
                local_snapshot_missing: false,
                against_head_missing: false,
                merge_preview: &preview,
            },
        )
        .unwrap();

        assert_eq!(triage.recommended_action, RecommendedAction::DoNotMerge);
        assert!(
            triage.reason.contains("merge_invariant_violation")
                && triage.reason.contains("src/new_module.rs")
                && triage.reason.contains("fork_base="),
            "reason must name the file and tree evidence: {}",
            triage.reason
        );
        assert_eq!(triage.vcs_merge_safe, Some(false));
        assert!(!triage.merge_allowed);
        assert_eq!(
            review_recommendations(
                "feature",
                false,
                None,
                RecommendedAction::DoNotMerge,
                "oak branch review feature --merge-preview --json",
            ),
            vec!["oak branch review feature --merge-preview --json"]
        );
    }

    fn preview_uncertified_clean(cause: &'static str) -> MergePreviewJson {
        let mut preview = preview_with_violation("unused.rs");
        preview.invariant_violations = Some(Vec::new());
        let safety = preview.merge_safety.as_mut().unwrap();
        safety.certified = false;
        safety.verdict = "uncertified";
        safety.uncertified_cause = Some(cause);
        safety.target_head_source = "stale_local";
        safety.invariant_violation_count = 0;
        safety.invariant_violations_sample = Vec::new();
        safety.reasons = vec!["refusing to certify".to_string()];
        preview
    }

    #[test]
    fn triage_fails_closed_on_uncertified_prediction() {
        // fb-105 fail-closed: a clean-but-uncertified prediction must never
        // surface as merge-safe — vcs_merge_safe: false, no
        // validate_then_merge, and recommendations steer through a fetch
        // instead of `oak merge`.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let (kept, _) = manifest_entry(&repo, "kept.rs", "kept\n");
        let (changed, _) = manifest_entry(&repo, "feat.rs", "branch\n");
        let branch_manifest = Manifest::new(vec![kept.clone(), changed]);
        let against_manifest = Manifest::new(vec![kept]);
        let preview = preview_uncertified_clean("stale_local_target");

        let changes = vec![FileChange {
            path: "feat.rs".to_string(),
            change_type: ChangeType::Added,
            old_blob_hash: None,
            new_blob_hash: Some(branch_manifest.get("feat.rs").unwrap().blob_hash.clone()),
            old_path: None,
            old_mode: None,
            new_mode: Some(FileMode::Regular),
        }];
        let triage = derive_branch_triage(
            &repo,
            BranchTriageInput {
                branch: "feature",
                remote: false,
                branch_commit_count: 1,
                changed_files: &changes,
                branch_manifest: &branch_manifest,
                against_manifest: &against_manifest,
                missing_blob_paths: &[],
                local_snapshot_missing: false,
                against_head_missing: false,
                merge_preview: &preview,
            },
        )
        .unwrap();

        assert_ne!(
            triage.recommended_action,
            RecommendedAction::ValidateThenMerge,
            "uncertified must never earn validate_then_merge"
        );
        assert_eq!(triage.recommended_action, RecommendedAction::Review);
        assert_eq!(
            triage.vcs_merge_safe,
            Some(false),
            "uncertified must fail closed, not report merge-safe"
        );
        assert!(
            triage.reason.contains("merge_safety_uncertified")
                && triage.reason.contains("stale_local_target"),
            "reason must state certification was not possible and why: {}",
            triage.reason
        );

        // Recommendations from the review surface steer to fetch, never to
        // `oak merge`.
        let review_preview = review_merge_preview_json(
            preview_uncertified_clean("stale_local_target"),
            &[],
            None,
            0,
            None,
        );
        let commands = review_recommendations(
            "feature",
            false,
            Some(&review_preview),
            triage.recommended_action,
            "oak branch review feature --merge-preview --json",
        );
        // fb-338: never a mutating `oak fetch` as the default; with no
        // remote configured nothing can add evidence, so nothing is named.
        assert!(commands.is_empty(), "{commands:?}");
        let configured = review_recommendations_with_remote(
            "feature",
            false,
            true,
            Some(&review_preview),
            triage.recommended_action,
            "oak branch review feature --merge-preview --json",
        );
        assert_eq!(
            configured,
            vec!["oak merge --dry-run feature --json".to_string()]
        );
        assert!(
            !commands.iter().any(|command| command.contains("oak merge")),
            "uncertified recommendations must never include a merge: {commands:?}"
        );
    }

    /// A preview that claims a prediction ran (`prediction_available:
    /// true`, `clean: Some(true)`) but carries no merge_safety block at
    /// all. Real previews always attach the block; only a fixture (or a
    /// future regression) can produce this shape — which is exactly why it
    /// must fail closed.
    fn preview_claimed_without_safety_block() -> MergePreviewJson {
        let mut preview = preview_with_violation("unused.rs");
        preview.invariant_violations = None;
        preview.merge_safety = None;
        preview
    }

    #[test]
    fn triage_fails_closed_when_claimed_prediction_has_no_safety_block() {
        // fb-105 hardening: prediction_available: true with an ABSENT
        // merge_safety block must never be inferred as certified safe —
        // vcs_merge_safe: false, uncertified review verdict, and no merge
        // recommendation anywhere.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let (kept, _) = manifest_entry(&repo, "kept.rs", "kept\n");
        let (changed, _) = manifest_entry(&repo, "feat.rs", "branch\n");
        let branch_manifest = Manifest::new(vec![kept.clone(), changed]);
        let against_manifest = Manifest::new(vec![kept]);
        let preview = preview_claimed_without_safety_block();
        assert!(preview.prediction_available);
        assert!(preview.merge_safety.is_none());

        let changes = vec![FileChange {
            path: "feat.rs".to_string(),
            change_type: ChangeType::Added,
            old_blob_hash: None,
            new_blob_hash: Some(branch_manifest.get("feat.rs").unwrap().blob_hash.clone()),
            old_path: None,
            old_mode: None,
            new_mode: Some(FileMode::Regular),
        }];
        let triage = derive_branch_triage(
            &repo,
            BranchTriageInput {
                branch: "feature",
                remote: false,
                branch_commit_count: 1,
                changed_files: &changes,
                branch_manifest: &branch_manifest,
                against_manifest: &against_manifest,
                missing_blob_paths: &[],
                local_snapshot_missing: false,
                against_head_missing: false,
                merge_preview: &preview,
            },
        )
        .unwrap();

        assert_eq!(
            triage.vcs_merge_safe,
            Some(false),
            "absent merge_safety block with a claimed prediction must fail closed"
        );
        assert_ne!(
            triage.recommended_action,
            RecommendedAction::ValidateThenMerge
        );
        assert_eq!(triage.recommended_action, RecommendedAction::Review);
        assert!(
            triage.reason.contains("merge_safety_uncertified")
                && triage.reason.contains("merge_safety_block_missing"),
            "review-surface verdict must state the uncertified cause: {}",
            triage.reason
        );

        // The recommendation surface also refuses to steer to a merge.
        let review_preview =
            review_merge_preview_json(preview_claimed_without_safety_block(), &[], None, 0, None);
        let commands = review_recommendations(
            "feature",
            false,
            Some(&review_preview),
            triage.recommended_action,
            "oak branch review feature --merge-preview --json",
        );
        // fb-338: never a mutating `oak fetch` as the default; with no
        // remote configured nothing can add evidence, so nothing is named.
        assert!(commands.is_empty(), "{commands:?}");
        let configured = review_recommendations_with_remote(
            "feature",
            false,
            true,
            Some(&review_preview),
            triage.recommended_action,
            "oak branch review feature --merge-preview --json",
        );
        assert_eq!(
            configured,
            vec!["oak merge --dry-run feature --json".to_string()]
        );
        assert!(
            !commands.iter().any(|command| command.contains("oak merge")),
            "absent-block preview must never yield a merge recommendation: {commands:?}"
        );
    }

    #[test]
    fn review_verdict_cannot_be_overridden_by_a_clean_certified_preview() {
        let preview = merge_preview(Some(true));
        for action in [RecommendedAction::Review, RecommendedAction::Unknown] {
            for remote in [false, true] {
                let command = "oak branch review feature --merge-preview --json";
                assert_eq!(
                    review_recommendations("feature", remote, Some(&preview), action, command),
                    vec![command.to_string()],
                );
            }
        }
    }

    #[test]
    fn review_recommendations_never_merge_for_any_uncertified_shape() {
        // fb-105 fail-closed, generalized across every NOT-POSITIVELY-
        // CERTIFIED shape: an explicit uncertified verdict, a claimed
        // prediction whose merge_safety block is absent, and a preview
        // where no prediction ran at all (`prediction_available: false`,
        // no block, no violation list — the ordinary partially-fetched
        // repo). Crossed with clean in {true, false, unknown} x every
        // triage action that reaches the preview-gated logic x
        // local/--remote. No cell may recommend a command that merges.
        //
        // The no_prediction shape is the one the old "not uncertified"
        // test let through: it is not an uncertified *verdict*, it is the
        // absence of any verdict, which is weaker evidence, not stronger.
        for clean in [Some(true), Some(false), None] {
            let mut explicit = merge_preview(clean);
            let safety = explicit.merge_safety.as_mut().unwrap();
            safety.certified = false;
            safety.verdict = "uncertified";
            safety.uncertified_cause = Some("stale_local_target");
            safety.target_head_source = "stale_local";

            let mut absent_block = merge_preview(clean);
            absent_block.merge_safety = None;

            // Deliberately keeps the loop's `clean` value, including
            // `Some(true)`: a preview that claims a clean merge while
            // admitting no prediction ran must still never merge.
            let mut no_prediction = merge_preview(clean);
            no_prediction.prediction_available = false;
            no_prediction.merge_safety = None;
            no_prediction.invariant_violations = None;

            for (shape_name, preview) in [
                ("explicit", &explicit),
                ("absent_block", &absent_block),
                ("no_prediction", &no_prediction),
            ] {
                for action in [
                    RecommendedAction::ValidateThenMerge,
                    RecommendedAction::Resolve,
                    RecommendedAction::Review,
                    RecommendedAction::Unknown,
                ] {
                    for remote in [false, true] {
                        let commands = review_recommendations(
                            "remote-feature",
                            remote,
                            Some(preview),
                            action,
                            "oak branch review remote-feature --merge-preview --json",
                        );
                        assert!(
                            !commands.iter().any(|command| is_merge_executing(command)),
                            "uncertified ({shape_name}, clean={clean:?}, action={action:?}, \
                             remote={remote}) must never recommend a merge: {commands:?}"
                        );
                        // Never the identical command (a remote re-run
                        // cannot acquire more) and never a bare `oak fetch`.
                        let expected = if remote {
                            "# bounded remote evidence could not certify this merge; \
                             `oak fetch` performs a full ancestry walk and updates local \
                             refs, after which run: oak branch review remote-feature \
                             --merge-preview --json"
                        } else {
                            ""
                        };
                        let expected: Vec<String> = if expected.is_empty() {
                            Vec::new()
                        } else {
                            vec![expected.to_string()]
                        };
                        assert_eq!(
                            commands, expected,
                            "uncertified ({shape_name}, clean={clean:?}, action={action:?}, \
                             remote={remote}) must steer through a fetch and a re-review"
                        );
                    }
                }
            }
        }
    }

    /// `branch_lineage` (what fork-base callers — status --json, `oak diff
    /// --branch`, `oak owners --branch`, the status fingerprint — resolve
    /// through) probes each side's commit and root tree instead of flattening
    /// it. This pins exactly which "incomplete locally" caveats survive that:
    /// a missing commit or root tree is still reported, identically to
    /// `branch_comparison`; a directory missing below the root is not, since
    /// only a full flatten finds it. Merge prediction and `merge --dry-run`
    /// keep using `branch_comparison`, so they still see the deep gap.
    #[test]
    fn branch_lineage_keeps_shallow_incomplete_caveats_and_drops_deep_ones() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let commit = |branch: &str, parent: Option<&Hash>, manifest: Hash| {
            repo.put_commit(
                branch.to_string(),
                parent.cloned(),
                None,
                manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap()
        };

        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let (nested, _) = manifest_entry(&repo, "dir/sub/x.txt", "x\n");
        let base_tree = repo
            .put_manifest(vec![base_entry.clone(), nested.clone()])
            .unwrap();
        let base = commit("main", None, base_tree.clone());
        let (other, _) = manifest_entry(&repo, "other.txt", "other\n");
        let other_tree = repo.put_manifest(vec![base_entry.clone(), other]).unwrap();
        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_tree = repo
            .put_manifest(vec![base_entry.clone(), nested, feature_entry])
            .unwrap();
        let feature = commit("feature", Some(&base), feature_tree);

        // Main moved on; of its new snapshot only the root tree is stored.
        let (moved, _) = manifest_entry(&repo, "dir/sub/y.txt", "y\n");
        let built = oak_core::build_tree(&[base_entry, moved]).unwrap();
        let root = built
            .trees
            .iter()
            .find(|tree| tree.hash == built.root_hash)
            .unwrap();
        repo.store_tree(root).unwrap();
        let main_missing_subtree = commit("main", Some(&base), built.root_hash.clone());
        let main_missing_root = commit("main", Some(&base), Hash("ab".repeat(32)));
        let main_missing_commit = commit("main", Some(&base), other_tree);
        let feature_missing_root = commit("feature", Some(&base), Hash("ef".repeat(32)));

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        let both = |main_head: &Hash, feature_head: &Hash| {
            repo.set_branch_head("main", main_head).unwrap();
            repo.set_branch_head("feature", feature_head).unwrap();
            if main_head == &main_missing_commit {
                // The head row outlives its commit, as after a partial fetch.
                let raw = rusqlite::Connection::open(temp.path().join("oak.db")).unwrap();
                raw.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
                raw.execute("DELETE FROM commits WHERE hash = ?1", [main_head.as_str()])
                    .unwrap();
            }
            (
                branch_comparison(&repo, "feature", "main").unwrap(),
                branch_lineage(&repo, "feature", "main").unwrap(),
            )
        };
        const AGAINST: &str = "Comparison head for branch 'main' is incomplete locally";
        const BRANCH: &str = "Branch 'feature' snapshot is incomplete locally";
        let mentions =
            |caveats: &[String], needle: &str| caveats.iter().any(|c| c.contains(needle));

        // Intact: nothing to report either way.
        let (full, lineage) = both(&base, &feature);
        assert!(full.caveats.is_empty(), "{:?}", full.caveats);
        assert!(lineage.caveats.is_empty(), "{:?}", lineage.caveats);
        assert_eq!(lineage.fork_point, Some(base.clone()));

        // A directory missing below the root: only the full flatten sees it.
        let (full, lineage) = both(&main_missing_subtree, &feature);
        assert!(mentions(&full.caveats, AGAINST), "{:?}", full.caveats);
        assert!(!full.comparison_snapshot_available);
        assert!(lineage.caveats.is_empty(), "{:?}", lineage.caveats);
        assert!(lineage.comparison_snapshot_available);
        assert_eq!(lineage.fork_point, full.fork_point);
        assert_eq!(lineage.fork_point, Some(base.clone()));

        // Missing root tree, on either side: reported identically.
        let (full, lineage) = both(&main_missing_root, &feature);
        assert!(mentions(&lineage.caveats, AGAINST), "{:?}", lineage.caveats);
        assert_eq!(lineage.caveats, full.caveats);
        assert!(!lineage.comparison_snapshot_available);
        assert_eq!(lineage.fork_point, full.fork_point);

        let (full, lineage) = both(&base, &feature_missing_root);
        assert!(mentions(&lineage.caveats, BRANCH), "{:?}", lineage.caveats);
        assert_eq!(lineage.caveats, full.caveats);
        assert!(!lineage.branch_snapshot_available);

        // Missing commit: reported identically (with the lineage caveat too).
        let (full, lineage) = both(&main_missing_commit, &feature);
        assert!(mentions(&lineage.caveats, AGAINST), "{:?}", lineage.caveats);
        assert_eq!(lineage.caveats, full.caveats);
        assert_eq!(lineage.fork_point, full.fork_point);
        assert_eq!(lineage.fork_point, None);
    }

    #[test]
    fn net_merge_diff_degrades_when_ancestry_is_incomplete() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let base_manifest_hash = repo.put_manifest(vec![base_entry.clone()]).unwrap();
        let base_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_merge_parent = Hash("cd".repeat(32));
        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![base_entry, feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head.clone()),
                Some(missing_merge_parent),
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::NetMerge).unwrap();

        assert_eq!(computed.changed_file_count, 1);
        assert_eq!(computed.changed_files[0].path, "feature.txt");
        assert_eq!(
            computed.lineage_comparison_source,
            "net_merge_unavailable_tree_fallback"
        );
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("ancestry is incomplete locally")),
            "expected incomplete ancestry caveat, got {:?}",
            computed.extra_caveats
        );
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("branch tree diff")),
            "expected tree fallback caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn net_merge_diff_degrades_when_against_head_commit_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        let missing_main_head = Hash("bb".repeat(32));
        repo.set_foreign_keys(false).unwrap();
        repo.set_branch_head("main", &missing_main_head).unwrap();
        repo.set_foreign_keys(true).unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::NetMerge).unwrap();

        assert_eq!(computed.changed_file_count, 0);
        assert_eq!(
            computed.lineage_comparison_source,
            "net_merge_unavailable_tree_fallback"
        );
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("snapshot is incomplete locally")),
            "expected missing snapshot caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn net_merge_diff_degrades_when_against_head_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let missing_main_manifest = Hash("be".repeat(32));
        let main_commit = oak_core::Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_main_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let main_head = main_commit.hash.clone();
        repo.store_commit(&main_commit).unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::NetMerge).unwrap();

        assert_eq!(computed.changed_file_count, 0);
        assert_eq!(
            computed.lineage_comparison_source,
            "net_merge_unavailable_tree_fallback"
        );
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("snapshot is incomplete locally")),
            "expected missing snapshot caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn net_merge_diff_degrades_when_branch_head_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_feature_manifest = Hash("bf".repeat(32));
        let feature_commit = oak_core::Commit::with_timestamp(
            "feature".to_string(),
            Some(main_head.clone()),
            None,
            missing_feature_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let feature_head = feature_commit.hash.clone();
        repo.store_commit(&feature_commit).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::NetMerge).unwrap();

        assert_eq!(computed.changed_file_count, 0);
        assert_eq!(
            computed.lineage_comparison_source,
            "net_merge_unavailable_tree_fallback"
        );
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("snapshot is incomplete locally")),
            "expected missing branch snapshot caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn net_merge_diff_degrades_when_no_verified_common_ancestor() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_root_entry, _) = manifest_entry(&repo, "feature-root.txt", "feature root\n");
        let feature_root_manifest = repo.put_manifest(vec![feature_root_entry]).unwrap();
        let feature_root = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_root_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (foreign_root_entry, _) = manifest_entry(&repo, "foreign-root.txt", "foreign root\n");
        let foreign_root_manifest = repo.put_manifest(vec![foreign_root_entry]).unwrap();
        let foreign_root = repo
            .put_commit(
                "other".to_string(),
                None,
                None,
                foreign_root_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(feature_root),
                Some(foreign_root),
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::NetMerge).unwrap();

        assert_eq!(computed.changed_file_count, 2);
        let paths: Vec<&str> = computed
            .changed_files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert!(paths.contains(&"feature.txt"), "got {paths:?}");
        assert!(paths.contains(&"main.txt"), "got {paths:?}");
        assert_eq!(
            computed.lineage_comparison_source,
            "net_merge_unavailable_tree_fallback"
        );
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("No verified common ancestor")),
            "expected no-common-ancestor caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn tree_diff_degrades_when_branch_head_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_feature_manifest = Hash("c1".repeat(32));
        let feature_commit = oak_core::Commit::with_timestamp(
            "feature".to_string(),
            Some(main_head.clone()),
            None,
            missing_feature_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let feature_head = feature_commit.hash.clone();
        repo.store_commit(&feature_commit).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::Tree).unwrap();

        assert_eq!(computed.changed_file_count, 0);
        assert_eq!(computed.lineage_comparison_source, "diff_unavailable");
        assert!(computed
            .identical
            .as_ref()
            .is_some_and(|json| !json.available));
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("tree diff is unavailable")),
            "expected unavailable tree caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn tree_diff_degrades_when_comparison_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let missing_main_manifest = Hash("c2".repeat(32));
        let main_commit = oak_core::Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_main_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let main_head = main_commit.hash.clone();
        repo.store_commit(&main_commit).unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                None,
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed =
            compute_branch_diff(&repo, &comparison, "feature", "main", DiffMode::Tree).unwrap();

        assert_eq!(computed.changed_file_count, 0);
        assert_eq!(computed.lineage_comparison_source, "diff_unavailable");
        assert!(computed
            .identical
            .as_ref()
            .is_some_and(|json| !json.available));
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("Comparison snapshot")),
            "expected unavailable comparison caveat, got {:?}",
            computed.extra_caveats
        );
    }

    /// Rename-with-edit parity: the checkout-free branch diff must report a
    /// renamed+edited file as a single `renamed` entry (with `old_path`), the
    /// way `oak log` records it and `oak diff` shows it — not as delete+add.
    #[test]
    fn tree_and_contribution_diffs_detect_rename_with_edit() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (old_entry, _) = manifest_entry(
            &repo,
            "src/old_name.rs",
            "line one\nline two\nline three\nline four\nline five\nline six\n",
        );
        let main_manifest_hash = repo.put_manifest(vec![old_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        // Renamed and edited: 5 of 6 lines shared -> similarity ≈ 0.71.
        let (new_entry, _) = manifest_entry(
            &repo,
            "src/new_name.rs",
            "line one\nline two\nline three\nline four\nline five\nline changed\n",
        );
        let feature_manifest_hash = repo.put_manifest(vec![new_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(main_head.clone()),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        for mode in [DiffMode::Tree, DiffMode::Contribution, DiffMode::NetMerge] {
            let computed =
                compute_branch_diff(&repo, &comparison, "feature", "main", mode).unwrap();
            assert_eq!(
                computed.changed_file_count,
                1,
                "{} diff should collapse the rename-with-edit into one entry: {:?}",
                mode.as_str(),
                computed.changed_files
            );
            let file = &computed.changed_files[0];
            assert_eq!(file.path, "src/new_name.rs");
            assert_eq!(file.status, "renamed");
            assert_eq!(file.old_path.as_deref(), Some("src/old_name.rs"));
        }
    }

    #[test]
    fn contribution_diff_degrades_when_fork_manifest_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let missing_base_manifest = Hash("c3".repeat(32));
        let base_commit = oak_core::Commit::with_timestamp(
            "main".to_string(),
            None,
            None,
            missing_base_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let base_head = base_commit.hash.clone();
        repo.store_commit(&base_commit).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                Some(base_head.clone()),
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest_hash = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature_head = repo
            .put_commit(
                "feature".to_string(),
                Some(base_head),
                None,
                feature_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();
        let computed = compute_branch_diff(
            &repo,
            &comparison,
            "feature",
            "main",
            DiffMode::Contribution,
        )
        .unwrap();

        assert_eq!(computed.changed_file_count, 0);
        assert_eq!(
            computed.lineage_comparison_source,
            "contribution_unavailable"
        );
        assert!(computed
            .identical
            .as_ref()
            .is_some_and(|json| !json.available));
        assert!(
            computed
                .extra_caveats
                .iter()
                .any(|caveat| caveat.contains("Fork point snapshot")),
            "expected fork snapshot caveat, got {:?}",
            computed.extra_caveats
        );
    }

    #[test]
    fn branch_review_marks_missing_branch_snapshot_as_missing_data() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest_hash = repo.put_manifest(vec![main_entry]).unwrap();
        let main_head = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                main_manifest_hash,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let missing_feature_manifest = Hash("c4".repeat(32));
        let feature_commit = oak_core::Commit::with_timestamp(
            "feature".to_string(),
            Some(main_head.clone()),
            None,
            missing_feature_manifest,
            "tester".to_string(),
            None,
            vec![],
            chrono::Utc::now(),
        )
        .unwrap();
        let feature_head = feature_commit.hash.clone();
        repo.store_commit(&feature_commit).unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main_head).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature_head).unwrap();

        let (_comparison, triage) = branch_triage_evidence(
            &repo,
            "feature",
            "main",
            false,
            false,
            &crate::remote_head::on_record(&repo).unwrap(),
        )
        .unwrap();

        assert_eq!(triage.contribution, ContributionState::Unknown);
        assert_eq!(triage.unique_contribution.changed_file_count, 0);
        assert!(triage
            .missing_data
            .iter()
            .any(|item| item == "local_snapshot_unavailable"));
    }

    #[test]
    fn branch_comparison_does_not_report_stale_fork_when_missing_edge_can_hide_lca() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let (base_entry, _) = manifest_entry(&repo, "base.txt", "base\n");
        let base_manifest = repo.put_manifest(vec![base_entry]).unwrap();
        let base = repo
            .put_commit(
                "main".to_string(),
                None,
                None,
                base_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest = repo.put_manifest(vec![feature_entry]).unwrap();
        let missing_merge_parent = Hash("d1".repeat(32));
        let feature = repo
            .put_commit(
                "feature".to_string(),
                Some(base.clone()),
                Some(missing_merge_parent.clone()),
                feature_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &base).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();

        assert_eq!(comparison.fork_point, None);
        assert!(
            comparison
                .caveats
                .iter()
                .any(|caveat| caveat.contains("Local lineage is incomplete")
                    && caveat.contains(missing_merge_parent.short())),
            "expected incomplete lineage caveat, got {:?}",
            comparison.caveats
        );
    }

    #[test]
    fn branch_comparison_does_not_report_missing_commit_as_fork_point() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();

        let missing_parent = Hash("d2".repeat(32));
        let (main_entry, _) = manifest_entry(&repo, "main.txt", "main\n");
        let main_manifest = repo.put_manifest(vec![main_entry]).unwrap();
        let main = repo
            .put_commit(
                "main".to_string(),
                Some(missing_parent.clone()),
                None,
                main_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        let (feature_entry, _) = manifest_entry(&repo, "feature.txt", "feature\n");
        let feature_manifest = repo.put_manifest(vec![feature_entry]).unwrap();
        let feature = repo
            .put_commit(
                "feature".to_string(),
                Some(missing_parent.clone()),
                None,
                feature_manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();

        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &main).unwrap();
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &feature).unwrap();

        let comparison = branch_comparison(&repo, "feature", "main").unwrap();

        assert_eq!(comparison.fork_point, None);
        assert!(
            comparison
                .caveats
                .iter()
                .any(|caveat| caveat.contains("Local lineage is incomplete")
                    && caveat.contains(missing_parent.short())),
            "expected incomplete lineage caveat, got {:?}",
            comparison.caveats
        );
    }

    #[test]
    fn classify_change_honors_generated_marker_only_in_header_lines() {
        let generated = b"// @generated by tool\nfn main() {}\n";
        assert_eq!(
            classify_change("gen.rs", None, Some(generated), false),
            Some("generated")
        );
        // Either side's header counts — a deleted generated file is still
        // generated.
        let old_side = b"# DO NOT EDIT\n";
        assert_eq!(
            classify_change("old.cfg", Some(old_side), None, false),
            Some("generated")
        );
        // Source that merely *mentions* the marker past the header must not
        // be misfiled as generated.
        let mentions =
            b"fn main() {\n\n\n\n\n    banner(\"DO NOT EDIT\"); // @generated lookalike\n}\n";
        assert_eq!(classify_change("src.rs", None, Some(mentions), false), None);
    }

    #[test]
    fn file_summary_without_hydrated_blobs_omits_content_category() {
        let change = FileChange {
            path: "src/lib.rs".to_string(),
            change_type: ChangeType::Modified,
            old_path: None,
            old_blob_hash: Some(Hash("aa".repeat(32))),
            new_blob_hash: Some(Hash("bb".repeat(32))),
            old_mode: None,
            new_mode: None,
        };
        let summary = file_summary(&change, None, None);
        assert!(!summary.binary_or_large);
        assert_eq!(summary.content_unavailable_reason, Some("missing_blob"));
        assert!(!summary.stats_available);
        // The content was never readable locally; claiming "large" would be
        // a false signal. Absent category = unknown/source.
        assert_eq!(summary.category, None);

        // Path-derived categories need no content and still apply.
        let lock = FileChange {
            path: "Cargo.lock".to_string(),
            ..change
        };
        let summary = file_summary(&lock, None, None);
        assert_eq!(summary.category, Some("lockfile"));
    }

    fn omitted_summary(path: &str, patch_omitted: bool) -> FileSummaryJson {
        FileSummaryJson {
            content_unavailable_reason: None,
            path: path.to_string(),
            status: "modified",
            old_path: None,
            additions: None,
            deletions: None,
            binary_or_large: false,
            stats_available: true,
            category: None,
            patch: None,
            hunks: None,
            basis: None,
            patch_omitted,
            patch_omitted_reason: patch_omitted.then_some(OMITTED_BYTE_BUDGET),
            merge_safety: None,
        }
    }

    #[test]
    fn omitted_patch_commands_cover_every_file_and_shell_quote_paths() {
        let files = vec![
            omitted_summary("kept.rs", false),
            omitted_summary("a.rs", true),
            omitted_summary("with space.txt", true),
        ];
        let commands = omitted_patch_commands("oak diff feature --against main", &files);
        assert_eq!(
            commands,
            vec![
                "oak diff feature --against main --json --hunks -- a.rs",
                "oak diff feature --against main --json --hunks -- 'with space.txt'",
            ]
        );
    }

    #[test]
    fn omitted_patch_commands_bound_output_with_a_pattern_note() {
        let many: Vec<FileSummaryJson> = (0..12)
            .map(|i| omitted_summary(&format!("f{i:02}.rs"), true))
            .collect();
        let commands = omitted_patch_commands("oak diff", &many);
        assert_eq!(commands.len(), OMITTED_PATCH_COMMAND_LIMIT + 1);
        assert_eq!(commands[9], "oak diff --json --hunks -- f09.rs");
        assert_eq!(
            commands[10],
            "# 2 more patch_omitted files; fetch each with: oak diff --json --hunks -- <path>"
        );
    }

    #[test]
    fn shell_quote_path_quotes_metacharacters_and_escapes_single_quotes() {
        assert_eq!(shell_quote_path("src/main.rs"), "src/main.rs");
        assert_eq!(shell_quote_path("with space.txt"), "'with space.txt'");
        assert_eq!(shell_quote_path("it's.txt"), r"'it'\''s.txt'");
        assert_eq!(shell_quote_path("a;b.txt"), "'a;b.txt'");
    }

    #[test]
    fn remote_comparison_uses_pinned_heads_not_matching_local_refs() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let make_commit = |branch: &str, content: &str| {
            let (entry, _) = manifest_entry(&repo, "tracked.txt", content);
            let manifest = repo.put_manifest(vec![entry]).unwrap();
            repo.put_commit(
                branch.to_string(),
                None,
                None,
                manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap()
        };
        let remote_source = make_commit("feature", "remote source\n");
        let remote_target = make_commit("main", "remote target\n");
        let local_source = make_commit("feature", "local unpushed\n");
        let local_target = make_commit("main", "local target\n");
        repo.store_branch(&oak_core::Branch::new(
            "feature".to_string(),
            None,
            Some("main".to_string()),
        ))
        .unwrap();
        repo.set_branch_head("feature", &local_source).unwrap();
        repo.store_branch(&oak_core::Branch::new("main".to_string(), None, None))
            .unwrap();
        repo.set_branch_head("main", &local_target).unwrap();

        let comparison = remote_branch_comparison(
            &repo,
            &RemoteAnalysisBranch {
                initialization_target: false,
                name: "feature".to_string(),
                head: Some(remote_source.clone()),
                parent: Some("main".to_string()),
            },
            &RemoteAnalysisBranch {
                initialization_target: false,
                name: "main".to_string(),
                head: Some(remote_target.clone()),
                parent: None,
            },
        )
        .unwrap();

        assert_eq!(comparison.branch_head, Some(remote_source));
        assert_eq!(comparison.against_head, Some(remote_target));
        assert_ne!(comparison.branch_head, Some(local_source));
        assert_ne!(comparison.against_head, Some(local_target));
    }

    #[test]
    fn remote_commit_count_storage_failure_cannot_certify_empty() {
        let walk = ReviewAncestorWalk {
            ancestors: vec![Hash("11".repeat(32))],
            ..Default::default()
        };
        let result = count_remote_branch_commits(&walk, "feature", |_| {
            Err(OakError::Database("count read failed".into()))
        });
        assert!(
            matches!(result, Err(OakError::Database(message)) if message == "count read failed")
        );
    }

    #[test]
    fn remote_commit_count_disappearing_commit_cannot_certify_empty() {
        let hash = Hash("22".repeat(32));
        let walk = ReviewAncestorWalk {
            ancestors: vec![hash.clone()],
            ..Default::default()
        };
        let result = count_remote_branch_commits(&walk, "feature", |_| Ok(None));
        assert!(
            matches!(result, Err(OakError::IncompleteCommitData { missing, .. }) if missing == hash.to_string())
        );
    }

    #[test]
    fn remote_commit_count_missing_history_cannot_certify_empty() {
        let walk = ReviewAncestorWalk {
            missing_edges: vec![Hash("33".repeat(32))],
            ..Default::default()
        };
        let result = count_remote_branch_commits(&walk, "feature", |_| unreachable!());
        assert!(matches!(result, Err(OakError::IncompleteAncestry { .. })));
    }

    #[test]
    fn remote_positive_commit_count_with_missing_history_is_an_explicit_lower_bound() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = SqliteRepository::open(&temp.path().join("oak.db")).unwrap();
        let manifest = repo.put_manifest(vec![]).unwrap();
        let head = repo
            .put_commit(
                "feature".to_string(),
                Some(Hash("44".repeat(32))),
                None,
                manifest,
                "tester".to_string(),
                None,
                chrono::Utc::now(),
                vec![],
            )
            .unwrap();
        let comparison = remote_branch_comparison(
            &repo,
            &RemoteAnalysisBranch {
                initialization_target: false,
                name: "feature".to_string(),
                head: Some(head.clone()),
                parent: Some("main".to_string()),
            },
            &RemoteAnalysisBranch {
                initialization_target: false,
                name: "main".to_string(),
                head: Some(head),
                parent: None,
            },
        )
        .unwrap();
        assert_eq!(comparison.branch_commit_count, 1);
        assert!(comparison
            .caveats
            .iter()
            .any(|caveat| caveat.contains("branch_commit_count is a lower bound")));
    }
}

#[derive(Debug, Serialize)]
struct DiffJson {
    schema_version: u32,
    kind: &'static str,
    diff_mode: &'static str,
    /// fb-453: what `changed_files` is evidence of — `snapshot`,
    /// `contribution`, `predicted_merge`, or `unavailable`. Omitted on
    /// uncommitted working-tree diffs.
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_kind: Option<&'static str>,
    branch: Option<String>,
    against: Option<String>,
    branch_head: Option<String>,
    parent: Option<String>,
    changed_file_count: usize,
    changed_files: Vec<FileSummaryJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_files_page: Option<ChangedFilesPageJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_identical_to_against: Option<IdenticalFilesJson>,
    /// True when `--hunks` was requested but at least one returned file's
    /// patch fell outside the `--max-bytes` budget (its summary carries
    /// `patch_omitted: true`).
    #[serde(skip_serializing_if = "is_false")]
    hunks_truncated: bool,
    /// Net-merge mode: paths the merge prediction says would conflict.
    /// These are *excluded* from `changed_files` (the diff covers only
    /// clean merge paths), so they are named here instead of silently
    /// disappearing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    conflict_files: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    conflict_file_count: usize,
    /// Omitted when the diff kind does not compute lineage (endpoint
    /// diffs): absent means "not computed", never "computed as all-zero".
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_lineage_evidence: Option<LineageJson>,
    /// Remote diffs only: what this invocation acquired (fb-524).
    #[serde(skip_serializing_if = "Option::is_none")]
    acquisition: Option<AcquisitionJson>,
    /// fb-470: present when the branch/against ancestry has gaps (or no
    /// common ancestor); absent when the walk was complete or not computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    ancestry_diagnostic: Option<AncestryDiagnosticJson>,
    caveats: Vec<String>,
    recommended_next_commands: Vec<String>,
}

/// Receipt of the bounded, ref-free acquisition behind one remote diff or
/// review (fb-524). A warm rerun reports zero commit/raw requests.
#[derive(Debug, Serialize)]
struct AcquisitionJson {
    #[serde(flatten)]
    counters: crate::commands::blob_fetch::AcquisitionCounters,
}

impl AcquisitionJson {
    fn from_budget(budget: &crate::commands::blob_fetch::ReviewPreparationBudget) -> Self {
        Self {
            counters: budget.acquisition(),
        }
    }
}

#[derive(Debug, Serialize)]
struct ChangedFilesPageJson {
    total_count: usize,
    offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    returned_count: usize,
    omitted_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_page_command: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReviewJson {
    schema_version: u32,
    branch: String,
    against: String,
    branch_head: Option<String>,
    parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dirty_file_count: Option<usize>,
    changed_file_count: usize,
    /// fb-453: review `changed_files` always compare the two head snapshots.
    evidence_kind: &'static str,
    changed_files: Vec<FileSummaryJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_files_page: Option<ChangedFilesPageJson>,
    files_identical_to_against: IdenticalFilesJson,
    merge_lineage_evidence: LineageJson,
    /// fb-470: see [`DiffJson::ancestry_diagnostic`].
    #[serde(skip_serializing_if = "Option::is_none")]
    ancestry_diagnostic: Option<AncestryDiagnosticJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_preview: Option<ReviewMergePreviewJson>,
    recommended_action: RecommendedAction,
    recommended_action_detail: output::AgentRecommendedActionJson,
    reason: String,
    confidence: &'static str,
    analysis_depth: &'static str,
    analysis_budget_exhausted: bool,
    next_detail_command: String,
    close_allowed: bool,
    vcs_merge_safe: Option<bool>,
    merge_allowed: bool,
    checks: ChecksJson,
    mergeability: Mergeability,
    contribution: ContributionState,
    target_risk: TargetRisk,
    unique_contribution: UniqueContributionJson,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_data: Vec<String>,
    /// Remote reviews only: what this invocation acquired (fb-524).
    #[serde(skip_serializing_if = "Option::is_none")]
    acquisition: Option<AcquisitionJson>,
    caveats: Vec<String>,
    recommended_next_commands: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct MergePreviewJson {
    schema_version: u32,
    branch: String,
    parent: Option<String>,
    branch_head: Option<String>,
    parent_head: Option<String>,
    pub(crate) prediction_available: bool,
    prediction_method: &'static str,
    pub(crate) clean: Option<bool>,
    #[serde(skip_serializing)]
    pub(crate) target_risk: TargetRisk,
    conflict_file_count: usize,
    conflict_files: Vec<ConflictFileJson>,
    changed_file_count: Option<usize>,
    changed_files: Vec<FileSummaryJson>,
    /// Four-tree merge-safety verdict (fb-105): paths whose target-side
    /// state the predicted result would destroy. `Some(vec![])` means the
    /// classification ran and found none; `None` means it could not run
    /// (prediction unavailable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) invariant_violations: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) merge_safety: Option<crate::commands::merge_safety::MergeSafetyJson>,
    /// The plain answer (fb-629): would `oak merge` land this branch on the
    /// assessed target as it stands? `false` when the prediction found
    /// conflicts or invariant violations (see `conflict_files` /
    /// `invariant_violations`); `true` only when it is clean *and* certified
    /// against a verified target head; absent when no prediction ran or it
    /// is clean but uncertified (nothing vouches for the target).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) merge_would_succeed: Option<bool>,
    merge_lineage_evidence: LineageJson,
    caveats: Vec<String>,
    recommended_next_commands: Vec<String>,
}

/// [`MergePreviewJson::merge_would_succeed`] from the fields it summarizes.
pub(crate) fn merge_would_succeed(
    prediction_available: bool,
    clean: Option<bool>,
    invariant_violations: Option<&[String]>,
    merge_safety: Option<&crate::commands::merge_safety::MergeSafetyJson>,
) -> Option<bool> {
    if !prediction_available {
        return None;
    }
    if clean == Some(false) || invariant_violations.is_some_and(|paths| !paths.is_empty()) {
        return Some(false);
    }
    let certified = merge_safety.is_some_and(|safety| safety.certified);
    (clean == Some(true) && invariant_violations.is_some() && certified).then_some(true)
}

#[derive(Debug, Serialize)]
struct ReviewMergePreviewJson {
    schema_version: u32,
    branch: String,
    parent: Option<String>,
    branch_head: Option<String>,
    parent_head: Option<String>,
    prediction_available: bool,
    prediction_method: &'static str,
    /// fb-453: `predicted_merge` when the prediction ran, else `unavailable`.
    evidence_kind: &'static str,
    clean: Option<bool>,
    conflict_file_count: usize,
    conflict_files: Vec<ConflictFileJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_file_count: Option<Option<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_files: Option<Vec<FileSummaryJson>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_files_page: Option<ChangedFilesPageJson>,
    /// See [`MergePreviewJson::invariant_violations`].
    #[serde(skip_serializing_if = "Option::is_none")]
    invariant_violations: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_safety: Option<crate::commands::merge_safety::MergeSafetyJson>,
    /// See [`MergePreviewJson::merge_would_succeed`].
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_would_succeed: Option<bool>,
    merge_lineage_evidence: LineageJson,
    caveats: Vec<String>,
    recommended_next_commands: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone)]
struct FileSummaryJson {
    path: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_path: Option<String>,
    #[serde(skip_serializing_if = "is_none_or_zero")]
    additions: Option<usize>,
    #[serde(skip_serializing_if = "is_none_or_zero")]
    deletions: Option<usize>,
    #[serde(skip_serializing_if = "is_false")]
    binary_or_large: bool,
    #[serde(skip_serializing_if = "is_true")]
    stats_available: bool,
    /// Content could not be read; distinct from observed binary/large bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    content_unavailable_reason: Option<&'static str>,
    /// Noise classification — omitted for ordinary source files, so a
    /// missing category means "source". Lets consumers skip lockfile or
    /// generated churn without spending anything on its content.
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<&'static str>,
    /// Unified hunks for this file (`--hunks` only), budgeted by
    /// `--max-bytes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<String>,
    /// `--hunks --line-numbers` only (fb-334): `patch` as structured hunks
    /// with per-line `old_line`/`new_line`. Derived from the budgeted
    /// `patch`, so it is present exactly when `patch` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    hunks: Option<Vec<hunks::HunkJson>>,
    /// True when `--hunks` was asked for but this file's patch fell
    /// outside the `--max-bytes` budget; fetch it alone with a path
    /// filter.
    #[serde(skip_serializing_if = "is_false")]
    patch_omitted: bool,
    /// Why `patch_omitted` is set (fb-328): `byte_budget` (the `--max-bytes`
    /// budget ran out; a path-filtered rerun without the cap succeeds),
    /// `missing_blob` (content is not in the local object store),
    /// `remote_content_budget` (bounded remote hydration ran out of its
    /// byte/time/object budget before this file), `remote_content_unavailable`
    /// (the server did not serve verifiable bytes), `fork_unavailable` or
    /// `merge_prediction_unavailable` (the diff base itself is unknown).
    #[serde(skip_serializing_if = "Option::is_none")]
    patch_omitted_reason: Option<&'static str>,
    /// Four-tree merge-safety class for this predicted change
    /// ("invariant_violation" | "branch_change" | "overlap"). Only set on
    /// merge-preview changed_files; absent elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_safety: Option<&'static str>,
    /// fb-453: what this row's `status` is evidence of when the document's
    /// `evidence_kind` is `snapshot` (a tree comparison of two heads, not a
    /// contribution): `snapshot_absence` (path is absent from the branch
    /// snapshot but present in the base: not proof the branch deleted it —
    /// the base may have added it), `snapshot_presence` (the reverse), or
    /// `snapshot_difference`. Absent on contribution and predicted-merge rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    basis: Option<&'static str>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_none_or_zero(value: &Option<usize>) -> bool {
    value.is_none_or(|count| count == 0)
}

#[derive(Debug, Serialize)]
struct IdenticalFilesJson {
    available: bool,
    against: String,
    count: usize,
    files_sample: Vec<String>,
    caveats: Vec<String>,
}

#[derive(Debug, Serialize)]
struct LineageJson {
    branch_parent: Option<String>,
    branch_own_head: Option<String>,
    branch_effective_head: Option<String>,
    against_head: Option<String>,
    comparison_head: Option<String>,
    comparison_source: String,
    fork_point: Option<String>,
    branch_commit_count: usize,
    caveats: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ConflictFileJson {
    path: String,
    conflict_type: &'static str,
}

/// `S` is what was loaded for each side's snapshot: the flattened
/// [`Manifest`] for callers that diff or merge the two trees, or `()` for
/// callers that only need lineage (heads, fork point, caveats) — see
/// [`branch_lineage`].
#[derive(Clone)]
pub(crate) struct BranchComparison<S = Manifest> {
    parent: Option<String>,
    branch_own_head: Option<Hash>,
    pub(crate) branch_head: Option<Hash>,
    pub(crate) against_head: Option<Hash>,
    comparison_head: Option<Hash>,
    comparison_source: String,
    pub(crate) fork_point: Option<Hash>,
    /// Only a complete local history against unborn main has an empty base.
    /// Missing ancestry and disconnected existing histories are unavailable.
    empty_fork_available: bool,
    branch_commit_count: usize,
    branch_manifest: S,
    branch_snapshot_available: bool,
    comparison_manifest: S,
    comparison_snapshot_available: bool,
    caveats: Vec<String>,
}

pub fn branch_diff_json(
    path: &Path,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
) -> Result<()> {
    let DiffJsonOptions {
        changed_files_limit,
        changed_files_offset,
        hunks,
        max_bytes,
        context,
        force_text,
        line_numbers,
    } = options;
    validate_changed_files_window(changed_files_limit)?;
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let filters = crate::commands::diff::resolve_filters(path, &ctx.work_tree, paths)?;
    let comparison = branch_comparison(repo.as_ref(), branch, against)?;
    let mut computed = compute_branch_diff(repo.as_ref(), &comparison, branch, against, diff_mode)?;
    filter_branch_diff_computed(&mut computed, &filters);
    let next_command = changed_files_limit.map(|limit| {
        let mut command = diff_page_command(
            branch,
            against,
            false,
            diff_mode,
            limit,
            changed_files_offset.saturating_add(limit),
        );
        append_hunk_flags(&mut command, hunks, max_bytes, context, force_text);
        if hunks && line_numbers {
            command.push_str(" --line-numbers");
        }
        command
    });
    let (mut changed_files, changed_files_page) = window_changed_files(
        &computed.changed_files,
        changed_files_limit,
        changed_files_offset,
        next_command,
    );
    let hunks_truncated = attach_branch_patches_from_store(
        repo.as_ref(),
        branch,
        against,
        diff_mode,
        hunks,
        max_bytes,
        context,
        force_text,
        &mut changed_files,
    )?;
    let lineage = lineage_json_for_diff(&comparison, &computed);
    let evidence_kind = evidence_kind_for_source(&computed.lineage_comparison_source);
    qualify_snapshot_rows(&mut changed_files, evidence_kind);
    if line_numbers {
        hunks::attach_line_numbers(&mut changed_files);
    }
    let ancestry = ancestry_diagnostic(repo.as_ref(), &comparison)?;
    let mut caveats = comparison.caveats.clone();
    caveats.extend(computed.extra_caveats);
    caveats.push(
        "No remote fetch was performed; remote main or branch state may be newer.".to_string(),
    );

    let mut recommended_next_commands =
        branch_diff_recommendations(branch, against, false, diff_mode);
    if hunks_truncated {
        let stub = branch_diff_command_stub(branch, against, false, diff_mode);
        let flags = hunk_followup_flags("--json --hunks", line_numbers);
        for command in omitted_patch_commands_with_flags(&stub, &changed_files, &flags)
            .into_iter()
            .rev()
        {
            recommended_next_commands.insert(0, command);
        }
    }
    if repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .is_some()
    {
        let remote_stub = branch_diff_command_stub(branch, against, true, diff_mode);
        for command in missing_content_remote_commands(branch, &remote_stub, &changed_files)
            .into_iter()
            .rev()
        {
            recommended_next_commands.insert(0, command);
        }
    }

    output::print_json(&DiffJson {
        schema_version: SCHEMA_VERSION,
        kind: "branch_diff",
        diff_mode: diff_mode.as_str(),
        evidence_kind: Some(evidence_kind),
        branch: Some(branch.to_string()),
        against: Some(against.to_string()),
        branch_head: comparison.branch_head.as_ref().map(ToString::to_string),
        parent: comparison.parent.clone(),
        changed_file_count: computed.changed_file_count,
        changed_files,
        changed_files_page,
        files_identical_to_against: if filters.is_empty() {
            computed.identical
        } else {
            None
        },
        hunks_truncated,
        conflict_file_count: computed.conflict_paths.len(),
        conflict_files: computed.conflict_paths,
        merge_lineage_evidence: Some(lineage),
        acquisition: None,
        ancestry_diagnostic: ancestry,
        caveats,
        recommended_next_commands,
    })
}

pub async fn remote_branch_diff_json(
    path: &Path,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
) -> Result<()> {
    let diff = remote_branch_diff(path, branch, against, diff_mode, paths, options).await?;
    output::print_json(&diff)
}

/// `oak branch diff --remote --print`: the same pinned, hydrated remote diff
/// rendered as a unified patch (fb-94). Omitted patches are named on stderr
/// with their reason, never silently dropped.
pub async fn remote_branch_diff_print(
    path: &Path,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
) -> Result<()> {
    let options = DiffJsonOptions {
        hunks: true,
        ..options
    };
    let diff = remote_branch_diff(path, branch, against, diff_mode, paths, options).await?;
    print_remote_diff(&diff, options.line_numbers);
    Ok(())
}

/// Render a remote diff as one unified patch on stdout; omitted patches and
/// excluded conflict paths are named on stderr, never silently dropped.
fn print_remote_diff(diff: &DiffJson, line_numbers: bool) {
    let mut out = String::new();
    let mut omitted = Vec::new();
    for file in &diff.changed_files {
        match (&file.patch, file.patch_omitted_reason) {
            (Some(patch), _) if line_numbers => out.push_str(&hunks::number_patch_text(patch)),
            (Some(patch), _) => out.push_str(patch),
            (None, Some(reason)) => omitted.push(format!("{} ({reason})", file.path)),
            (None, None) => {}
        }
    }
    if let Some(patch) = out.strip_suffix('\n') {
        output::print_line(patch);
    }
    if !omitted.is_empty() {
        eprintln!(
            "oak: patch omitted for {} file(s): {}",
            omitted.len(),
            omitted.join(", ")
        );
    }
    if !diff.conflict_files.is_empty() {
        eprintln!(
            "oak: {} predicted conflict path(s) are excluded from this net-merge patch: {}",
            diff.conflict_files.len(),
            diff.conflict_files.join(", ")
        );
    }
}

async fn remote_branch_diff(
    path: &Path,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
) -> Result<DiffJson> {
    let DiffJsonOptions {
        changed_files_limit,
        changed_files_offset,
        hunks,
        max_bytes,
        context,
        force_text,
        line_numbers,
    } = options;
    validate_changed_files_window(changed_files_limit)?;
    let mut preparation =
        prepare_remote_branch_review(path, branch, against, diff_mode != DiffMode::Tree).await?;
    let workspace = &preparation.workspace;
    let repo = &workspace.repo;
    let filters = crate::commands::diff::resolve_filters(path, &workspace.work_tree, paths)?;
    let comparison = remote_branch_comparison(repo, &preparation.source, &preparation.target)?;
    let next_command = changed_files_limit.map(|limit| {
        let mut command = diff_page_command(
            branch,
            against,
            true,
            diff_mode,
            limit,
            changed_files_offset.saturating_add(limit),
        );
        append_hunk_flags(&mut command, hunks, max_bytes, context, force_text);
        if hunks && line_numbers {
            command.push_str(" --line-numbers");
        }
        command
    });
    let window = || -> Result<_> {
        let mut computed = compute_branch_diff(repo, &comparison, branch, against, diff_mode)?;
        filter_branch_diff_computed(&mut computed, &filters);
        let (changed_files, changed_files_page) = window_changed_files(
            &computed.changed_files,
            changed_files_limit,
            changed_files_offset,
            next_command.clone(),
        );
        Ok((computed, changed_files, changed_files_page))
    };
    let (mut computed, mut changed_files, mut changed_files_page) = window()?;
    // fb-197: hunks need bytes. Hydrate exactly the returned window's files
    // through the verified raw-read path remote review uses (bounded,
    // hash-checked against the pinned manifests, no ref changes), then
    // recompute so stats and patches come from the same verified content.
    let mut hydration = None;
    if hunks && !changed_files.is_empty() {
        let fork_manifest = match comparison.fork_point.as_ref() {
            Some(fork) if diff_mode != DiffMode::Tree => {
                match manifest_for_head(repo, Some(fork)) {
                    Ok(manifest) => Some((fork.clone(), manifest)),
                    Err(error) if is_local_merge_data_unavailable(&error) => None,
                    Err(error) => return Err(error),
                }
            }
            _ => None,
        };
        let mut sides = Vec::new();
        if let Some(head) = comparison.branch_head.as_ref() {
            sides.push(remote_content::DiffSide {
                head,
                manifest: &comparison.branch_manifest,
            });
        }
        if diff_mode != DiffMode::Contribution {
            if let Some(head) = comparison.against_head.as_ref() {
                sides.push(remote_content::DiffSide {
                    head,
                    manifest: &comparison.comparison_manifest,
                });
            }
        }
        if let Some((head, manifest)) = fork_manifest.as_ref() {
            sides.push(remote_content::DiffSide { head, manifest });
        }
        let files: Vec<(String, Vec<String>)> = changed_files
            .iter()
            .map(|file| {
                let mut lookups = vec![file.path.clone()];
                lookups.extend(file.old_path.clone());
                (file.path.clone(), lookups)
            })
            .collect();
        let report = remote_content::hydrate_diff_files(
            repo,
            &workspace.remote,
            &sides,
            &files,
            &mut preparation.budget,
        )
        .await?;
        if report.downloaded_objects > 0 {
            (computed, changed_files, changed_files_page) = window()?;
        }
        hydration = Some(report);
    }
    let hunks_truncated = attach_remote_branch_patches_from_snapshot(
        repo,
        &comparison,
        branch,
        against,
        diff_mode,
        hunks,
        max_bytes,
        context,
        force_text,
        &mut changed_files,
    )?;
    let mut unavailable_after_hydration = 0usize;
    if let Some(report) = hydration.as_ref() {
        for file in &mut changed_files {
            if file.patch_omitted_reason == Some(OMITTED_MISSING_BLOB) {
                if let Some(reason) = report.unavailable.get(&file.path) {
                    file.patch_omitted_reason = Some(reason);
                }
                unavailable_after_hydration += 1;
            }
        }
    }
    let lineage = lineage_json_for_diff(&comparison, &computed);
    let evidence_kind = evidence_kind_for_source(&computed.lineage_comparison_source);
    qualify_snapshot_rows(&mut changed_files, evidence_kind);
    if line_numbers {
        hunks::attach_line_numbers(&mut changed_files);
    }
    let ancestry = ancestry_diagnostic(repo, &comparison)?;
    let mut caveats = comparison.caveats.clone();
    caveats.extend(computed.extra_caveats);
    caveats.push(
        "Remote branch evidence was pinned from one fetch; verified objects may be cached, but local refs and branch metadata were not changed."
            .to_string(),
    );
    if unavailable_after_hydration > 0 {
        caveats.push(format!(
            "{unavailable_after_hydration} returned file(s) have no patch because their content could not be verified from the remote within bounded preparation (see patch_omitted_reason). `oak fetch` performs a full ancestry walk and updates local refs; it is not needed for the other files."
        ));
    }

    let mut recommended_next_commands =
        branch_diff_recommendations(branch, against, true, diff_mode);
    if hunks_truncated {
        let stub = branch_diff_command_stub(branch, against, true, diff_mode);
        // A remote-budget miss is worth a narrower single-path rerun only
        // when this window held more than that one file.
        let narrower = changed_files.len() > 1;
        let flags = hunk_followup_flags("--json --hunks", line_numbers);
        for command in per_file_commands(&stub, &changed_files, &flags, |file| {
            file.patch_omitted_reason == Some(OMITTED_BYTE_BUDGET)
                || (narrower && file.patch_omitted_reason == Some(OMITTED_REMOTE_CONTENT_BUDGET))
        })
        .into_iter()
        .rev()
        {
            recommended_next_commands.insert(0, command);
        }
    }

    Ok(DiffJson {
        schema_version: SCHEMA_VERSION,
        kind: "remote_branch_diff",
        diff_mode: diff_mode.as_str(),
        evidence_kind: Some(evidence_kind),
        branch: Some(branch.to_string()),
        against: Some(against.to_string()),
        branch_head: comparison.branch_head.as_ref().map(ToString::to_string),
        parent: comparison.parent.clone(),
        changed_file_count: computed.changed_file_count,
        changed_files,
        changed_files_page,
        files_identical_to_against: if filters.is_empty() {
            computed.identical
        } else {
            None
        },
        hunks_truncated,
        conflict_file_count: computed.conflict_paths.len(),
        conflict_files: computed.conflict_paths,
        merge_lineage_evidence: Some(lineage),
        acquisition: Some(AcquisitionJson::from_budget(&preparation.budget)),
        ancestry_diagnostic: ancestry,
        caveats,
        recommended_next_commands,
    })
}

/// A successful earlier fetch is cached evidence, not a live observation by
/// this review. Only main has a persisted observation, and it counts only
/// while it still describes the local main head.
fn cached_main_checked_at(repo: &dyn Repository, against: &str) -> Result<Option<u64>> {
    if against != DEFAULT_BRANCH {
        return Ok(None);
    }
    Ok(crate::remote_head::on_record(repo)?.observed_at)
}

/// `rt` enables the read-only exact-head CI lookup that fills `checks`
/// (fb-120); `None` reports `checks.state = "not_queried"`.
pub fn branch_review_json(
    path: &Path,
    branch: &str,
    merge_preview: bool,
    against: &str,
    changed_files_limit: Option<usize>,
    changed_files_offset: usize,
    rt: Option<&tokio::runtime::Runtime>,
) -> Result<()> {
    validate_changed_files_window(changed_files_limit)?;
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    // A local review is read-only: it makes no request for main and never
    // advances the local ref. It reports main as on record, which never
    // certifies; `oak merge --dry-run` and `--remote` review verify.
    let target = remote_head::on_record(repo.as_ref())?;
    let comparison = branch_comparison(repo.as_ref(), branch, against)?;
    let tree_evidence = tree_diff_evidence(repo.as_ref(), &comparison, branch, against)?;
    let changed_file_count = tree_evidence.changed_file_count;
    let merge_preview_data = merge_preview_for_branch(repo.as_ref(), branch, &target)?;
    let mut triage = branch_triage_json(
        repo.as_ref(),
        branch,
        false,
        &comparison,
        &tree_evidence.changes,
        &tree_evidence.changed_files,
        &merge_preview_data,
    )?;
    let dirty_file_count = if repo.get_current_branch_name()?.as_deref() == Some(branch) {
        Some(
            crate::commands::commit::compute_changes_for_status(repo.as_ref(), &ctx.work_tree)?
                .0
                .len(),
        )
    } else {
        None
    };
    if dirty_file_count.is_some_and(|count| count > 0) {
        guard_dirty_current_worktree(repo.as_ref(), branch, &mut triage)?;
    }
    let cached_main_checked_at = cached_main_checked_at(repo.as_ref(), against)?;
    if cached_main_checked_at.is_some() {
        triage.recommended_action_detail.remote_freshness = "cached".to_string();
    }
    let head = comparison.branch_head.as_ref().map(ToString::to_string);
    let checks = match rt {
        Some(rt) => rt.block_on(CiEvidence::exact_for_repo(
            repo.as_ref(),
            branch,
            head.as_deref(),
        )),
        None => crate::commands::triage::ChecksJson::not_queried(
            crate::commands::triage::CHECKS_REASON_NOT_REQUESTED,
        ),
    };
    apply_checks(&mut triage, checks);
    let dirty_merge_withheld = dirty_file_count.is_some_and(|count| count > 0)
        && std::mem::take(&mut triage.merge_allowed);
    let preview = if merge_preview {
        let preview_next_command = changed_files_limit.map(|limit| {
            review_page_command(
                branch,
                false,
                merge_preview,
                limit,
                changed_files_offset.saturating_add(limit),
            )
        });
        Some(review_merge_preview_json(
            merge_preview_data,
            &tree_evidence.changed_files,
            changed_files_limit,
            changed_files_offset,
            preview_next_command,
        ))
    } else {
        None
    };
    let next_command = changed_files_limit.map(|limit| {
        review_page_command(
            branch,
            false,
            merge_preview,
            limit,
            changed_files_offset.saturating_add(limit),
        )
    });
    let (changed_files, changed_files_page) = window_changed_files(
        &tree_evidence.changed_files,
        changed_files_limit,
        changed_files_offset,
        next_command,
    );
    let mut caveats = comparison.caveats.clone();
    caveats.extend(tree_evidence.extra_caveats.clone());
    caveats.push(match cached_main_checked_at {
        Some(checked) => format!("This review uses cached main checked against the remote at Unix time {checked}; this review did not fetch, and remote branch state may be newer."),
        None => "No remote fetch was performed; remote main or branch state may be newer.".to_string(),
    });
    if crate::commands::triage::window_incomplete(&triage.checks) {
        caveats.push(crate::commands::triage::CHECKS_WINDOW_INCOMPLETE_CAVEAT.to_string());
    }
    if dirty_merge_withheld {
        caveats.push(
            "merge_allowed is false because the worktree has uncommitted changes; `oak merge` refuses a dirty worktree and the checks cover only the committed head."
                .to_string(),
        );
    }
    if triage.checks.scan_limit.is_some() {
        caveats.push(
            "checks were read (read-only) from the CI runs listing and bound to the exact local branch head; a head that was never pushed has no run."
                .to_string(),
        );
    }

    let remote_configured = repo
        .get_metadata(oak_core::MetadataKey::RemoteUrl)?
        .is_some();
    let recommended = review_recommendations_with_remote(
        branch,
        false,
        remote_configured,
        preview.as_ref(),
        triage.recommended_action,
        &triage.recommended_action_detail.command,
    );
    let mut preview = preview;
    if !remote_configured {
        // The shared preview's refresh advice needs a remote to succeed.
        if let Some(preview) = preview.as_mut() {
            preview
                .recommended_next_commands
                .retain(|command| command != "oak fetch" && !command.starts_with("oak pull"));
        }
    }

    let mut json = review_json(
        branch,
        against,
        &comparison,
        dirty_file_count.map(|count| count > 0),
        dirty_file_count,
        changed_file_count,
        changed_files,
        changed_files_page,
        tree_evidence.identical,
        preview,
        caveats,
        recommended,
        triage,
    );
    json.ancestry_diagnostic = ancestry_diagnostic(repo.as_ref(), &comparison)?;
    output::print_json(&json)
}

pub async fn remote_branch_review_json(
    path: &Path,
    branch: &str,
    merge_preview: bool,
    against: &str,
    changed_files_limit: Option<usize>,
    changed_files_offset: usize,
) -> Result<()> {
    validate_changed_files_window(changed_files_limit)?;
    let mut preparation = prepare_remote_branch_review(path, branch, against, true).await?;
    let workspace = &preparation.workspace;
    let repo = &workspace.repo;
    let comparison = remote_branch_comparison(repo, &preparation.source, &preparation.target)?;
    let content = remote_content::prepare(
        repo,
        &workspace.remote,
        &preparation.source,
        &preparation.target,
        &comparison,
        &mut preparation.budget,
    )
    .await?;
    if preparation.target.is_initialization_target() {
        let current = crate::commands::branch::fetch_remote_branches(&workspace.remote).await?;
        preparation.budget.record_branch_list_request();
        let expected_source = preparation.source.head.as_ref().map(ToString::to_string);
        let same_source = current
            .iter()
            .find(|b| b.name == preparation.source.name)
            .is_some_and(|b| {
                b.status == "open"
                    && b.head == expected_source
                    && b.parent_branch == preparation.source.parent
            });
        let same_target = current
            .iter()
            .find(|b| b.name == preparation.target.name)
            .is_some_and(|b| {
                b.status == "open"
                    && b.head.is_none()
                    && b.parent_branch.is_none()
                    && b.initialization_target
            });
        if !same_source || !same_target {
            return Err(OakError::Server(
                "initialization source or target changed during content preparation; retry review"
                    .into(),
            ));
        }
    }
    let tree_evidence =
        if content.is_some() || remote_content::snapshot_content_verified(repo, &comparison)? {
            tree_diff_evidence(repo, &comparison, branch, against)?
        } else {
            remote_content::unverified_tree_evidence(&comparison, against)
        };
    let changed_file_count = tree_evidence.changed_file_count;
    // The preparation fetched exactly (`against`, against_head) live from
    // the remote; certification is bound to that pair. If the branch's
    // recorded parent differs from `against` (or its local head differs
    // from the fetched one), the assessment reports an authority mismatch
    // and refuses to certify instead of borrowing the fetch's authority.
    let merge_preview_data = match content.as_ref() {
        Some(content) => merge_preview_for_remote_branch_with_content(
            repo, &preparation.source, &preparation.target, Some(content),
        )?,
        None => unavailable_merge_preview(
            branch, preparation.source.parent.clone(), preparation.source.head.clone(),
            preparation.target.head.clone(), &comparison,
            "required remote review content unavailable",
            vec!["Required review content could not be verified within the bounded raw-file preparation; prediction is unavailable. No broad fetch or fallback was attempted.".into()],
        ),
    };
    let mut triage = branch_triage_json(
        repo,
        branch,
        true,
        &comparison,
        &tree_evidence.changes,
        &tree_evidence.changed_files,
        &merge_preview_data,
    )?;
    // Output-only: exact-head CI evidence for the pinned remote head.
    let pinned = comparison.branch_head.as_ref().map(ToString::to_string);
    let checks = CiEvidence::exact_for_remote(&workspace.remote, branch, pinned.as_deref()).await;
    apply_checks(&mut triage, checks);
    let mut preview = if merge_preview {
        let preview_next_command = changed_files_limit.map(|limit| {
            review_page_command(
                branch,
                true,
                merge_preview,
                limit,
                changed_files_offset.saturating_add(limit),
            )
        });
        Some(review_merge_preview_json(
            merge_preview_data,
            &tree_evidence.changed_files,
            changed_files_limit,
            changed_files_offset,
            preview_next_command,
        ))
    } else {
        None
    };
    let next_command = changed_files_limit.map(|limit| {
        review_page_command(
            branch,
            true,
            merge_preview,
            limit,
            changed_files_offset.saturating_add(limit),
        )
    });
    let (changed_files, changed_files_page) = window_changed_files(
        &tree_evidence.changed_files,
        changed_files_limit,
        changed_files_offset,
        next_command,
    );
    let mut caveats = comparison.caveats.clone();
    caveats.extend(tree_evidence.extra_caveats.clone());
    if crate::commands::triage::window_incomplete(&triage.checks) {
        caveats.push(crate::commands::triage::CHECKS_WINDOW_INCOMPLETE_CAVEAT.to_string());
    }
    caveats.push(
        "Remote branch evidence was pinned from one fetch; verified objects may be cached, but local refs and branch metadata were not changed."
            .to_string(),
    );

    let recommended = review_recommendations(
        branch,
        true,
        preview.as_ref(),
        triage.recommended_action,
        &triage.recommended_action_detail.command,
    );
    // The nested preview's generic refresh advice (`oak fetch` / `oak pull`)
    // mutates local refs; a read-only remote review names the same next
    // steps as its top level instead.
    if let Some(preview) = preview.as_mut() {
        if preview
            .recommended_next_commands
            .iter()
            .any(|command| command == "oak fetch" || command.starts_with("oak pull"))
        {
            preview.recommended_next_commands = recommended.clone();
        }
    }

    let mut json = review_json(
        branch,
        against,
        &comparison,
        None,
        None,
        changed_file_count,
        changed_files,
        changed_files_page,
        tree_evidence.identical,
        preview,
        caveats,
        recommended,
        triage,
    );
    json.acquisition = Some(AcquisitionJson::from_budget(&preparation.budget));
    json.ancestry_diagnostic = ancestry_diagnostic(repo, &comparison)?;
    output::print_json(&json)
}

/// A remote-review workspace plus the exact `(against, head)` the live
/// fetch covered, so merge-safety certification can be bound to it.
struct RemoteReviewPreparation {
    workspace: crate::commands::branch::RemoteWorkspace,
    source: RemoteAnalysisBranch,
    target: RemoteAnalysisBranch,
    budget: crate::commands::blob_fetch::ReviewPreparationBudget,
}

/// Immutable remote branch evidence captured by one branch-list response.
/// It is deliberately not stored in the repository: remote review, diff, and
/// triage may populate the content-addressed object cache but must never move
/// local refs or replace local branch metadata.
#[derive(Clone)]
pub(crate) struct RemoteAnalysisBranch {
    pub(crate) initialization_target: bool,
    pub(crate) name: String,
    pub(crate) head: Option<Hash>,
    pub(crate) parent: Option<String>,
}

impl RemoteAnalysisBranch {
    pub(super) fn is_initialization_target(&self) -> bool {
        self.initialization_target
            && self.name == DEFAULT_BRANCH
            && self.parent.is_none()
            && self.head.is_none()
    }
}

async fn prepare_remote_branch_review(
    path: &Path,
    branch: &str,
    against: &str,
    prepare_ancestry: bool,
) -> Result<RemoteReviewPreparation> {
    let workspace = crate::commands::branch::RemoteWorkspace::open(path)?;
    let repo = &workspace.repo;
    let remote = &workspace.remote;
    let branches = crate::commands::branch::fetch_remote_branches(remote).await?;
    let source_data = branches
        .iter()
        .find(|candidate| candidate.name == branch)
        .ok_or_else(|| OakError::BranchNotFound(branch.to_string()))?;
    let source = RemoteAnalysisBranch {
        initialization_target: false,
        name: source_data.name.clone(),
        head: source_data
            .head
            .as_deref()
            .map(Hash::from_hex)
            .transpose()?,
        parent: source_data.parent_branch.clone(),
    };
    let target_data = branches
        .iter()
        .find(|candidate| candidate.name == against)
        .ok_or_else(|| OakError::BranchNotFound(against.to_string()))?;
    let target = RemoteAnalysisBranch {
        initialization_target: target_data.initialization_target
            && source_data.status == "open"
            && target_data.status == "open"
            && target_data.head.is_none(),
        name: target_data.name.clone(),
        head: target_data
            .head
            .as_deref()
            .map(Hash::from_hex)
            .transpose()?,
        parent: target_data.parent_branch.clone(),
    };
    let branch_head = source
        .head
        .as_ref()
        .ok_or_else(|| OakError::Server(format!("remote branch '{branch}' has no head")))?;

    let mut heads = vec![branch_head.clone()];
    if let Some(head) = target.head.as_ref() {
        heads.push(head.clone());
    }
    let mut preparation_budget = crate::commands::blob_fetch::ReviewPreparationBudget::new();
    preparation_budget.record_branch_list_request(); // the one listing above
    crate::commands::blob_fetch::ensure_review_commits_with_budget(
        repo,
        &remote.remote_url,
        &remote.owner,
        &remote.repo_name,
        remote.token.as_deref(),
        &heads,
        &mut preparation_budget,
    )
    .await?;
    if prepare_ancestry && target.head.is_some() {
        prepare_remote_review_ancestry(repo, remote, &source, &target, &mut preparation_budget)
            .await?;
    } else {
        prepare_remote_review_bases_from_snapshots(
            repo,
            remote,
            std::slice::from_ref(&source),
            &target,
            &mut preparation_budget,
        )
        .await?;
    }
    Ok(RemoteReviewPreparation {
        workspace,
        source,
        target,
        budget: preparation_budget,
    })
}

/// Bounded frontier hydration for one pinned review pair.
/// Batch triage/train retain their existing failure-isolation behavior.
async fn prepare_remote_review_ancestry(
    repo: &oak_core::SqliteRepository,
    remote: &crate::commands::branch::RemoteIdentity,
    source: &RemoteAnalysisBranch,
    target: &RemoteAnalysisBranch,
    budget: &mut crate::commands::blob_fetch::ReviewPreparationBudget,
) -> Result<()> {
    const MAX_EXACT_COMMITS: usize = 256;
    let mut requested: std::collections::BTreeSet<String> = source
        .head
        .iter()
        .chain(target.head.iter())
        .map(ToString::to_string)
        .collect();
    let mut uncertified_candidate_rounds = 0usize;
    loop {
        budget.check_deadline()?;
        let resolution = crate::commands::merge::resolve_merge_base_identity_from_heads(
            repo,
            &source.name,
            source.head.as_ref(),
            source.parent.as_deref(),
            &target.name,
            target.head.as_ref(),
        )?;
        budget.check_deadline()?;
        let missing = match resolution {
            crate::commands::merge::MergeBaseIdentity::Unavailable(
                crate::commands::merge::MergeBaseUnavailable::IncompleteAncestry {
                    missing,
                    link_gaps,
                },
            ) => {
                // Fetch exactly the blocking gaps first. When a candidate stays
                // uncertified for a second round, also fetch its first-parent
                // gap so deep blocking chains (e.g. a merged branch forked
                // below the candidate) can link into its ancestry instead of
                // being walked to the root; the certification rule itself is
                // unchanged by what is fetched.
                if link_gaps.is_empty() {
                    uncertified_candidate_rounds = 0;
                    missing
                } else {
                    uncertified_candidate_rounds += 1;
                    let mut wanted = missing;
                    if uncertified_candidate_rounds >= 2 {
                        wanted.extend(
                            link_gaps
                                .into_iter()
                                .filter(|gap| !requested.contains(gap.as_str())),
                        );
                    }
                    wanted
                }
            }
            crate::commands::merge::MergeBaseIdentity::Commit(base) => {
                requested.insert(base.to_string());
                if requested.len() > MAX_EXACT_COMMITS {
                    return Err(OakError::Server(
                        "review preparation incomplete: cumulative exact-commit budget exceeded"
                            .into(),
                    ));
                }
                return crate::commands::blob_fetch::ensure_review_commits_with_budget(
                    repo,
                    &remote.remote_url,
                    &remote.owner,
                    &remote.repo_name,
                    remote.token.as_deref(),
                    &[base],
                    budget,
                )
                .await;
            }
            _ => return Ok(()),
        };
        let missing: std::collections::BTreeSet<_> =
            missing.into_iter().map(|hash| hash.to_string()).collect();
        if missing.is_empty() || missing.iter().any(|hash| requested.contains(hash)) {
            return Err(OakError::Server(
                "review preparation incomplete: ancestry hydration made no progress".into(),
            ));
        }
        if requested.len().saturating_add(missing.len()) > MAX_EXACT_COMMITS {
            return Err(OakError::Server(
                "review preparation incomplete: cumulative exact-commit budget exceeded".into(),
            ));
        }
        requested.extend(missing.iter().cloned());
        crate::commands::blob_fetch::ensure_review_commits_with_budget(
            repo,
            &remote.remote_url,
            &remote.owner,
            &remote.repo_name,
            remote.token.as_deref(),
            &missing.into_iter().map(Hash).collect::<Vec<_>>(),
            budget,
        )
        .await?;
    }
}

pub(crate) async fn prepare_remote_review_bases_from_snapshots(
    repo: &oak_core::SqliteRepository,
    remote: &crate::commands::branch::RemoteIdentity,
    branches: &[RemoteAnalysisBranch],
    against: &RemoteAnalysisBranch,
    budget: &mut crate::commands::blob_fetch::ReviewPreparationBudget,
) -> Result<()> {
    let mut bases = std::collections::BTreeSet::new();
    for branch in branches {
        budget.check_deadline()?;
        if let crate::commands::merge::MergeBaseIdentity::Commit(base) =
            crate::commands::merge::resolve_merge_base_identity_from_heads(
                repo,
                &branch.name,
                branch.head.as_ref(),
                branch.parent.as_deref(),
                &against.name,
                against.head.as_ref(),
            )?
        {
            bases.insert(base.to_string());
        }
    }
    crate::commands::blob_fetch::ensure_review_commits_with_budget(
        repo,
        &remote.remote_url,
        &remote.owner,
        &remote.repo_name,
        remote.token.as_deref(),
        &bases.into_iter().map(Hash).collect::<Vec<_>>(),
        budget,
    )
    .await
}

/// Machine-readable endpoint diff — the `--json` twin of `oak diff <rev>
/// [<rev>]`. Resolves the same manifest pairs the human renderers use
/// ([`branch_mode_manifests`] / endpoint manifests), so JSON and hunks can
/// never disagree about what changed. Returns whether differences were
/// found, for `--exit-code`.
/// Windowing and hunk options shared by the `oak diff --json` emitters.
#[derive(Debug, Clone, Copy)]
pub struct DiffJsonOptions {
    pub changed_files_limit: Option<usize>,
    pub changed_files_offset: usize,
    /// Include unified hunks per returned file.
    pub hunks: bool,
    /// Byte budget across all returned patches; once exceeded, remaining
    /// files carry `patch_omitted: true`.
    pub max_bytes: Option<usize>,
    /// `-U/--unified` context lines for `--hunks` patches. Honoring this
    /// matters for budgets: `-U 0` is how a caller squeezes more files
    /// under `--max-bytes`.
    pub context: usize,
    /// Force oversized text patches in `--hunks`; NUL-containing binary data
    /// is still omitted as binary.
    pub force_text: bool,
    /// `--line-numbers` (fb-334): add structured, line-numbered `hunks` next
    /// to each returned `patch`.
    pub line_numbers: bool,
}

impl Default for DiffJsonOptions {
    fn default() -> Self {
        Self {
            changed_files_limit: None,
            changed_files_offset: 0,
            hunks: false,
            max_bytes: None,
            context: oak_core::DEFAULT_CONTEXT_LINES,
            force_text: false,
            line_numbers: false,
        }
    }
}

pub(crate) fn endpoint_diff_json(
    path: &Path,
    endpoints: &[crate::commands::diff::Endpoint],
    paths: &[std::path::PathBuf],
    against: Option<&str>,
    mode: Option<DiffMode>,
    options: DiffJsonOptions,
) -> Result<bool> {
    use crate::commands::diff::Endpoint;

    let DiffJsonOptions {
        changed_files_limit,
        changed_files_offset,
        hunks,
        max_bytes,
        context,
        force_text,
        line_numbers,
    } = options;
    validate_changed_files_window(changed_files_limit)?;
    let ctx = crate::commands::diff::DiffWorkspace::resolve(path)?;
    let repo = ctx.open()?;
    let filters = crate::commands::diff::resolve_filters(path, &ctx.work_tree, paths)?;

    // Resolve endpoints to (label pair, mode label, change set, base
    // manifest, caveats, command stub), mirroring `diff::endpoint_source`
    // case by case. The stub spells the canonical invocation with defaults
    // resolved (explicit --against/--mode), matching the human footer.
    let (
        base_label,
        target_label,
        mode_label,
        changes,
        base_manifest,
        caveats,
        conflict_paths,
        stub,
        evidence_kind,
    ) = match endpoints {
        [Endpoint::Branch(branch)] => {
            let against = match against {
                Some(name) => name.to_string(),
                None => repo
                    .get_branch(branch)?
                    .and_then(|row| row.parent_branch)
                    .unwrap_or_else(|| oak_core::DEFAULT_BRANCH.to_string()),
            };
            let mode = mode.unwrap_or(DiffMode::Contribution);
            let data = branch_mode_manifests(repo.as_ref(), branch, &against, mode)?;
            let changes =
                crate::commands::diff::filter_changes(data.changes(repo.as_ref())?, &filters);
            let stub = endpoint_command_stub(endpoints, Some(&against), Some(mode));
            let evidence_kind = evidence_kind_for_source(&data.base_source);
            (
                against,
                branch.clone(),
                mode.as_str(),
                changes,
                data.base,
                data.caveats,
                data.conflict_paths,
                stub,
                evidence_kind,
            )
        }
        [Endpoint::Commit(hash)] => {
            if against.is_some() || mode.is_some() {
                return Err(OakError::InvalidArgument(
                    "--against/--mode apply to branch endpoints; `oak diff <commit>` always compares the commit to the working tree".to_string(),
                ));
            }
            let base_manifest = manifest_for_head(repo.as_ref(), Some(hash))?;
            let (changes, _blobs) = crate::commands::commit::compute_worktree_changes_vs_manifest(
                repo.as_ref(),
                &ctx.work_tree,
                &base_manifest,
            )?;
            let changes = crate::commands::diff::filter_changes(changes, &filters);
            (
                Endpoint::Commit(hash.clone()).display(),
                "working_tree".to_string(),
                "commit_vs_working_tree",
                changes,
                base_manifest,
                Vec::new(),
                Vec::new(),
                endpoint_command_stub(endpoints, None, None),
                EVIDENCE_SNAPSHOT,
            )
        }
        [base, target] => {
            if against.is_some() {
                return Err(OakError::InvalidArgument(
                    "--against conflicts with two explicit revisions; the first revision is the base".to_string(),
                ));
            }
            let (base_manifest, changes, mode_label, caveats, conflict_paths, stub, evidence_kind) =
                if let (Endpoint::Branch(base_branch), Endpoint::Branch(target_branch)) =
                    (base, target)
                {
                    let mode = mode.unwrap_or(DiffMode::Tree);
                    let data =
                        branch_mode_manifests(repo.as_ref(), target_branch, base_branch, mode)?;
                    let changes = data.changes(repo.as_ref())?;
                    let evidence_kind = evidence_kind_for_source(&data.base_source);
                    (
                        data.base,
                        changes,
                        mode.as_str(),
                        data.caveats,
                        data.conflict_paths,
                        endpoint_command_stub(endpoints, None, Some(mode)),
                        evidence_kind,
                    )
                } else {
                    if mode.is_some_and(|m| m != DiffMode::Tree) {
                        return Err(OakError::InvalidArgument(
                            "--mode contribution/net-merge needs two branch endpoints; commit pairs always use a tree diff".to_string(),
                        ));
                    }
                    let base_manifest = endpoint_manifest(repo.as_ref(), base)?;
                    let target_manifest = endpoint_manifest(repo.as_ref(), target)?;
                    let changes = diff_manifests_with_content_renames(
                        repo.as_ref(),
                        &base_manifest,
                        &target_manifest,
                    )?;
                    (
                        base_manifest,
                        changes,
                        "tree",
                        Vec::new(),
                        Vec::new(),
                        endpoint_command_stub(endpoints, None, None),
                        EVIDENCE_SNAPSHOT,
                    )
                };
            let changes = crate::commands::diff::filter_changes(changes, &filters);
            (
                base.display(),
                target.display(),
                mode_label,
                changes,
                base_manifest,
                caveats,
                conflict_paths,
                stub,
                evidence_kind,
            )
        }
        _ => {
            return Err(OakError::InvalidArgument(
                "oak diff accepts at most two revisions".to_string(),
            ))
        }
    };

    // Scope conflicts to the user's path filters, like every change row.
    let conflict_paths: Vec<String> = conflict_paths
        .into_iter()
        .filter(|path| filters.is_empty() || crate::commands::diff::path_matches(path, &filters))
        .collect();

    let worktree_side = matches!(endpoints, [Endpoint::Commit(_)]);
    let changed_files = if worktree_side {
        summarize_worktree_changes(repo.as_ref(), &ctx.work_tree, &changes)?
    } else {
        summarize_manifest_changes(repo.as_ref(), &changes)?
    };

    let changed_file_count = changed_files.len();
    let next_command = changed_files_limit.map(|limit| {
        format!(
            "{stub} --json --changed-files-limit {limit} --changed-files-offset {}",
            changed_files_offset.saturating_add(limit)
        )
    });
    let (mut changed_files, changed_files_page) = window_changed_files(
        &changed_files,
        changed_files_limit,
        changed_files_offset,
        next_command,
    );
    let hunks_truncated = if hunks && !worktree_side {
        attach_patches_from_store(
            repo.as_ref(),
            &Some(base_manifest),
            &changes,
            &mut changed_files,
            max_bytes,
            context,
            force_text,
        )?
    } else if hunks {
        attach_patches(
            repo.as_ref(),
            &ctx.work_tree,
            &Some(base_manifest),
            &changes,
            None,
            &mut changed_files,
            max_bytes,
            context,
            force_text,
        )?
    } else {
        false
    };
    qualify_snapshot_rows(&mut changed_files, evidence_kind);
    if line_numbers {
        hunks::attach_line_numbers(&mut changed_files);
    }
    let mut caveats = caveats;
    caveats.push("No remote fetch was performed; local branch state may be behind.".to_string());

    let conflict_file_count = conflict_paths.len();
    let mut recommended_next_commands = vec![format!("{stub} --print"), format!("{stub} --stat")];
    if !hunks {
        recommended_next_commands.insert(0, format!("{stub} --json --hunks"));
    }
    if hunks_truncated {
        let flags = hunk_followup_flags("--json --hunks", line_numbers);
        for command in omitted_patch_commands_with_flags(&stub, &changed_files, &flags)
            .into_iter()
            .rev()
        {
            recommended_next_commands.insert(0, command);
        }
    }

    output::print_json(&DiffJson {
        schema_version: SCHEMA_VERSION,
        kind: "endpoint_diff",
        diff_mode: mode_label,
        evidence_kind: Some(evidence_kind),
        branch: Some(target_label),
        against: Some(base_label),
        branch_head: None,
        parent: None,
        changed_file_count,
        changed_files,
        changed_files_page,
        files_identical_to_against: None,
        hunks_truncated,
        conflict_file_count,
        conflict_files: conflict_paths,
        // Endpoint diffs do not compute lineage; omitting the field is the
        // honest shape (an all-null stub with branch_commit_count 0 would
        // be indistinguishable from real zeros).
        merge_lineage_evidence: None,
        acquisition: None,
        ancestry_diagnostic: None,
        caveats,
        recommended_next_commands,
    })?;
    // Predicted conflicts are differences too: a conflicts-only net-merge
    // diff must not exit 0 as if the branches were merge-identical.
    Ok(changed_file_count > 0 || conflict_file_count > 0)
}

/// Fill `patch` on each windowed file summary from the same
/// [`crate::commands::diff::render_change_lines_with_context`] pipeline the human
/// renderers use, under an optional byte budget.
///
/// Budget semantics are strict-prefix: files are patched in order until one
/// would overflow `max_bytes`; that file and everything after it get
/// `patch_omitted: true`. Deterministic, so a caller can resume with a path
/// filter or the page cursor. Returns whether anything was omitted.
#[allow(clippy::too_many_arguments)] // internal seam with two call sites in this file
fn attach_patches(
    repo: &dyn Repository,
    work_tree: &Path,
    base_manifest: &Option<Manifest>,
    changes: &[FileChange],
    snapshot: Option<&HashMap<Hash, Vec<u8>>>,
    summaries: &mut [FileSummaryJson],
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
) -> Result<bool> {
    let base_files: HashMap<&str, &ManifestEntry> = base_manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry))
                .collect()
        })
        .unwrap_or_default();
    let by_path: HashMap<&str, &FileChange> = changes
        .iter()
        .map(|change| (change.path.as_str(), change))
        .collect();

    let mut used = 0usize;
    let mut budget_exhausted = false;
    let mut omitted = false;
    for summary in summaries.iter_mut() {
        let Some(change) = by_path.get(summary.path.as_str()) else {
            continue;
        };
        if budget_exhausted {
            omit_patch(summary, OMITTED_BYTE_BUDGET);
            continue;
        }
        let lines = if let Some(blobs) = snapshot {
            match crate::commands::diff::render_change_lines_from_snapshot(
                repo,
                &base_files,
                change,
                blobs,
                context,
                force_text,
            ) {
                Ok(lines) => lines,
                Err(OakError::IncompleteBlobData { .. }) => {
                    // No live-file fallback for unavailable captured content.
                    // Missing content is per-file: it never spends the byte
                    // budget or hides later files whose bytes are local.
                    omit_patch(summary, OMITTED_MISSING_BLOB);
                    omitted = true;
                    continue;
                }
                Err(error) => return Err(error),
            }
        } else {
            crate::commands::diff::render_change_lines_with_context_and_text(
                repo,
                work_tree,
                &base_files,
                change,
                context,
                force_text,
            )?
        };
        let mut patch = lines.join("\n");
        patch.push('\n');
        if max_bytes.is_some_and(|budget| used + patch.len() > budget) {
            budget_exhausted = true;
            omitted = true;
            omit_patch(summary, OMITTED_BYTE_BUDGET);
            continue;
        }
        used += patch.len();
        summary.patch = Some(patch);
    }
    Ok(omitted)
}

#[allow(clippy::too_many_arguments)]
fn attach_branch_patches_from_store(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
    hunks: bool,
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
    summaries: &mut [FileSummaryJson],
) -> Result<bool> {
    if !hunks {
        return Ok(false);
    }
    let manifests = branch_mode_manifests(repo, branch, against, diff_mode)?;
    let changes = manifests.changes(repo)?;
    attach_patches_from_store(
        repo,
        &Some(manifests.base),
        &changes,
        summaries,
        max_bytes,
        context,
        force_text,
    )
}

/// Patch rendering for remote diff is derived from the pinned comparison,
/// never by resolving the same branch names through local refs. Net-merge
/// hunks retain the pinned predicted manifest and its in-memory clean-merge
/// blob overlay, so a complete remote prediction remains renderable.
#[allow(clippy::too_many_arguments)]
fn attach_remote_branch_patches_from_snapshot(
    repo: &dyn Repository,
    comparison: &BranchComparison,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
    hunks: bool,
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
    summaries: &mut [FileSummaryJson],
) -> Result<bool> {
    if !hunks {
        return Ok(false);
    }
    let base = match diff_mode {
        DiffMode::Tree => comparison.comparison_manifest.clone(),
        DiffMode::Contribution => match comparison.fork_point.as_ref() {
            Some(fork) => manifest_for_head(repo, Some(fork))?,
            None => {
                for summary in &mut *summaries {
                    omit_patch(summary, OMITTED_FORK_UNAVAILABLE);
                }
                return Ok(!summaries.is_empty());
            }
        },
        DiffMode::NetMerge => {
            return attach_remote_net_merge_patches(
                repo, comparison, branch, against, max_bytes, context, force_text, summaries,
            )
        }
    };
    let changes = diff_manifests_with_content_renames(repo, &base, &comparison.branch_manifest)?;
    attach_patches_from_store(
        repo,
        &Some(base),
        &changes,
        summaries,
        max_bytes,
        context,
        force_text,
    )
}

#[allow(clippy::too_many_arguments)]
fn attach_remote_net_merge_patches(
    repo: &dyn Repository,
    comparison: &BranchComparison,
    branch: &str,
    against: &str,
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
    summaries: &mut [FileSummaryJson],
) -> Result<bool> {
    let Some(against_head) = comparison.against_head.as_ref() else {
        for summary in &mut *summaries {
            omit_patch(summary, OMITTED_PREDICTION_UNAVAILABLE);
        }
        return Ok(!summaries.is_empty());
    };
    let prediction = predict_merge_against(
        repo,
        branch,
        comparison.branch_head.as_ref(),
        comparison.parent.as_deref(),
        against,
        &comparison.branch_manifest,
        against_head,
    )?;
    let Some(base) = prediction.against_manifest else {
        for summary in &mut *summaries {
            omit_patch(summary, OMITTED_PREDICTION_UNAVAILABLE);
        }
        return Ok(!summaries.is_empty());
    };
    let changes = drop_predicted_conflicts(
        diff_manifests_with_merged_blobs(
            repo,
            &base,
            &prediction.merged_manifest,
            &prediction.merged_blobs,
        )?,
        &prediction.conflict_paths,
    );
    attach_patches_from_store_with_overlay(
        repo,
        &Some(base),
        &changes,
        &prediction.merged_blobs,
        summaries,
        max_bytes,
        context,
        force_text,
    )
}

fn attach_patches_from_store(
    repo: &dyn Repository,
    base_manifest: &Option<Manifest>,
    changes: &[FileChange],
    summaries: &mut [FileSummaryJson],
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
) -> Result<bool> {
    attach_patches_from_store_with_overlay(
        repo,
        base_manifest,
        changes,
        &HashMap::new(),
        summaries,
        max_bytes,
        context,
        force_text,
    )
}

#[allow(clippy::too_many_arguments)]
fn attach_patches_from_store_with_overlay(
    repo: &dyn Repository,
    base_manifest: &Option<Manifest>,
    changes: &[FileChange],
    merged_blobs: &HashMap<Hash, Vec<u8>>,
    summaries: &mut [FileSummaryJson],
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
) -> Result<bool> {
    let base_files: HashMap<&str, &ManifestEntry> = base_manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry))
                .collect()
        })
        .unwrap_or_default();
    let by_path: HashMap<&str, &FileChange> = changes
        .iter()
        .map(|change| (change.path.as_str(), change))
        .collect();

    let mut used = 0usize;
    let mut budget_exhausted = false;
    let mut omitted = false;
    for summary in summaries.iter_mut() {
        let Some(change) = by_path.get(summary.path.as_str()) else {
            continue;
        };
        if budget_exhausted {
            omit_patch(summary, OMITTED_BYTE_BUDGET);
            continue;
        }
        let Some(lines) = render_change_lines_from_store_with_overlay(
            repo,
            &base_files,
            change,
            merged_blobs,
            context,
            force_text,
        )?
        else {
            // fb-328: one missing blob is that file's problem only; later
            // files with local bytes still get their patches.
            omit_patch(summary, OMITTED_MISSING_BLOB);
            omitted = true;
            continue;
        };
        let mut patch = lines.join("\n");
        patch.push('\n');
        if max_bytes.is_some_and(|budget| used + patch.len() > budget) {
            budget_exhausted = true;
            omitted = true;
            omit_patch(summary, OMITTED_BYTE_BUDGET);
            continue;
        }
        used += patch.len();
        summary.patch = Some(patch);
    }
    Ok(omitted)
}

fn render_change_lines_from_store_with_overlay(
    repo: &dyn Repository,
    base_files: &HashMap<&str, &ManifestEntry>,
    change: &FileChange,
    merged_blobs: &HashMap<Hash, Vec<u8>>,
    context: usize,
    force_text: bool,
) -> Result<Option<Vec<String>>> {
    let Some((old_bytes, new_bytes)) =
        change_bytes_from_store_with_overlay(repo, base_files, change, merged_blobs)?
    else {
        return Ok(None);
    };
    let path = change.old_path.as_deref().unwrap_or(&change.path);
    let max_text_bytes = (!force_text).then_some(oak_core::MAX_TEXT_DIFF_BYTES);
    if let Some(notice) =
        oak_core::binary_or_oversize_notice(path, &old_bytes, &new_bytes, max_text_bytes)
    {
        return Ok(Some(vec![
            format!("diff --oak a/{path} b/{}", change.path),
            notice,
        ]));
    }
    let old_text = String::from_utf8_lossy(&old_bytes);
    let new_text = String::from_utf8_lossy(&new_bytes);
    let diff = FileDiff::new(path, &old_text, &new_text);
    let mut lines = Vec::new();
    lines.push(format!("diff --oak a/{path} b/{}", change.path));
    lines.push(format!("--- a/{path}"));
    lines.push(format!("+++ b/{}", change.path));
    // Shared hunk-body renderer: header, prefixed lines and the
    // `\ No newline at end of file` marker, identical to `oak diff --print`.
    for hunk in diff.hunks(context) {
        lines.extend(hunk.unified_lines());
    }
    Ok(Some(lines))
}

fn change_bytes_from_store_with_overlay(
    repo: &dyn Repository,
    base_files: &HashMap<&str, &ManifestEntry>,
    change: &FileChange,
    merged_blobs: &HashMap<Hash, Vec<u8>>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let old_path = change.old_path.as_deref().unwrap_or(&change.path);
    let old_bytes = match change.change_type {
        ChangeType::Added => Some(Vec::new()),
        _ => blob_bytes_from_store(repo, old_path, &change.old_blob_hash, base_files)?,
    };
    let new_bytes = match change.change_type {
        ChangeType::Deleted => Some(Vec::new()),
        _ => match &change.new_blob_hash {
            Some(hash) => match merged_blobs.get(hash) {
                Some(content) => Some(content.clone()),
                None => repo.get_blob(hash)?.map(|blob| blob.content),
            },
            None => None,
        },
    };
    Ok(old_bytes.zip(new_bytes))
}

fn blob_bytes_from_store(
    repo: &dyn Repository,
    path: &str,
    recorded: &Option<Hash>,
    base_files: &HashMap<&str, &ManifestEntry>,
) -> Result<Option<Vec<u8>>> {
    let hash = recorded
        .as_ref()
        .or_else(|| base_files.get(path).map(|entry| &entry.blob_hash));
    match hash {
        Some(hash) => Ok(repo.get_blob(hash)?.map(|blob| blob.content)),
        None => Ok(Some(Vec::new())),
    }
}

const OMITTED_BYTE_BUDGET: &str = "byte_budget";
const OMITTED_MISSING_BLOB: &str = "missing_blob";
const OMITTED_REMOTE_CONTENT_BUDGET: &str = "remote_content_budget";
const OMITTED_REMOTE_CONTENT_UNAVAILABLE: &str = "remote_content_unavailable";
const OMITTED_FORK_UNAVAILABLE: &str = "fork_unavailable";
const OMITTED_PREDICTION_UNAVAILABLE: &str = "merge_prediction_unavailable";

fn omit_patch(summary: &mut FileSummaryJson, reason: &'static str) {
    summary.patch = None;
    summary.patch_omitted = true;
    summary.patch_omitted_reason = Some(reason);
}

/// Only omissions a narrower rerun can actually resolve earn a per-file
/// command: the exhausted `--max-bytes` budget (dropped in the rerun), or
/// the remote hydration budget (a single-path rerun hydrates just that
/// file). Missing or unservable content would only loop (fb-328/fb-485).
fn omission_is_rerunnable(file: &FileSummaryJson) -> bool {
    file.patch_omitted
        && matches!(
            file.patch_omitted_reason,
            Some(OMITTED_BYTE_BUDGET) | Some(OMITTED_REMOTE_CONTENT_BUDGET)
        )
}

fn append_hunk_flags(
    command: &mut String,
    hunks: bool,
    max_bytes: Option<usize>,
    context: usize,
    force_text: bool,
) {
    if !hunks {
        return;
    }
    command.push_str(" --hunks");
    if let Some(max_bytes) = max_bytes {
        command.push_str(&format!(" --max-bytes {max_bytes}"));
    }
    if context != oak_core::DEFAULT_CONTEXT_LINES {
        command.push_str(&format!(" -U {context}"));
    }
    if force_text {
        command.push_str(" --text");
    }
}

/// How many per-file patch-fetch commands a truncated `--hunks` payload
/// names before switching to a single pattern note — bounded so a huge
/// truncation stays token-frugal while every path is still fetchable.
const OMITTED_PATCH_COMMAND_LIMIT: usize = 10;

/// Quote a path for embedding in a recommended shell command: bare when it
/// is plainly safe, single-quoted (with embedded quotes escaped the POSIX
/// way) when it carries spaces or shell metacharacters.
pub(crate) fn shell_quote_path(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+'));
    if plain {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// One ready-to-run fetch command per `patch_omitted` file (first
/// [`OMITTED_PATCH_COMMAND_LIMIT`] of them, plus a pattern note when more
/// were omitted) — deterministic, so a caller can drain the budget
/// mechanically instead of re-deriving flags per file.
#[cfg(test)] // production call sites pass explicit flags (hunk_followup_flags)
fn omitted_patch_commands(stub: &str, changed_files: &[FileSummaryJson]) -> Vec<String> {
    let output_flags = if stub.contains(" --hunks") {
        "--json"
    } else {
        "--json --hunks"
    };
    omitted_patch_commands_with_flags(stub, changed_files, output_flags)
}

/// Output flags for a per-file follow-up of a truncated `--hunks` payload:
/// the rerun must keep the caller's `--line-numbers` (fb-334) or it would
/// silently return a different shape than the page it completes.
fn hunk_followup_flags(base: &str, line_numbers: bool) -> String {
    if line_numbers {
        format!("{base} --line-numbers")
    } else {
        base.to_string()
    }
}

fn omitted_patch_commands_with_flags(
    stub: &str,
    changed_files: &[FileSummaryJson],
    output_flags: &str,
) -> Vec<String> {
    per_file_commands(stub, changed_files, output_flags, omission_is_rerunnable)
}

/// A local branch diff whose bytes are not in the object store cannot be
/// fixed by re-running it; the checkout-free `--remote` variant hydrates
/// just those files (bounded, hash-verified, no ref changes) instead of
/// steering to a mutating `oak fetch` (fb-338/fb-485).
///
/// A local diff cannot know whether the branch exists on the remote (it may
/// never have been pushed), so the suggestion is one conditional comment line
/// rather than a command that could fail with "branch not found".
fn missing_content_remote_commands(
    branch: &str,
    remote_stub: &str,
    changed_files: &[FileSummaryJson],
) -> Vec<String> {
    let missing = changed_files
        .iter()
        .filter(|file| {
            file.patch_omitted_reason == Some(OMITTED_MISSING_BLOB)
                || file.content_unavailable_reason == Some(OMITTED_MISSING_BLOB)
        })
        .count();
    if missing == 0 {
        return Vec::new();
    }
    vec![format!(
        "# {missing} file(s) have no local content (missing_blob); if '{branch}' is pushed, hydrate them checkout-free with: {remote_stub} --json --hunks -- <path>"
    )]
}

fn per_file_commands(
    stub: &str,
    changed_files: &[FileSummaryJson],
    output_flags: &str,
    include: impl Fn(&FileSummaryJson) -> bool,
) -> Vec<String> {
    let omitted: Vec<&str> = changed_files
        .iter()
        .filter(|file| include(file))
        .map(|file| file.path.as_str())
        .collect();
    let mut commands: Vec<String> = omitted
        .iter()
        .take(OMITTED_PATCH_COMMAND_LIMIT)
        .map(|path| format!("{stub} {output_flags} -- {}", shell_quote_path(path)))
        .collect();
    if omitted.len() > OMITTED_PATCH_COMMAND_LIMIT {
        commands.push(format!(
            "# {} more patch_omitted files; fetch each with: {stub} {output_flags} -- <path>",
            omitted.len() - OMITTED_PATCH_COMMAND_LIMIT
        ));
    }
    commands
}

/// The exact `oak diff …` invocation (minus output flags) that reproduces
/// an endpoint diff — used to build self-describing next commands.
pub(crate) fn endpoint_command_stub(
    endpoints: &[crate::commands::diff::Endpoint],
    against: Option<&str>,
    mode: Option<DiffMode>,
) -> String {
    let mut stub = String::from("oak diff");
    for endpoint in endpoints {
        stub.push(' ');
        stub.push_str(&output::shell_quote(&endpoint.display()));
    }
    if let Some(against) = against {
        stub.push_str(&format!(" --against {}", output::shell_quote(against)));
    }
    if let Some(mode) = mode {
        stub.push_str(&format!(" --mode {}", mode.as_str()));
    }
    stub
}

fn endpoint_manifest(
    repo: &dyn Repository,
    endpoint: &crate::commands::diff::Endpoint,
) -> Result<Manifest> {
    use crate::commands::diff::Endpoint;
    match endpoint {
        Endpoint::Branch(name) => {
            let head = crate::commands::commit::resolve_effective_head(repo, name)?;
            manifest_for_head(repo, head.as_ref())
        }
        Endpoint::Commit(hash) => manifest_for_head(repo, Some(hash)),
    }
}

pub fn worktree_diff_json(
    path: &Path,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
) -> Result<bool> {
    worktree_diff_json_with_scope(path, paths, options, false)
}

pub(crate) fn current_branch_diff_json(
    path: &Path,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
) -> Result<bool> {
    worktree_diff_json_with_scope(path, paths, options, true)
}

fn worktree_diff_json_with_scope(
    path: &Path,
    paths: &[std::path::PathBuf],
    options: DiffJsonOptions,
    whole_branch: bool,
) -> Result<bool> {
    let DiffJsonOptions {
        changed_files_limit,
        changed_files_offset,
        hunks,
        max_bytes,
        context,
        force_text,
        line_numbers,
    } = options;
    if changed_files_limit == Some(0) {
        return Err(OakError::InvalidArgument(
            "--changed-files-limit must be greater than 0".to_string(),
        ));
    }
    let ctx = crate::commands::diff::DiffWorkspace::resolve(path)?;
    let repo = ctx.open()?;
    let filters = crate::commands::diff::resolve_filters(path, &ctx.work_tree, paths)?;
    let branch_source = if whole_branch {
        Some(crate::commands::diff::branch_worktree_source(
            repo.as_ref(),
            &ctx.work_tree,
        )?)
    } else {
        None
    };
    // A mount's dirty bytes live in its overlay; read them from the snapshot
    // the change scan returned rather than back through the mount point.
    let mut mount_blobs = None;
    let (changes, head, branch) = if let Some(source) = &branch_source {
        (
            source.changes.clone(),
            crate::commands::commit::resolve_effective_head(repo.as_ref(), &source.branch)?,
            Some(source.branch.clone()),
        )
    } else if ctx.checkout_context().is_none() {
        let scan = crate::commands::commit::scan_status(repo.as_ref(), &ctx.work_tree)?;
        mount_blobs = Some(scan.ephemeral_blobs);
        (scan.changes, scan.head, scan.branch_name)
    } else {
        crate::commands::commit::compute_changes_for_status(repo.as_ref(), &ctx.work_tree)?
    };
    let changes = crate::commands::diff::filter_changes(changes, &filters);
    let snapshot_blobs = branch_source
        .as_ref()
        .map(|source| &source.worktree_blobs)
        .or(mount_blobs.as_ref());
    let changed_files = if let Some(blobs) = snapshot_blobs {
        summarize_manifest_changes_with_merged_blobs(repo.as_ref(), &changes, blobs)?
    } else {
        summarize_worktree_changes(repo.as_ref(), &ctx.work_tree, &changes)?
    };
    let changed_file_count = changed_files.len();
    let stub = if whole_branch {
        "oak diff --branch"
    } else {
        "oak diff"
    };
    let path_suffix = if whole_branch && !paths.is_empty() {
        format!(
            " -- {}",
            paths
                .iter()
                .map(|p| shell_quote_path(&p.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        String::new()
    };
    let next_command = changed_files_limit.map(|limit| {
        let mut command = format!(
            "{stub} --json --changed-files-limit {limit} --changed-files-offset {}",
            changed_files_offset.saturating_add(limit)
        );
        if whole_branch {
            append_hunk_flags(&mut command, hunks, max_bytes, context, force_text);
            if hunks && line_numbers {
                command.push_str(" --line-numbers");
            }
            command.push_str(&path_suffix);
        }
        command
    });
    let (mut changed_files, changed_files_page) = window_changed_files(
        &changed_files,
        changed_files_limit,
        changed_files_offset,
        next_command,
    );
    let hunks_truncated = if hunks {
        let base_manifest = match branch_source.as_ref() {
            Some(source) => Some(source.base_manifest.clone()),
            None => match head.as_ref() {
                Some(head) => Some(manifest_for_head(repo.as_ref(), Some(head))?),
                None => None,
            },
        };
        attach_patches(
            repo.as_ref(),
            &ctx.work_tree,
            &base_manifest,
            &changes,
            snapshot_blobs,
            &mut changed_files,
            max_bytes,
            context,
            force_text,
        )?
    } else {
        false
    };
    if line_numbers {
        hunks::attach_line_numbers(&mut changed_files);
    }
    let dirty = changed_file_count > 0;
    let mut recommended = Vec::new();
    if changed_files_page
        .as_ref()
        .is_some_and(|page| page.omitted_count > 0)
    {
        recommended.push(format!("{stub} --json{path_suffix}"));
    }
    if hunks_truncated {
        if whole_branch {
            let mut flags = "--json".to_string();
            // A single-file retrieval removes the exhausted byte cap, but
            // preserves rendering choices and the exact contribution scope.
            append_hunk_flags(&mut flags, true, None, context, force_text);
            let flags = hunk_followup_flags(&flags, line_numbers);
            let mut command_files = changed_files.clone();
            if path.canonicalize()? != ctx.work_tree {
                for file in &mut command_files {
                    file.path = ctx
                        .work_tree
                        .join(&file.path)
                        .to_string_lossy()
                        .into_owned();
                }
            }
            recommended.extend(omitted_patch_commands_with_flags(
                stub,
                &command_files,
                &flags,
            ));
        } else {
            let flags = hunk_followup_flags("--json --hunks", line_numbers);
            recommended.extend(omitted_patch_commands_with_flags(
                stub,
                &changed_files,
                &flags,
            ));
        }
    }
    if dirty {
        if !hunks {
            let mut command = format!("{stub} --json --hunks");
            if whole_branch {
                command = format!("{stub} --json");
                append_hunk_flags(&mut command, true, None, context, force_text);
            }
            command.push_str(&path_suffix);
            recommended.push(command);
        }
        recommended.push(format!("{stub} --print{path_suffix}"));
        if !whole_branch {
            // Never while an update is interrupted: the dirty tree is partly
            // its unfinished work, and commit is refused until recovery.
            let interrupted = crate::resolve::resolve(&ctx.work_tree)
                .ok()
                .and_then(|checkout| crate::worktree_update::pending(&checkout.oak_dir));
            match interrupted {
                Some(interrupted) => recommended.extend(interrupted.next_commands),
                None => recommended.push("oak commit".to_string()),
            }
        }
    } else {
        recommended.push("oak status --json".to_string());
    }

    let lineage = if let Some(source) = &branch_source {
        let own_head = repo.get_branch_head(&source.branch)?;
        LineageJson {
            branch_parent: Some(source.parent.clone()),
            branch_own_head: own_head.as_ref().map(ToString::to_string),
            branch_effective_head: head.as_ref().map(ToString::to_string),
            against_head: crate::commands::commit::resolve_effective_head(
                repo.as_ref(),
                &source.parent,
            )?
            .as_ref()
            .map(ToString::to_string),
            comparison_head: source.fork.as_ref().map(ToString::to_string),
            comparison_source: "working_tree_vs_fork_point".to_string(),
            fork_point: source.fork.as_ref().map(ToString::to_string),
            branch_commit_count: repo.count_commits_for_branch(&source.branch)?,
            caveats: source.caveats.clone(),
        }
    } else {
        LineageJson {
            branch_parent: None,
            branch_own_head: head.as_ref().map(ToString::to_string),
            branch_effective_head: head.as_ref().map(ToString::to_string),
            against_head: head.as_ref().map(ToString::to_string),
            comparison_head: head.as_ref().map(ToString::to_string),
            comparison_source: "working_tree_vs_head".to_string(),
            fork_point: None,
            branch_commit_count: 0,
            caveats: Vec::new(),
        }
    };
    output::print_json(&DiffJson {
        schema_version: SCHEMA_VERSION,
        kind: if whole_branch {
            "current_branch_diff"
        } else {
            "working_tree_diff"
        },
        diff_mode: if whole_branch {
            "contribution"
        } else {
            "working_tree"
        },
        evidence_kind: whole_branch.then_some(EVIDENCE_CONTRIBUTION),
        branch,
        against: Some(
            branch_source
                .as_ref()
                .map_or("HEAD", |s| s.parent.as_str())
                .to_string(),
        ),
        branch_head: head.as_ref().map(ToString::to_string),
        parent: branch_source.as_ref().map(|s| s.parent.clone()),
        changed_file_count,
        changed_files,
        changed_files_page,
        files_identical_to_against: None,
        hunks_truncated,
        conflict_file_count: 0,
        conflict_files: Vec::new(),
        merge_lineage_evidence: Some(lineage),
        acquisition: None,
        ancestry_diagnostic: None,
        caveats: if whole_branch {
            vec![
                "Contribution uses the locally available fork and a non-persisting worktree scan; no remote fetch or merge prediction was performed.".to_string(),
                "Sparse checkout and path permissions limit the visible scope; excluded paths are not reported as deletions.".to_string(),
                "Branch heads and branch_commit_count describe local committed state, not the dirty result or a pinned atomic filesystem snapshot.".to_string(),
            ]
        } else {
            vec!["Working-tree diff was computed from local filesystem state only.".to_string()]
        },
        recommended_next_commands: recommended,
    })?;
    Ok(dirty)
}

/// Whether a recommendation list contains an actual merge (`oak merge ...`),
/// as opposed to the dry run.
fn recommends_merge(commands: &[String]) -> bool {
    commands.iter().any(|command| {
        (command == "oak merge" || command.starts_with("oak merge "))
            && !command.contains("--dry-run")
    })
}

/// `oak merge --dry-run --json`: predict the merge and certify the prediction.
///
/// Certification needs the target head this merge would actually land on, so
/// a `main` target is verified against the remote first (one head request;
/// `main` is fetched only when it moved — no working-tree or branch change).
/// With `offline`, or when the remote can't be reached, the prediction is
/// still computed from local data but is reported uncertified (exit 7).
pub fn merge_preview_branch_json(
    path: &Path,
    branch: Option<&str>,
    offline: bool,
    rt: &tokio::runtime::Runtime,
) -> Result<()> {
    output::route_narration_to_stderr();
    let ctx = crate::resolve::resolve(path)?;
    let repo = ctx.open()?;
    let branch_name = match branch {
        Some(name) => name.to_string(),
        None => repo
            .get_current_branch_name()?
            .ok_or_else(|| OakError::BranchNotFound("no current branch set".to_string()))?,
    };
    // The head request is made only when its answer is used: a branch
    // stacked on another local branch is assessed against that branch.
    let targets_main = repo
        .get_branch(&branch_name)?
        .and_then(|branch| branch.parent_branch)
        .is_some_and(|parent| parent == DEFAULT_BRANCH);
    let target = match (targets_main, &ctx.backend, offline) {
        (true, crate::resolve::Backend::Sqlite, false) => rt.block_on(remote_head::observe(
            repo.as_ref(),
            ObservePolicy::MustVerify,
            ObserveOptions {
                remote_override: None,
                quiet: true,
            },
        ))?,
        (true, crate::resolve::Backend::Sqlite, true)
        | (true, crate::resolve::Backend::Git { .. }, _)
        | (false, _, _) => remote_head::on_record(repo.as_ref())?,
    };
    let mut preview = merge_preview_for_branch(repo.as_ref(), &branch_name, &target)?;
    // `oak merge` is recommended only when the evidence in hand says it
    // would be accepted. The assessment cannot see the working tree; the
    // dry-run can: `oak merge` of the checked-out branch refuses a dirty
    // tree (exit 4), so checkpoint first and re-run the dry run.
    if recommends_merge(&preview.recommended_next_commands)
        && repo.get_current_branch_name()?.as_deref() == Some(branch_name.as_str())
    {
        let (changes, _, _) =
            crate::commands::commit::compute_changes_for_status(repo.as_ref(), &ctx.work_tree)?;
        if !changes.is_empty() {
            preview.recommended_next_commands = vec![
                "oak commit --json".to_string(),
                format!(
                    "oak merge --dry-run {} --json",
                    output::shell_quote(&branch_name)
                ),
            ];
            preview.merge_would_succeed = Some(false);
            preview.caveats.push(format!(
                "The working tree has {} uncommitted change(s): `oak merge` refuses a dirty tree, and they are not part of this prediction.",
                changes.len()
            ));
        }
    }
    let violations = preview.invariant_violations.clone().unwrap_or_default();
    // Fail closed: a claimed prediction with no merge_safety block at all
    // must not exit 0 as if it were certified safe (fb-105 hardening).
    let uncertified_cause = if !preview.prediction_available {
        // No prediction ran at all, so the four-tree classification never
        // ran either: nothing assessed this merge. Exiting 0 here would
        // hand automation the same signal as "certified safe" — the exact
        // hole the exit-code contract exists to close. Fail closed
        // (fb-105): reachable on any partially-fetched repo (no local
        // parent head, incomplete ancestry, missing manifests/blobs).
        Some("prediction_unavailable")
    } else {
        match preview.merge_safety.as_ref() {
            Some(safety) if safety.verdict == "uncertified" => {
                Some(safety.uncertified_cause.unwrap_or("uncertified"))
            }
            Some(_) => None,
            None => Some("merge_safety_block_missing"),
        }
    };
    // A failing verdict is reported IN the document: the same `error` body
    // the envelope would carry (code, message, next commands) is embedded
    // next to the evidence, so a non-zero exit always has `error.code` and
    // stdout still holds exactly one JSON document. Failures ABOVE this line
    // (not a repository, unresolvable branch) get the plain envelope.
    let verdict_error = if !violations.is_empty() {
        // Explicit blocking verdict: the JSON carries the canonical path
        // list (invariant_violations) and the tree evidence
        // (merge_safety.reasons); the non-zero exit makes the dry-run itself
        // fail loudly instead of reporting "clean".
        Some(OakError::MergeInvariantViolation {
            detail: format!(
                "the predicted merge result destroys target-side state the branch never touched \
                 ({}). Do not merge; rebuild the change on the current target instead \
                 (full path list in invariant_violations in the --json output).",
                crate::commands::merge_safety::bounded_path_list(&violations)
            ),
            next_commands: preview.recommended_next_commands.clone(),
        })
    } else {
        uncertified_cause.map(|cause| {
            // Distinct non-zero exit (7) so automation can tell "certified
            // safe" (0) from "unable to certify" without parsing JSON.
            let detail = if cause == "prediction_unavailable" {
                "no merge prediction could be produced from local data, so the four-tree \
                 merge-safety classification never ran (see caveats in the --json output)"
            } else {
                "details in merge_safety.reasons in the --json output"
            };
            let quoted = output::shell_quote(&branch_name);
            let next = match (&target.source, offline) {
                (RemoteHeadSource::Unverified { error }, _) => format!(
                    "The target head could not be verified against the remote ({error}); retry \
                     `oak merge --dry-run {quoted} --json` once that is resolved"
                ),
                (RemoteHeadSource::Cached { .. } | RemoteHeadSource::LocalOnly, true) => format!(
                    "--offline skips the remote check that certification needs; re-run `oak merge \
                     --dry-run {quoted} --json` without --offline"
                ),
                (
                    RemoteHeadSource::Cached { .. }
                    | RemoteHeadSource::LocalOnly
                    | RemoteHeadSource::VerifiedRemote,
                    _,
                ) => format!(
                    "Run `oak fetch` and retry `oak merge --dry-run {quoted} --json` (or `oak \
                     branch review {quoted} --remote --merge-preview --json`)"
                ),
            };
            OakError::MergePredictionUncertified {
                detail: format!(
                    "the merge prediction for '{branch_name}' could not be certified against an \
                     authoritative target head ({cause}). {next}; {detail}."
                ),
                // One list: the document's own, derived from the evidence.
                next_commands: preview.recommended_next_commands.clone(),
            }
        })
    };
    match verdict_error {
        Some(error) => {
            output::print_json_with_error(&preview, &error, Some(path))?;
            Err(error)
        }
        None => {
            output::print_json(&preview)?;
            // The payload IS this run's JSON document — provided it actually
            // reached stdout (`mark_json_payload_emitted` no-ops when the
            // write was lost, so a lost payload still gets an envelope).
            output::mark_json_payload_emitted();
            Ok(())
        }
    }
}

/// Merge preview for `branch` from local data, with the caller's observation
/// of `main` deciding how much authority the classification can claim: only
/// an observation verified by this invocation certifies a `main` target; a
/// cached or failed one is classified and reported uncertified. The
/// observation says nothing about a branch stacked on another local branch.
pub(crate) fn merge_preview_for_branch(
    repo: &dyn Repository,
    branch: &str,
    target: &RemoteHeadObservation,
) -> Result<MergePreviewJson> {
    let targets_main = repo
        .get_branch(branch)?
        .and_then(|branch| branch.parent_branch)
        .is_some_and(|parent| parent == DEFAULT_BRANCH);
    let origin = match (&target.source, targets_main) {
        (RemoteHeadSource::VerifiedRemote, true) => merge_safety::TargetDataOrigin::LiveFetched {
            target: DEFAULT_BRANCH,
            head: target.head.as_ref(),
        },
        (RemoteHeadSource::Unverified { error }, true) => {
            merge_safety::TargetDataOrigin::VerificationFailed { error }
        }
        (RemoteHeadSource::Cached { .. } | RemoteHeadSource::LocalOnly, true) | (_, false) => {
            merge_safety::TargetDataOrigin::LocalOnly
        }
    };
    merge_preview_for_branch_from(repo, branch, &origin)
}

pub(crate) fn merge_preview_for_branch_from(
    repo: &dyn Repository,
    branch: &str,
    target_origin: &merge_safety::TargetDataOrigin<'_>,
) -> Result<MergePreviewJson> {
    let branch_row = repo
        .get_branch(branch)?
        .ok_or_else(|| OakError::BranchNotFound(branch.to_string()))?;
    let parent = branch_row.parent_branch.clone();
    let branch_head = crate::commands::commit::resolve_effective_head(repo, branch)?;
    let parent_head = match parent.as_deref() {
        Some(name) => repo.get_branch_head(name)?,
        None => None,
    };
    let branch_commit_count = repo.count_commits_for_branch(branch)?;
    let comparison = branch_comparison(repo, branch, parent.as_deref().unwrap_or(DEFAULT_BRANCH))?;
    merge_preview_from_evidence(
        repo,
        branch,
        parent,
        branch_head,
        parent_head,
        comparison,
        branch_commit_count,
        target_origin,
        None,
    )
}

pub(crate) fn merge_preview_for_remote_branch(
    repo: &dyn Repository,
    source: &RemoteAnalysisBranch,
    target: &RemoteAnalysisBranch,
) -> Result<MergePreviewJson> {
    merge_preview_for_remote_branch_with_content(repo, source, target, None)
}

fn merge_preview_for_remote_branch_with_content(
    repo: &dyn Repository,
    source: &RemoteAnalysisBranch,
    target: &RemoteAnalysisBranch,
    content: Option<&remote_content::VerifiedContent>,
) -> Result<MergePreviewJson> {
    let comparison = remote_branch_comparison(repo, source, target)?;
    if source.parent.as_deref() != Some(target.name.as_str()) {
        return Ok(unavailable_merge_preview(
            &source.name,
            source.parent.clone(),
            source.head.clone(),
            target.head.clone(),
            &comparison,
            "remote target does not match the source branch's declared parent",
            vec![
                "Remote preview refused to substitute a local or differently named target head."
                    .to_string(),
            ],
        ));
    }
    if target.is_initialization_target()
        && comparison.branch_snapshot_available
        && comparison.comparison_snapshot_available
        && remote_content::snapshot_content_verified(repo, &comparison)?
    {
        let files =
            tree_diff_evidence(repo, &comparison, &source.name, &target.name)?.changed_files;
        let mut preview = unavailable_merge_preview(
            &source.name,
            source.parent.clone(),
            source.head.clone(),
            None,
            &comparison,
            "target initialization",
            Vec::new(),
        );
        preview.prediction_available = true;
        preview.prediction_method = "verified_target_initialization";
        preview.clean = Some(true);
        preview.target_risk = TargetRisk::None;
        preview.changed_file_count = Some(files.len());
        preview.changed_files = files;
        preview.invariant_violations = Some(Vec::new());
        preview.merge_would_succeed = Some(true);
        preview.merge_safety = Some(merge_safety::MergeSafetyJson {
            assessment_kind: "target_initialization", certified: true, verdict: "safe", uncertified_cause: None,
            target_head_source: "live_remote_fetch", assessed_target: target.name.clone(),
            fetched_target: Some(target.name.clone()), fetched_target_head: None,
            fork_base_commit: None, branch_head: source.head.as_ref().map(ToString::to_string), target_head: None,
            target_head_observed_at: None,
            invariant_violation_count: 0, invariant_violations_sample: Vec::new(), overlap_count: 0,
            overlap_paths_sample: Vec::new(), reasons: vec!["The remote explicitly identified an open headless initialization target; the source snapshot and bytes were verified. No fork commit exists.".into()], server: None,
        });
        preview.caveats = vec!["Point-in-time initialization preview from a live target-state receipt. Publication still checks the current source and target under the server writer lock.".into()];
        preview.recommended_next_commands =
            merge_next_commands(&source.name, false, false, MergeReadiness::Clean);
        return Ok(preview);
    }
    merge_preview_from_evidence(
        repo,
        &source.name,
        source.parent.clone(),
        source.head.clone(),
        target.head.clone(),
        comparison.clone(),
        comparison.branch_commit_count,
        &merge_safety::TargetDataOrigin::LiveFetched {
            target: &target.name,
            head: target.head.as_ref(),
        },
        content,
    )
}

/// Conflict preview over explicit evidence. Remote callers supply the heads
/// and parent captured from the remote instead of consulting local refs.
#[allow(clippy::too_many_arguments)] // explicit immutable evidence prevents remote ref fallback
fn merge_preview_from_evidence(
    repo: &dyn Repository,
    branch: &str,
    parent: Option<String>,
    branch_head: Option<Hash>,
    parent_head: Option<Hash>,
    comparison: BranchComparison,
    branch_commit_count: usize,
    target_origin: &merge_safety::TargetDataOrigin<'_>,
    content: Option<&remote_content::VerifiedContent>,
) -> Result<MergePreviewJson> {
    let branch_manifest_result = manifest_for_head(repo, branch_head.as_ref());
    let mut caveats = comparison.caveats.clone();
    caveats.push(match target_origin {
        merge_safety::TargetDataOrigin::LocalOnly => "No remote fetch was performed; conflict prediction uses only local commits, manifests, and blobs.".to_string(),
        merge_safety::TargetDataOrigin::VerificationFailed { error } => format!("The target head could not be verified against the remote ({error}); conflict prediction uses only local commits, manifests, and blobs, and the target may have moved."),
        merge_safety::TargetDataOrigin::LiveFetched { .. } => "Conflict prediction uses the pinned immutable cache from the preceding remote fetch; it performs no additional fetch.".to_string(),
    });

    let Some(parent_name) = parent.as_deref() else {
        return Ok(unavailable_merge_preview(
            branch,
            parent,
            branch_head,
            parent_head,
            &comparison,
            "branch has no parent",
            caveats,
        ));
    };
    let branch_manifest = match branch_manifest_result {
        Ok(manifest) => manifest,
        Err(err) if is_local_merge_data_unavailable(&err) => {
            caveats.push(format!(
                "Branch '{branch}' snapshot is incomplete locally; remote conflict prediction is unavailable."
            ));
            return Ok(unavailable_merge_preview(
                branch,
                parent,
                branch_head,
                parent_head,
                &comparison,
                "branch snapshot unavailable locally",
                caveats,
            ));
        }
        Err(err) => return Err(err),
    };
    let Some(parent_head_hash) = parent_head.as_ref() else {
        caveats.push(format!(
            "Parent '{parent_name}' has no local head; remote conflict prediction is unavailable."
        ));
        return Ok(unavailable_merge_preview(
            branch,
            parent,
            branch_head,
            parent_head,
            &comparison,
            "parent head unavailable locally",
            caveats,
        ));
    };

    let mut base_blobs = HashMap::new();
    let virtual_base = crate::commands::merge::virtual_merge_base(
        repo,
        branch_head.as_ref(),
        Some(parent_head_hash),
    )?;
    let base_manifest = if let Some(base) = virtual_base {
        base_blobs = base.blobs;
        base.manifest
    } else if let Some(content) = content {
        content.base().clone()
    } else {
        match crate::commands::merge::resolve_merge_base_from_heads(
            repo,
            branch,
            branch_head.as_ref(),
            parent.as_deref(),
            parent_name,
            Some(parent_head_hash),
        ) {
            Ok(
                crate::commands::merge::MergeBaseResolution::CommonAncestor(base_manifest)
                | crate::commands::merge::MergeBaseResolution::DeclaredRoot(base_manifest),
            ) => base_manifest,
            Ok(crate::commands::merge::MergeBaseResolution::Virtual(base)) => {
                base_blobs = base.blobs;
                base.manifest
            }
            Ok(crate::commands::merge::MergeBaseResolution::Unavailable(reason)) => {
                caveats.push(merge_base_unavailable_caveat(parent_name, &reason));
                return Ok(unavailable_merge_preview(
                    branch,
                    parent,
                    branch_head,
                    parent_head,
                    &comparison,
                    merge_base_unavailable_reason(&reason),
                    caveats,
                ));
            }
            Err(err) => return Err(err),
        }
    };
    let parent_manifest = match manifest_for_head(repo, Some(parent_head_hash)) {
        Ok(manifest) => manifest,
        Err(err) if is_local_merge_data_unavailable(&err) => {
            caveats.push(format!(
                "Parent '{parent_name}' snapshot is incomplete locally; remote conflict prediction is unavailable."
            ));
            return Ok(unavailable_merge_preview(
                branch,
                parent,
                branch_head,
                parent_head,
                &comparison,
                "parent snapshot unavailable locally",
                caveats,
            ));
        }
        Err(err) => return Err(err),
    };
    let mut outcome = crate::commands::merge_tree::merge_manifests(
        repo,
        &HashMap::new(),
        &base_manifest,
        &branch_manifest,
        &parent_manifest,
    );
    let ambiguous = crate::commands::merge::ambiguous_merge_base_conflicts(
        repo,
        branch_head.as_ref(),
        Some(parent_head_hash),
    )?;
    outcome
        .clean_entries
        .retain(|e| !ambiguous.iter().any(|c| c.path == e.path));
    outcome
        .conflicts
        .retain(|c| !ambiguous.iter().any(|a| a.path == c.path));
    let target_risk =
        target_risk_from_manifest_conflicts(repo, &base_blobs, &base_manifest, &outcome.conflicts)?;
    let mut prediction = predict_conflicts_with(
        &base_manifest,
        outcome.conflicts,
        branch,
        parent_name,
        |hash| overlay_bytes(repo, &base_blobs, hash),
    )?;
    add_ambiguous_predictions(&mut prediction, ambiguous);
    // The predicted merged tree is the manifest-level clean entries plus the
    // modify/modify files whose *content* merged cleanly. Without the latter,
    // a file edited on both sides in disjoint regions is absent from the
    // merged manifest and shows up in changed_files as a phantom deletion.
    let mut merged_entries = outcome.clean_entries;
    merged_entries.extend(prediction.resolved_entries);
    let merged_manifest = Manifest::new(merged_entries);
    let conflict_paths: Vec<String> = prediction
        .conflict_files
        .iter()
        .map(|conflict| conflict.path.clone())
        .collect();
    // Predicted conflicts are reported in conflict_files; drop them from the
    // changed-files diff so they are not disguised as deletions (same rule
    // as the net-merge branch-diff path).
    let changes = drop_predicted_conflicts(
        diff_manifests_with_merged_blobs(
            repo,
            &parent_manifest,
            &merged_manifest,
            &prediction.merged_blobs,
        )?,
        &conflict_paths,
    );
    let mut changed_files =
        summarize_manifest_changes_with_merged_blobs(repo, &changes, &prediction.merged_blobs)?;
    let conflicts = prediction.conflict_files;
    let clean = conflicts.is_empty();

    // Four-tree merge-safety classification (fb-105): judge the predicted
    // result against the branch's FORK BASE (the lineage fork point,
    // resolved independently of the merge base above), the BRANCH HEAD, and
    // the CURRENT TARGET HEAD.
    let fork_base_manifest = match comparison.fork_point.as_ref() {
        Some(fork) => match manifest_for_head(repo, Some(fork)) {
            Ok(manifest) => Some(manifest),
            Err(err) if is_local_merge_data_unavailable(&err) => {
                caveats.push(
                    "Fork-point manifest is incomplete locally; merge-safety classification is unavailable."
                        .to_string(),
                );
                None
            }
            Err(err) => return Err(err),
        },
        None => None,
    };
    // Bind the caller's target-data origin to the exact target this
    // assessment classifies against (the branch's recorded parent at its
    // local head): a live fetch of a *different* target or head must not
    // transfer its authority.
    let authority =
        merge_safety::resolve_target_authority(repo, target_origin, parent_name, parent_head_hash)?;
    let conflict_path_set: HashSet<String> = conflict_paths.iter().cloned().collect();
    let assessment = merge_safety::assess(merge_safety::MergeSafetyInput {
        fork_base: fork_base_manifest.as_ref(),
        branch: &branch_manifest,
        target: &parent_manifest,
        predicted: &merged_manifest,
        predicted_conflicts: &conflict_path_set,
        assessed_target: parent_name,
        authority,
        fork_base_commit: comparison.fork_point.as_ref(),
        branch_head: branch_head.as_ref(),
        target_head: Some(parent_head_hash),
    });
    for file in &mut changed_files {
        if let Some(class) = assessment.per_file.get(&file.path) {
            file.merge_safety = Some(class.as_str());
        }
    }
    if !assessment.invariant_violations.is_empty() {
        // One bounded caveat; the canonical path list is in
        // invariant_violations and the evidence in merge_safety.reasons.
        caveats.push(format!(
            "Merge invariant violation on {} path(s): {} — the predicted merge result destroys \
             target-side state the branch never touched.",
            assessment.invariant_violations.len(),
            merge_safety::bounded_path_list(&assessment.invariant_violations)
        ));
    }

    let readiness = if !assessment.invariant_violations.is_empty() {
        // Blocking verdict: never recommend `oak merge` over a predicted
        // result that destroys target-side state.
        MergeReadiness::Violation
    } else if !assessment.json.certified {
        // Fail closed: an uncertified prediction never earns a merge
        // recommendation, conflicted or not. `oak merge --dry-run` verifies
        // the target head itself, so when the only thing missing is that
        // verification it is the whole fix; an `oak fetch` first is needed
        // only to repair local history (fork base unavailable, authority
        // mismatch).
        MergeReadiness::Uncertified {
            repair_history: match assessment.json.uncertified_cause {
                Some("stale_local_target" | "cached_local_target") => false,
                Some(_) | None => true,
            },
            conflicts: !clean,
        }
    } else if clean && changed_files.is_empty() {
        // Certified and clean, but the branch contributes nothing to the
        // target: a merge has nothing to land and is refused. Never
        // recommend it.
        MergeReadiness::NothingToMerge
    } else if clean {
        MergeReadiness::Clean
    } else {
        MergeReadiness::Conflicts
    };
    let on_branch = repo.get_current_branch_name()?.as_deref() == Some(branch);
    let recommended = merge_next_commands(branch, on_branch, false, readiness);

    Ok(MergePreviewJson {
        schema_version: SCHEMA_VERSION,
        branch: branch.to_string(),
        parent,
        branch_head: branch_head.as_ref().map(ToString::to_string),
        parent_head: parent_head.as_ref().map(ToString::to_string),
        prediction_available: true,
        prediction_method: "local_manifest_three_way",
        clean: Some(clean),
        target_risk,
        conflict_file_count: conflicts.len(),
        conflict_files: conflicts,
        changed_file_count: Some(changed_files.len()),
        changed_files,
        // Nothing to land is refused by the merge itself, so the plain
        // answer is no even though the prediction is clean and certified.
        merge_would_succeed: if readiness == MergeReadiness::NothingToMerge {
            Some(false)
        } else {
            merge_would_succeed(
                true,
                Some(clean),
                Some(&assessment.invariant_violations),
                Some(&assessment.json),
            )
        },
        invariant_violations: Some(assessment.invariant_violations),
        merge_safety: Some(assessment.json),
        merge_lineage_evidence: lineage_json_with_count(&comparison, branch_commit_count),
        caveats,
        recommended_next_commands: recommended,
    })
}

fn review_merge_preview_json(
    preview: MergePreviewJson,
    review_changed_files: &[FileSummaryJson],
    changed_files_limit: Option<usize>,
    changed_files_offset: usize,
    next_command: Option<String>,
) -> ReviewMergePreviewJson {
    let duplicate_changed_files = preview.changed_file_count == Some(review_changed_files.len())
        && preview.changed_files == review_changed_files;
    let (changed_files, changed_files_page) = if duplicate_changed_files {
        (None, None)
    } else {
        let (changed_files, page) = window_changed_files(
            &preview.changed_files,
            changed_files_limit,
            changed_files_offset,
            next_command,
        );
        (Some(changed_files), page)
    };
    ReviewMergePreviewJson {
        schema_version: preview.schema_version,
        branch: preview.branch,
        parent: preview.parent,
        branch_head: preview.branch_head,
        parent_head: preview.parent_head,
        prediction_available: preview.prediction_available,
        prediction_method: preview.prediction_method,
        evidence_kind: if preview.prediction_available {
            EVIDENCE_PREDICTED_MERGE
        } else {
            EVIDENCE_UNAVAILABLE
        },
        clean: preview.clean,
        conflict_file_count: preview.conflict_file_count,
        conflict_files: preview.conflict_files,
        changed_file_count: (!duplicate_changed_files).then_some(preview.changed_file_count),
        changed_files,
        changed_files_page,
        invariant_violations: preview.invariant_violations,
        merge_safety: preview.merge_safety,
        merge_would_succeed: preview.merge_would_succeed,
        merge_lineage_evidence: preview.merge_lineage_evidence,
        caveats: preview.caveats,
        recommended_next_commands: preview.recommended_next_commands,
    }
}

fn validate_changed_files_window(limit: Option<usize>) -> Result<()> {
    if limit == Some(0) {
        return Err(OakError::InvalidArgument(
            "--changed-files-limit must be greater than 0".to_string(),
        ));
    }
    Ok(())
}

fn diff_page_command(
    branch: &str,
    against: &str,
    remote: bool,
    diff_mode: DiffMode,
    limit: usize,
    offset: usize,
) -> String {
    let (branch, against) = (output::shell_quote(branch), output::shell_quote(against));
    let diff_mode_flag = if diff_mode == DiffMode::Tree {
        String::new()
    } else {
        format!(" --diff-mode {}", diff_mode.as_str())
    };
    format!(
        "oak branch diff {branch}{diff_mode_flag}{} --against {against} --json --changed-files-limit {limit} --changed-files-offset {offset}",
        if remote { " --remote" } else { "" }
    )
}

fn branch_diff_command_stub(
    branch: &str,
    against: &str,
    remote: bool,
    diff_mode: DiffMode,
) -> String {
    let (branch, against) = (output::shell_quote(branch), output::shell_quote(against));
    let remote_flag = if remote { " --remote" } else { "" };
    let diff_mode_flag = if diff_mode == DiffMode::Tree {
        String::new()
    } else {
        format!(" --diff-mode {}", diff_mode.as_str())
    };
    format!("oak branch diff {branch}{remote_flag} --against {against}{diff_mode_flag}")
}

fn review_page_command(
    branch: &str,
    remote: bool,
    merge_preview: bool,
    limit: usize,
    offset: usize,
) -> String {
    let branch = output::shell_quote(branch);
    format!(
        "oak branch review {branch}{}{} --json --changed-files-limit {limit} --changed-files-offset {offset}",
        if remote { " --remote" } else { "" },
        if merge_preview {
            " --merge-preview"
        } else {
            ""
        }
    )
}

fn window_changed_files(
    files: &[FileSummaryJson],
    limit: Option<usize>,
    offset: usize,
    next_command: Option<String>,
) -> (Vec<FileSummaryJson>, Option<ChangedFilesPageJson>) {
    if limit.is_none() && offset == 0 {
        return (files.to_vec(), None);
    }

    let total_count = files.len();
    let start = offset.min(total_count);
    let end = limit
        .map(|limit| start.saturating_add(limit).min(total_count))
        .unwrap_or(total_count);
    let page = files[start..end].to_vec();
    let next_offset = (end < total_count).then_some(end);
    let next_page_command = next_offset.and(next_command);
    let returned_count = page.len();
    (
        page,
        Some(ChangedFilesPageJson {
            total_count,
            offset,
            limit,
            returned_count,
            omitted_count: total_count.saturating_sub(returned_count),
            next_offset,
            next_page_command,
        }),
    )
}

/// What a merge prediction supports doing next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeReadiness {
    /// The predicted result destroys target-side state: never merge.
    Violation,
    /// Nothing vouches for the prediction. `repair_history`: local history
    /// must be repaired first (fork base unavailable, authority mismatch, no
    /// prediction); `conflicts`: conflicts are already predicted.
    Uncertified {
        repair_history: bool,
        conflicts: bool,
    },
    /// Certified, but the branch changes nothing on the target: there is
    /// nothing to land, and a merge would be refused.
    NothingToMerge,
    /// Clean and certified.
    Clean,
    /// Certified, with predicted conflicts.
    Conflicts,
}

/// The ONE place that renders merge next-commands from a prediction, for
/// previews, reviews, and server verdicts alike (fb-650).
///
/// Every command names `branch`, or runs after an `oak switch BRANCH` when
/// `on_branch` is false: a recommendation computed for one branch must never
/// act on whichever branch happens to be current. `on_branch` is whether
/// `branch` is known to be the checked-out branch; pass `false` when
/// unknown.
pub(crate) fn merge_next_commands(
    branch: &str,
    on_branch: bool,
    remote: bool,
    readiness: MergeReadiness,
) -> Vec<String> {
    let branch = output::shell_quote(branch);
    let remote_flag = if remote { " --remote" } else { "" };
    let review = format!("oak branch review {branch}{remote_flag} --merge-preview --json");
    // `oak pull` syncs the current branch, so it is only ever emitted on
    // `branch` itself.
    let pull_on_branch = |commands: &mut Vec<String>| {
        if !on_branch {
            commands.push(format!("oak switch {branch}"));
        }
        commands.push("oak pull".to_string());
    };
    match readiness {
        MergeReadiness::Violation => vec![review],
        // A remote review already acquired what it could; re-reading is the
        // only honest step.
        MergeReadiness::Uncertified { .. } if remote => vec![review],
        MergeReadiness::Uncertified {
            repair_history,
            conflicts,
        } => {
            let mut commands = Vec::new();
            if repair_history {
                commands.push("oak fetch".to_string());
            }
            if conflicts {
                pull_on_branch(&mut commands);
            }
            // The dry run verifies the target head itself and certifies.
            commands.push(format!("oak merge --dry-run {branch} --json"));
            commands
        }
        MergeReadiness::NothingToMerge => vec!["oak status --json".to_string()],
        MergeReadiness::Clean => vec![format!("oak merge {branch}")],
        MergeReadiness::Conflicts => {
            let mut commands = Vec::new();
            pull_on_branch(&mut commands);
            commands.push(format!("oak merge {branch}"));
            commands
        }
    }
}

fn review_recommendations(
    branch: &str,
    remote: bool,
    preview: Option<&ReviewMergePreviewJson>,
    triage_action: RecommendedAction,
    triage_command: &str,
) -> Vec<String> {
    review_recommendations_with_remote(
        branch,
        remote,
        remote,
        preview,
        triage_action,
        triage_command,
    )
}

/// `remote_configured` gates any suggestion that needs a remote: a local
/// review in a repository without one must never name a `--remote` command.
fn review_recommendations_with_remote(
    branch: &str,
    remote: bool,
    remote_configured: bool,
    preview: Option<&ReviewMergePreviewJson>,
    triage_action: RecommendedAction,
    triage_command: &str,
) -> Vec<String> {
    let remote_flag = if remote { " --remote" } else { "" };
    let quoted = output::shell_quote(branch);
    match triage_action {
        RecommendedAction::Close | RecommendedAction::Rebuild | RecommendedAction::DoNotMerge => {
            return vec![triage_command.to_string()]
        }
        RecommendedAction::ValidateThenMerge | RecommendedAction::Resolve => {}
        RecommendedAction::Review | RecommendedAction::Unknown => {}
    }
    let Some(preview) = preview else {
        // Triage already named the step that adds evidence (the verifying
        // dry run for an uncertified local review): don't detour through a
        // second review that would only say the same.
        if triage_action == RecommendedAction::Review
            && triage_command.starts_with("oak merge --dry-run ")
        {
            return vec![triage_command.to_string()];
        }
        return vec![format!(
            "oak branch review {quoted}{remote_flag} --merge-preview --json"
        )];
    };
    if preview
        .invariant_violations
        .as_ref()
        .is_some_and(|violations| !violations.is_empty())
    {
        // Never recommend a merge over a predicted invariant violation.
        return vec![format!(
            "oak branch review {quoted}{remote_flag} --merge-preview --json"
        )];
    }
    // Gate on POSITIVE certification, not on the absence of an explicit
    // "uncertified" verdict (fb-105 fail-closed): a merge-executing
    // recommendation requires a merge_safety block that says `certified`
    // and a violation list that ran and came back empty. Every other shape
    // — an explicit uncertified verdict, a claimed prediction whose
    // merge_safety block is absent, and a preview where no prediction ran
    // at all (`prediction_available: false`, which the old
    // "not-uncertified" test let through) — steers back through a refresh.
    let certified = preview.prediction_available
        && preview
            .merge_safety
            .as_ref()
            .is_some_and(|safety| safety.certified)
        && preview
            .invariant_violations
            .as_ref()
            .is_some_and(|violations| violations.is_empty());
    if !certified {
        return uncertified_review_recommendations(branch, remote, remote_configured);
    }

    // Structural merge safety cannot override an incomplete contribution
    // assessment (for example, missing file bytes). Keep suggested actions
    // consistent with the verdict even when the predicted tree merge is clean.
    if matches!(
        triage_action,
        RecommendedAction::Review | RecommendedAction::Unknown
    ) {
        return vec![triage_command.to_string()];
    }

    // Whether `branch` is checked out is unknown here, so every command
    // names it or follows an explicit switch.
    merge_next_commands(
        branch,
        false,
        remote,
        match preview.clean {
            Some(true) => MergeReadiness::Clean,
            Some(false) => MergeReadiness::Conflicts,
            None => MergeReadiness::Uncertified {
                repair_history: false,
                conflicts: false,
            },
        },
    )
}

/// Next steps for an uncertified review (fb-338/fb-350). A local review made
/// no request, so it steers to the command that verifies the target head and
/// certifies: `oak merge --dry-run BRANCH --json` (a runnable command, not a
/// comment — fb-629). A remote review already acquired evidence within
/// its bounds, so re-running the identical command cannot help; the only
/// broader acquisition is `oak fetch`, which performs a full ancestry walk and
/// updates local refs, so it is named as an explicit choice, never a default.
///
/// With no remote configured nothing can acquire more evidence and nothing is
/// named.
fn uncertified_review_recommendations(
    branch: &str,
    remote: bool,
    remote_configured: bool,
) -> Vec<String> {
    if !remote {
        if !remote_configured {
            return Vec::new();
        }
        // The dry run verifies main's head against the remote and works
        // whether or not the branch was ever pushed.
        return merge_next_commands(
            branch,
            false,
            false,
            MergeReadiness::Uncertified {
                repair_history: false,
                conflicts: false,
            },
        );
    }
    vec![format!(
        "# bounded remote evidence could not certify this merge; `oak fetch` performs a full ancestry walk and updates local refs, after which run: oak branch review {} --merge-preview --json",
        output::shell_quote(branch)
    )]
}

fn unavailable_merge_preview(
    branch: &str,
    parent: Option<String>,
    branch_head: Option<Hash>,
    parent_head: Option<Hash>,
    comparison: &BranchComparison,
    reason: &str,
    mut caveats: Vec<String>,
) -> MergePreviewJson {
    caveats.push(reason.to_string());
    MergePreviewJson {
        schema_version: SCHEMA_VERSION,
        branch: branch.to_string(),
        parent,
        branch_head: branch_head.as_ref().map(ToString::to_string),
        parent_head: parent_head.as_ref().map(ToString::to_string),
        prediction_available: false,
        prediction_method: "local_manifest_three_way",
        clean: None,
        target_risk: TargetRisk::Unknown,
        conflict_file_count: 0,
        conflict_files: Vec::new(),
        changed_file_count: None,
        changed_files: Vec::new(),
        // No prediction ran, so the four-tree classification could not run
        // either: absent means "not computed", never "checked and clean".
        invariant_violations: None,
        merge_safety: None,
        merge_would_succeed: None,
        merge_lineage_evidence: lineage_json(comparison),
        caveats,
        // No prediction ran: repair local history, then let the dry run
        // (which names the branch and verifies the target) try again.
        recommended_next_commands: merge_next_commands(
            branch,
            false,
            false,
            MergeReadiness::Uncertified {
                repair_history: true,
                conflicts: false,
            },
        ),
    }
}

fn merge_base_unavailable_caveat(
    parent_name: &str,
    reason: &crate::commands::merge::MergeBaseUnavailable,
) -> String {
    match reason {
        crate::commands::merge::MergeBaseUnavailable::IncompleteAncestry { .. } => format!(
            "Parent '{parent_name}' ancestry is incomplete locally; remote conflict prediction is unavailable."
        ),
        crate::commands::merge::MergeBaseUnavailable::IncompleteManifestData { .. } => format!(
            "Parent '{parent_name}' manifest data is incomplete locally; remote conflict prediction is unavailable."
        ),
        crate::commands::merge::MergeBaseUnavailable::IncompleteBlobData { .. } => format!(
            "Parent '{parent_name}' blob data is incomplete locally; remote conflict prediction is unavailable."
        ),
        crate::commands::merge::MergeBaseUnavailable::NoVerifiedCommonAncestor => format!(
            "No verified common ancestor with parent '{parent_name}' was found locally; remote conflict prediction is unavailable."
        ),
    }
}

fn merge_base_unavailable_reason(
    reason: &crate::commands::merge::MergeBaseUnavailable,
) -> &'static str {
    match reason {
        crate::commands::merge::MergeBaseUnavailable::IncompleteAncestry { .. } => {
            "parent ancestry incomplete locally"
        }
        crate::commands::merge::MergeBaseUnavailable::IncompleteManifestData { .. } => {
            "parent manifest data incomplete locally"
        }
        crate::commands::merge::MergeBaseUnavailable::IncompleteBlobData { .. } => {
            "parent blob data incomplete locally"
        }
        crate::commands::merge::MergeBaseUnavailable::NoVerifiedCommonAncestor => {
            "no verified common ancestor locally"
        }
    }
}

struct BranchDiffComputed {
    changed_files: Vec<FileSummaryJson>,
    changed_file_count: usize,
    identical: Option<IdenticalFilesJson>,
    lineage_comparison_head: Option<Hash>,
    lineage_comparison_source: String,
    extra_caveats: Vec<String>,
    /// Net-merge only: paths predicted to conflict (excluded from the
    /// clean-path diff, surfaced so they never silently disappear).
    conflict_paths: Vec<String>,
}

fn filter_branch_diff_computed(computed: &mut BranchDiffComputed, filters: &[String]) {
    if filters.is_empty() {
        return;
    }

    computed.changed_files.retain(|file| {
        crate::commands::diff::path_matches(&file.path, filters)
            || file
                .old_path
                .as_deref()
                .is_some_and(|path| crate::commands::diff::path_matches(path, filters))
    });
    computed.changed_file_count = computed.changed_files.len();
    computed
        .conflict_paths
        .retain(|path| crate::commands::diff::path_matches(path, filters));
}

struct PredictedMergeAgainst {
    available: bool,
    against_manifest: Option<Manifest>,
    merged_manifest: Manifest,
    /// Clean content-merge bytes are not stored; hunks must consume this
    /// pinned in-memory overlay rather than resolving a local branch ref.
    merged_blobs: HashMap<Hash, Vec<u8>>,
    /// Paths the three-way prediction says would conflict, sorted. The count
    /// is `conflict_paths.len()`; the paths themselves let diff surfaces mark
    /// the files inline instead of only reporting a number.
    conflict_paths: Vec<String>,
    caveats: Vec<String>,
}

struct TreeDiffEvidence {
    changes: Vec<FileChange>,
    changed_files: Vec<FileSummaryJson>,
    changed_file_count: usize,
    identical: IdenticalFilesJson,
    extra_caveats: Vec<String>,
}

fn compute_branch_diff(
    repo: &dyn Repository,
    comparison: &BranchComparison,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
) -> Result<BranchDiffComputed> {
    match diff_mode {
        DiffMode::Tree => {
            let evidence = tree_diff_evidence(repo, comparison, branch, against)?;
            let unavailable =
                !comparison.branch_snapshot_available || !comparison.comparison_snapshot_available;
            Ok(BranchDiffComputed {
                changed_file_count: evidence.changed_file_count,
                changed_files: evidence.changed_files,
                identical: Some(evidence.identical),
                lineage_comparison_head: comparison.comparison_head.clone(),
                lineage_comparison_source: if unavailable {
                    "diff_unavailable".to_string()
                } else {
                    comparison.comparison_source.clone()
                },
                extra_caveats: evidence.extra_caveats,
                conflict_paths: Vec::new(),
            })
        }
        DiffMode::Contribution => {
            let mut extra_caveats = Vec::new();
            if !comparison.branch_snapshot_available {
                extra_caveats.push(format!(
                    "Branch '{branch}' snapshot is incomplete locally; contribution diff is unavailable."
                ));
                return Ok(unavailable_branch_diff(
                    comparison.fork_point.clone(),
                    against,
                    "contribution_unavailable",
                    extra_caveats,
                ));
            }
            let (fork_manifest, fork_head, source) = if let Some(fork) =
                comparison.fork_point.as_ref()
            {
                match manifest_for_head(repo, Some(fork)) {
                    Ok(manifest) => (manifest, Some(fork.clone()), "fork_point".to_string()),
                    Err(err) if is_local_merge_data_unavailable(&err) => {
                        extra_caveats.push(
                            "Fork point snapshot is incomplete locally; contribution diff is unavailable."
                                .to_string(),
                        );
                        return Ok(unavailable_branch_diff(
                            Some(fork.clone()),
                            against,
                            "contribution_unavailable",
                            extra_caveats,
                        ));
                    }
                    Err(err) => return Err(err),
                }
            } else if comparison.empty_fork_available {
                (
                    Manifest::empty(),
                    None,
                    "unborn_main_empty_tree".to_string(),
                )
            } else {
                extra_caveats.push(contribution_unavailable_message(branch, against));
                return Ok(unavailable_branch_diff(
                    None,
                    against,
                    "contribution_unavailable",
                    extra_caveats,
                ));
            };
            let changes = diff_manifests_with_content_renames(
                repo,
                &fork_manifest,
                &comparison.branch_manifest,
            )?;
            let changed_files = summarize_manifest_changes(repo, &changes)?;
            Ok(BranchDiffComputed {
                changed_file_count: changed_files.len(),
                changed_files,
                identical: Some(identical_files(
                    &comparison.branch_manifest,
                    &fork_manifest,
                    against,
                )),
                lineage_comparison_head: fork_head,
                lineage_comparison_source: source,
                extra_caveats,
                conflict_paths: Vec::new(),
            })
        }
        DiffMode::NetMerge => {
            let mut extra_caveats = Vec::new();
            if !comparison.branch_snapshot_available || !comparison.comparison_snapshot_available {
                extra_caveats.push("Branch or against snapshot is incomplete locally; net-merge prediction is unavailable.".to_string());
                return fallback_tree_diff_for_unavailable_net_merge(
                    repo,
                    comparison,
                    branch,
                    against,
                    extra_caveats,
                );
            }
            let Some(against_head) = comparison.against_head.as_ref() else {
                extra_caveats.push(format!(
                    "Against branch '{against}' has no local head; net-merge prediction is unavailable."
                ));
                return fallback_tree_diff_for_unavailable_net_merge(
                    repo,
                    comparison,
                    branch,
                    against,
                    extra_caveats,
                );
            };
            let prediction = predict_merge_against(
                repo,
                branch,
                comparison.branch_head.as_ref(),
                comparison.parent.as_deref(),
                against,
                &comparison.branch_manifest,
                against_head,
            )?;
            extra_caveats.extend(prediction.caveats);
            if !prediction.available {
                return fallback_tree_diff_for_unavailable_net_merge(
                    repo,
                    comparison,
                    branch,
                    against,
                    extra_caveats,
                );
            }
            let against_manifest = prediction
                .against_manifest
                .as_ref()
                .expect("available net-merge prediction includes against manifest");
            let changes = drop_predicted_conflicts(
                diff_manifests_with_merged_blobs(
                    repo,
                    against_manifest,
                    &prediction.merged_manifest,
                    &prediction.merged_blobs,
                )?,
                &prediction.conflict_paths,
            );
            let changed_files = summarize_manifest_changes_with_merged_blobs(
                repo,
                &changes,
                &prediction.merged_blobs,
            )?;
            if !prediction.conflict_paths.is_empty() {
                extra_caveats.push(format!(
                    "Merge prediction found {} conflict file(s); net-merge diff includes only clean merge paths.",
                    prediction.conflict_paths.len()
                ));
            }
            Ok(BranchDiffComputed {
                changed_file_count: changed_files.len(),
                changed_files,
                identical: Some(identical_files(
                    &prediction.merged_manifest,
                    against_manifest,
                    against,
                )),
                lineage_comparison_head: comparison.against_head.clone(),
                lineage_comparison_source: "predicted_merge_result".to_string(),
                extra_caveats,
                conflict_paths: prediction.conflict_paths,
            })
        }
    }
}

fn fallback_tree_diff_for_unavailable_net_merge(
    repo: &dyn Repository,
    comparison: &BranchComparison,
    branch: &str,
    against: &str,
    mut extra_caveats: Vec<String>,
) -> Result<BranchDiffComputed> {
    extra_caveats.push(
        "Net-merge prediction is unavailable locally; changed_files reports the branch tree diff instead of a predicted merge result."
            .to_string(),
    );
    let mut evidence = tree_diff_evidence(repo, comparison, branch, against)?;
    extra_caveats.extend(evidence.extra_caveats);
    Ok(BranchDiffComputed {
        changed_file_count: evidence.changed_file_count,
        changed_files: std::mem::take(&mut evidence.changed_files),
        identical: Some(evidence.identical),
        lineage_comparison_head: comparison.comparison_head.clone(),
        lineage_comparison_source: "net_merge_unavailable_tree_fallback".to_string(),
        extra_caveats,
        conflict_paths: Vec::new(),
    })
}

/// The manifest pair one branch-mode diff renders from, plus everything the
/// caller needs to present it honestly: caveats about incomplete local data
/// and (in net-merge mode) the paths the merge prediction says would
/// conflict.
///
/// This is the checkout-free evidence layer `oak diff <branch>` shares with
/// `oak branch diff --json`: both resolve endpoints through here, so the
/// human hunks and the machine summaries can never disagree about *what*
/// changed — only about how it is presented.
pub(crate) struct EndpointManifests {
    /// Pre-image side (`a/` in the rendered diff).
    pub(crate) base: Manifest,
    /// Post-image side (`b/` in the rendered diff).
    pub(crate) target: Manifest,
    /// Why parts of the evidence may be missing or approximate.
    pub(crate) caveats: Vec<String>,
    /// Net-merge only: paths predicted to conflict (empty otherwise).
    pub(crate) conflict_paths: Vec<String>,
    /// Where the base side came from, for lineage/labels (e.g.
    /// "fork_point", "against_head", "predicted_merge_result").
    pub(crate) base_source: String,
}

impl EndpointManifests {
    /// The change set between base and target — with full content-rename
    /// detection, so endpoint diffs report the same R entries as `oak
    /// branch diff --json` — and with predicted-conflict paths removed. A
    /// conflicted path is absent from the predicted merge manifest, so a
    /// naive manifest diff would misrepresent it as a deletion; conflicts
    /// are named in `conflict_paths` instead, never disguised as clean
    /// changes.
    pub(crate) fn changes(&self, repo: &dyn Repository) -> Result<Vec<FileChange>> {
        Ok(drop_predicted_conflicts(
            diff_manifests_with_content_renames(repo, &self.base, &self.target)?,
            &self.conflict_paths,
        ))
    }
}

/// Remove rows for paths the merge prediction says would conflict — they
/// are reported as conflicts, not as clean (usually "deleted") changes.
pub(crate) fn drop_predicted_conflicts(
    mut changes: Vec<FileChange>,
    conflict_paths: &[String],
) -> Vec<FileChange> {
    if conflict_paths.is_empty() {
        return changes;
    }
    let conflicted: HashSet<&str> = conflict_paths.iter().map(String::as_str).collect();
    changes.retain(|change| !conflicted.contains(change.path.as_str()));
    changes
}

/// Resolve the (base, target) manifests for diffing `branch` against
/// `against` under `diff_mode`. Shared by the human-facing endpoint diff
/// (`oak diff <branch>`) and kept in lock-step with [`compute_branch_diff`],
/// which produces the JSON summaries over the same manifest pairs.
pub(crate) fn branch_mode_manifests(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
    diff_mode: DiffMode,
) -> Result<EndpointManifests> {
    let comparison = branch_comparison(repo, branch, against)?;
    let mut caveats = comparison.caveats.clone();
    if !comparison.branch_snapshot_available {
        return Err(OakError::IncompleteManifestData {
            left: branch.to_string(),
            right: against.to_string(),
            missing: format!("branch '{branch}' snapshot (incomplete locally)"),
        });
    }
    match diff_mode {
        DiffMode::Tree => {
            if !comparison.comparison_snapshot_available {
                return Err(OakError::IncompleteManifestData {
                    left: branch.to_string(),
                    right: against.to_string(),
                    missing: format!("branch '{against}' snapshot (incomplete locally)"),
                });
            }
            Ok(EndpointManifests {
                base: comparison.comparison_manifest,
                target: comparison.branch_manifest,
                caveats,
                conflict_paths: Vec::new(),
                base_source: comparison.comparison_source,
            })
        }
        DiffMode::Contribution => {
            let (base, source) = match comparison.fork_point.as_ref() {
                Some(fork) => (manifest_for_head(repo, Some(fork))?, "fork_point"),
                None if comparison.empty_fork_available => {
                    (Manifest::empty(), "unborn_main_empty_tree")
                }
                None => return Err(contribution_unavailable_error(branch, against)),
            };
            Ok(EndpointManifests {
                base,
                target: comparison.branch_manifest,
                caveats,
                conflict_paths: Vec::new(),
                base_source: source.to_string(),
            })
        }
        DiffMode::NetMerge => {
            let against_head = comparison.against_head.as_ref().ok_or_else(|| {
                OakError::InvalidArgument(format!(
                    "against branch '{against}' has no local head; net-merge prediction is unavailable"
                ))
            })?;
            let prediction = predict_merge_against(
                repo,
                branch,
                comparison.branch_head.as_ref(),
                comparison.parent.as_deref(),
                against,
                &comparison.branch_manifest,
                against_head,
            )?;
            caveats.extend(prediction.caveats.clone());
            if !prediction.available {
                return Err(OakError::InvalidArgument(format!(
                    "net-merge prediction between '{branch}' and '{against}' is unavailable locally; {}",
                    prediction.caveats.join("; ")
                )));
            }
            let against_manifest = prediction
                .against_manifest
                .clone()
                .expect("available net-merge prediction includes against manifest");
            if !prediction.conflict_paths.is_empty() {
                caveats.push(format!(
                    "Merge prediction found {} conflict file(s); net-merge diff includes only clean merge paths.",
                    prediction.conflict_paths.len()
                ));
            }
            Ok(EndpointManifests {
                base: against_manifest,
                target: prediction.merged_manifest,
                caveats,
                conflict_paths: prediction.conflict_paths,
                base_source: "predicted_merge_result".to_string(),
            })
        }
    }
}

fn tree_diff_evidence(
    repo: &dyn Repository,
    comparison: &BranchComparison,
    branch: &str,
    against: &str,
) -> Result<TreeDiffEvidence> {
    let mut caveats = Vec::new();
    if !comparison.branch_snapshot_available {
        caveats.push(format!(
            "Branch '{branch}' snapshot is incomplete locally; tree diff is unavailable."
        ));
    }
    if !comparison.comparison_snapshot_available {
        caveats.push(format!(
            "Comparison snapshot for branch '{against}' is incomplete locally; tree diff is unavailable."
        ));
    }
    if !caveats.is_empty() {
        return Ok(TreeDiffEvidence {
            changes: Vec::new(),
            changed_files: Vec::new(),
            changed_file_count: 0,
            identical: identical_files_unavailable(against, caveats.clone()),
            extra_caveats: caveats,
        });
    }

    let changes = diff_manifests_with_content_renames(
        repo,
        &comparison.comparison_manifest,
        &comparison.branch_manifest,
    )?;
    let changed_files = summarize_manifest_changes(repo, &changes)?;
    Ok(TreeDiffEvidence {
        changed_file_count: changed_files.len(),
        changed_files,
        identical: identical_files(
            &comparison.branch_manifest,
            &comparison.comparison_manifest,
            against,
        ),
        changes,
        extra_caveats: Vec::new(),
    })
}

fn unavailable_branch_diff(
    comparison_head: Option<Hash>,
    against: &str,
    source: &str,
    extra_caveats: Vec<String>,
) -> BranchDiffComputed {
    BranchDiffComputed {
        changed_file_count: 0,
        changed_files: Vec::new(),
        identical: Some(identical_files_unavailable(against, extra_caveats.clone())),
        lineage_comparison_head: comparison_head,
        lineage_comparison_source: source.to_string(),
        extra_caveats,
        conflict_paths: Vec::new(),
    }
}

fn predict_merge_against(
    repo: &dyn Repository,
    branch: &str,
    branch_head: Option<&Hash>,
    branch_parent: Option<&str>,
    against: &str,
    branch_manifest: &Manifest,
    against_head: &Hash,
) -> Result<PredictedMergeAgainst> {
    let resolution = crate::commands::merge::resolve_merge_base_from_heads(
        repo,
        branch,
        branch_head,
        branch_parent,
        against,
        Some(against_head),
    )?;
    let mut base_blobs = HashMap::new();
    let base_manifest = match resolution {
        crate::commands::merge::MergeBaseResolution::CommonAncestor(base_manifest)
        | crate::commands::merge::MergeBaseResolution::DeclaredRoot(base_manifest) => base_manifest,
        crate::commands::merge::MergeBaseResolution::Virtual(base) => {
            base_blobs = base.blobs;
            base.manifest
        }
        crate::commands::merge::MergeBaseResolution::Unavailable(reason) => {
            return Ok(PredictedMergeAgainst {
                available: false,
                against_manifest: None,
                merged_manifest: Manifest::empty(),
                merged_blobs: HashMap::new(),
                conflict_paths: Vec::new(),
                caveats: vec![merge_base_unavailable_caveat(against, &reason)],
            });
        }
    };
    let against_manifest = match manifest_for_head(repo, Some(against_head)) {
        Ok(manifest) => manifest,
        Err(err) if is_local_merge_data_unavailable(&err) => {
            return Ok(PredictedMergeAgainst {
                available: false,
                against_manifest: None,
                merged_manifest: Manifest::empty(),
                merged_blobs: HashMap::new(),
                conflict_paths: Vec::new(),
                caveats: vec![format!(
                    "Against branch '{against}' snapshot is incomplete locally; net-merge prediction is unavailable."
                )],
            });
        }
        Err(err) => return Err(err),
    };
    let mut outcome = crate::commands::merge_tree::merge_manifests(
        repo,
        &HashMap::new(),
        &base_manifest,
        branch_manifest,
        &against_manifest,
    );
    let ambiguous = crate::commands::merge::ambiguous_merge_base_conflicts(
        repo,
        branch_head,
        Some(against_head),
    )?;
    outcome
        .clean_entries
        .retain(|e| !ambiguous.iter().any(|c| c.path == e.path));
    outcome
        .conflicts
        .retain(|c| !ambiguous.iter().any(|a| a.path == c.path));
    let mut prediction =
        predict_conflicts_with(&base_manifest, outcome.conflicts, branch, against, |hash| {
            overlay_bytes(repo, &base_blobs, hash)
        })?;
    add_ambiguous_predictions(&mut prediction, ambiguous);
    let mut conflict_paths: Vec<String> = prediction
        .conflict_files
        .iter()
        .map(|c| c.path.clone())
        .collect();
    conflict_paths.sort();
    let mut merged_entries = outcome.clean_entries;
    merged_entries.extend(prediction.resolved_entries);
    Ok(PredictedMergeAgainst {
        available: true,
        against_manifest: Some(against_manifest),
        merged_manifest: Manifest::new(merged_entries),
        merged_blobs: prediction.merged_blobs,
        conflict_paths,
        caveats: Vec::new(),
    })
}

fn branch_diff_recommendations(
    branch: &str,
    against: &str,
    remote: bool,
    diff_mode: DiffMode,
) -> Vec<String> {
    let (branch, against) = (output::shell_quote(branch), output::shell_quote(against));
    let remote_flag = if remote { " --remote" } else { "" };
    let switch_command = format!("oak switch {branch}");
    let mut commands = vec![
        format!("oak branch review {branch}{remote_flag} --merge-preview --json"),
        switch_command,
    ];
    if diff_mode != DiffMode::Tree {
        commands.insert(
            0,
            format!(
                "oak branch diff {branch}{remote_flag} --against {against} --diff-mode tree --json"
            ),
        );
    }
    if diff_mode != DiffMode::NetMerge {
        commands.insert(
            0,
            format!(
                "oak branch diff {branch}{remote_flag} --against {against} --diff-mode net-merge --json"
            ),
        );
    }
    commands
}

fn lineage_json_for_diff(
    comparison: &BranchComparison,
    computed: &BranchDiffComputed,
) -> LineageJson {
    LineageJson {
        branch_parent: comparison.parent.clone(),
        branch_own_head: comparison.branch_own_head.as_ref().map(ToString::to_string),
        branch_effective_head: comparison.branch_head.as_ref().map(ToString::to_string),
        against_head: comparison.against_head.as_ref().map(ToString::to_string),
        comparison_head: computed
            .lineage_comparison_head
            .as_ref()
            .map(ToString::to_string),
        comparison_source: computed.lineage_comparison_source.clone(),
        fork_point: comparison.fork_point.as_ref().map(ToString::to_string),
        branch_commit_count: comparison.branch_commit_count,
        caveats: comparison.caveats.clone(),
    }
}

/// Is `name` a branch endpoint even though no local branch row exists?
///
/// The default branch normally has no row after a fresh `oak init` — Oak
/// treats `main` as server-owned — and any name recorded as another branch's
/// `parent_branch` denotes a real branch whether or not it is local. Both
/// must resolve as branch endpoints instead of failing with a false
/// "not a branch" error; downstream comparison code carries the honest
/// fallbacks and caveats for their possibly-missing heads.
pub(crate) fn is_rowless_branch_name(repo: &dyn Repository, name: &str) -> Result<bool> {
    if name == DEFAULT_BRANCH {
        return Ok(true);
    }
    Ok(repo
        .list_branches()?
        .iter()
        .any(|branch| branch.parent_branch.as_deref() == Some(name)))
}

pub(crate) fn branch_comparison(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
) -> Result<BranchComparison> {
    branch_comparison_with(repo, branch, against, manifest_for_head, Manifest::empty)
}

/// [`branch_comparison`] without flattening either snapshot: the same heads,
/// fork point and caveats, for callers that never read the two manifests.
/// Each side's snapshot is probed by its root tree only, so a commit or root
/// tree missing locally is still reported; a gap deeper in a tree is left
/// to whoever actually reads that directory.
pub(crate) fn branch_lineage(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
) -> Result<BranchComparison<()>> {
    let probe_root = |repo: &dyn Repository, head: Option<&Hash>| {
        let root = root_for_head(repo, head)?;
        if head.is_some() && !repo.has_tree(&root)? {
            return Err(OakError::ManifestNotFound(root.to_string()));
        }
        Ok(())
    };
    branch_comparison_with(repo, branch, against, probe_root, || ())
}

/// The one branch-vs-against resolution behind [`branch_comparison`] and
/// [`branch_lineage`]; `load_snapshot` decides how much of each side's tree is
/// read, and `unavailable` stands in for a side that could not be.
fn branch_comparison_with<S>(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
    load_snapshot: impl Fn(&dyn Repository, Option<&Hash>) -> Result<S>,
    unavailable: impl Fn() -> S,
) -> Result<BranchComparison<S>> {
    if repo.get_branch(against)?.is_none() && !is_rowless_branch_name(repo, against)? {
        return Err(OakError::BranchNotFound(against.to_string()));
    }
    if branch == DEFAULT_BRANCH || against == DEFAULT_BRANCH {
        if let Some(message) =
            crate::commands::sync::parent_fetch_integrity_error(repo, DEFAULT_BRANCH)?
        {
            return Err(OakError::Server(format!(
                "Last fetch of '{DEFAULT_BRANCH}' failed integrity verification: {message}. \
                 Refusing checkout-free branch comparison against potentially stale data. \
                 Repair the remote data, then run `oak fetch` or `oak pull --force` before reviewing."
            )));
        }
    }

    let branch_row = match repo.get_branch(branch)? {
        Some(row) => Some(row),
        // A rowless-but-real branch (the server-owned default branch, or a
        // parent recorded on another branch) is compared from whatever local
        // evidence exists, with caveats — not rejected as nonexistent.
        None if is_rowless_branch_name(repo, branch)? => None,
        None => return Err(OakError::BranchNotFound(branch.to_string())),
    };
    let branch_own_head = repo.get_branch_head(branch)?;
    let branch_head = crate::commands::commit::resolve_effective_head(repo, branch)?;
    let mut caveats = Vec::new();
    if branch_row.is_none() && branch_head.is_none() {
        caveats.push(format!(
            "Branch '{branch}' has no local head; its side of the comparison is the empty tree."
        ));
        if branch == DEFAULT_BRANCH {
            caveats.push("Local main may be absent because Oak treats main as server-owned; this command does not fetch it.".to_string());
        }
    }
    let (branch_manifest, branch_snapshot_available) = match load_snapshot(
        repo,
        branch_head.as_ref(),
    ) {
        Ok(manifest) => (manifest, true),
        Err(err) if is_local_merge_data_unavailable(&err) => {
            caveats.push(format!(
                "Branch '{branch}' snapshot is incomplete locally; read-only merge prediction may be unavailable."
            ));
            (unavailable(), false)
        }
        Err(err) => return Err(err),
    };
    let against_head = repo.get_branch_head(against)?;
    let commits = repo.get_commits_for_branch(branch)?;
    let fork_head = commits.first().and_then(|c| c.parent_hash.clone());
    let (comparison_head, comparison_source) = if against_head.is_some() {
        (against_head.clone(), format!("local_branch_head:{against}"))
    } else if let Some(fork) = fork_head.clone() {
        caveats.push(format!(
            "Against branch '{against}' has no local head; compared against the first branch commit's parent instead."
        ));
        (
            Some(fork),
            "branch_first_commit_parent_fallback".to_string(),
        )
    } else {
        caveats.push(format!(
            "Against branch '{against}' has no local head and no branch fork point was found; compared against the empty tree."
        ));
        (None, "empty_tree_fallback".to_string())
    };
    if against == DEFAULT_BRANCH && against_head.is_none() {
        caveats.push("Local main may be absent because Oak treats main as server-owned; this command does not fetch it.".to_string());
    }
    let (comparison_manifest, comparison_snapshot_available) = match load_snapshot(
        repo,
        comparison_head.as_ref(),
    ) {
        Ok(manifest) => (manifest, true),
        Err(err) if is_local_merge_data_unavailable(&err) => {
            caveats.push(format!(
                    "Comparison head for branch '{against}' is incomplete locally; read-only merge prediction may be unavailable."
                ));
            (unavailable(), false)
        }
        Err(err) => return Err(err),
    };
    let fork_point = match (branch_head.as_ref(), comparison_head.as_ref()) {
        (Some(branch_head), Some(comparison_head)) => {
            match first_common_ancestor(repo, branch_head, comparison_head)? {
                ForkPointResolution::Found(hash) => Some(hash),
                ForkPointResolution::Unavailable { missing } => {
                    caveats.push(format!(
                    "Local lineage is incomplete; fork point is unavailable because commit(s) {} are missing. Run 'oak fetch' or 'oak pull --force' to repair local history.",
                    format_missing_hashes(&missing)
                ));
                    None
                }
                ForkPointResolution::None => None,
            }
        }
        _ => None,
    };
    let empty_fork_available = against == DEFAULT_BRANCH
        && comparison_head.is_none()
        && match branch_head.as_ref() {
            Some(head) => collect_ancestors(repo, head)?.missing_edges.is_empty(),
            None => true,
        };

    Ok(BranchComparison {
        parent: branch_row.and_then(|row| row.parent_branch),
        branch_own_head,
        branch_head,
        against_head,
        comparison_head,
        comparison_source,
        fork_point,
        empty_fork_available,
        branch_commit_count: commits.len(),
        branch_manifest,
        branch_snapshot_available,
        comparison_manifest,
        comparison_snapshot_available,
        caveats,
    })
}

/// Compare two heads captured from the same remote branch-list response.
/// This deliberately has no local-ref fallbacks: doing so would turn an
/// unpushed local commit into remote review evidence.
pub(crate) fn remote_branch_comparison(
    repo: &dyn Repository,
    branch: &RemoteAnalysisBranch,
    against: &RemoteAnalysisBranch,
) -> Result<BranchComparison> {
    let mut caveats = Vec::new();
    let branch_head = branch.head.clone();
    let against_head = against.head.clone();
    if branch_head.is_none() {
        caveats.push(format!(
            "Remote branch '{}' has no head; its side of the comparison is unavailable.",
            branch.name
        ));
    }
    if against_head.is_none() {
        caveats.push(format!(
            "Remote against branch '{}' has no head; no local-head fallback was used.",
            against.name
        ));
    }
    let (branch_manifest, branch_snapshot_available) =
        match manifest_for_head(repo, branch_head.as_ref()) {
            Ok(manifest) if branch_head.is_some() => (manifest, true),
            Ok(_) => (Manifest::empty(), false),
            Err(err) if is_local_merge_data_unavailable(&err) => {
                caveats.push(format!(
                    "Remote branch '{}' snapshot is incomplete in the immutable cache.",
                    branch.name
                ));
                (Manifest::empty(), false)
            }
            Err(err) => return Err(err),
        };
    let initialization = against.is_initialization_target()
        && branch.parent.as_deref() == Some(against.name.as_str());
    let (comparison_manifest, comparison_snapshot_available) =
        match manifest_for_head(repo, against_head.as_ref()) {
            Ok(manifest) if against_head.is_some() => (manifest, true),
            Ok(_) => (Manifest::empty(), initialization),
            Err(err) if is_local_merge_data_unavailable(&err) => {
                caveats.push(format!(
                    "Remote against branch '{}' snapshot is incomplete in the immutable cache.",
                    against.name
                ));
                (Manifest::empty(), false)
            }
            Err(err) => return Err(err),
        };
    let fork_point = match (branch_head.as_ref(), against_head.as_ref()) {
        (Some(left), Some(right)) => match first_common_ancestor(repo, left, right)? {
            ForkPointResolution::Found(hash) => Some(hash),
            ForkPointResolution::Unavailable { missing } => {
                caveats.push(format!("Remote lineage is incomplete; fork point is unavailable because commit(s) {} are missing.", format_missing_hashes(&missing)));
                None
            }
            ForkPointResolution::None => None,
        },
        _ => None,
    };
    let branch_commit_count = match branch_head.as_ref() {
        Some(head) => {
            let walk = collect_ancestors(repo, head)?;
            let count =
                count_remote_branch_commits(&walk, &branch.name, |hash| repo.get_commit(hash))?;
            if !walk.missing_edges.is_empty() {
                caveats.push("branch_commit_count is a lower bound from available remote ancestry; older commits are missing.".to_string());
            }
            count
        }
        None => 0,
    };
    Ok(BranchComparison {
        parent: branch.parent.clone(),
        branch_own_head: branch_head.clone(),
        branch_head,
        against_head,
        comparison_head: against.head.clone(),
        comparison_source: "remote_branch_list_head".to_string(),
        fork_point,
        empty_fork_available: initialization,
        branch_commit_count,
        branch_manifest,
        branch_snapshot_available,
        comparison_manifest,
        comparison_snapshot_available,
        caveats,
    })
}

fn count_remote_branch_commits(
    walk: &ReviewAncestorWalk,
    branch: &str,
    mut load: impl FnMut(&Hash) -> Result<Option<oak_core::Commit>>,
) -> Result<usize> {
    let mut count = 0;
    for hash in &walk.ancestors {
        let commit = load(hash)?.ok_or_else(|| OakError::IncompleteCommitData {
            context: format!("remote branch '{branch}' contribution count"),
            missing: hash.to_string(),
        })?;
        if commit.branch_name == branch {
            count += 1;
        }
    }
    // A positive observed count is sufficient to rule out an empty branch,
    // even in a shallow cache. Zero is not proof when history is incomplete.
    if count == 0 && !walk.missing_edges.is_empty() {
        return Err(OakError::IncompleteAncestry {
            left: branch.to_string(),
            right: "remote contribution history".to_string(),
            missing: format_missing_hashes(&walk.missing_edges),
        });
    }
    Ok(count)
}

/// The manifest a branch's whole contribution should be diffed against: the
/// fork point between `branch` and `against` (the same base `oak branch diff
/// --diff-mode contribution` uses), so the diff shows what the branch changed
/// without picking up unrelated movement on `against`. An empty base is valid
/// only for complete local history against unborn main; unavailable forks error.
/// Exact fork-point identity plus its manifest. Status JSON and diff use this to
/// label committed branch changes with the same base as contribution diff,
/// rather than inventing a second fork-point algorithm.
pub(crate) fn branch_fork_base_snapshot(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
) -> Result<(Option<Hash>, Manifest, Vec<String>)> {
    let (fork, root, caveats) = branch_fork_base_root(repo, branch, against)?;
    let manifest = match fork {
        Some(_) => repo
            .get_manifest(&root)?
            .ok_or_else(|| OakError::ManifestNotFound(root.to_string()))?,
        None => Manifest::empty(),
    };
    Ok((fork, manifest, caveats))
}

/// [`branch_fork_base_snapshot`] without loading the manifest: the fork
/// point's root tree hash (the empty tree for an empty fork), for callers
/// that diff trees directly.
pub(crate) fn branch_fork_base_root(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
) -> Result<(Option<Hash>, Hash, Vec<String>)> {
    let comparison = branch_lineage(repo, branch, against)?;
    match comparison.fork_point.as_ref() {
        Some(fork) => {
            // A branch that never merged `against` in forks exactly at its
            // first commit's parent, so an absent local `against` head loses
            // nothing — drop branch_comparison's caveats about it rather than
            // warning on every offline diff. Once a merge commit pulls
            // `against` in, the true fork point depends on its head, so the
            // caveats stay.
            let pulled_against_in = repo
                .get_commits_for_branch(branch)?
                .iter()
                .any(|c| c.merge_parent_hash.is_some());
            let caveats = if pulled_against_in {
                comparison.caveats.clone()
            } else {
                Vec::new()
            };
            Ok((
                Some(fork.clone()),
                root_for_head(repo, Some(fork))?,
                caveats,
            ))
        }
        None if comparison.empty_fork_available => {
            Ok((None, oak_core::Tree::empty_hash(), comparison.caveats))
        }
        None => Err(contribution_unavailable_error(branch, against)),
    }
}

fn contribution_unavailable_message(branch: &str, against: &str) -> String {
    format!("Fork point between branch '{branch}' and '{against}' is unavailable; contribution diff cannot be computed. Fetch the required history with `oak fetch` or use explicit tree mode to compare snapshots without claiming branch contribution.")
}

fn contribution_unavailable_error(branch: &str, against: &str) -> OakError {
    OakError::IncompleteCommitData {
        context: format!("contribution diff of '{branch}' against '{against}'"),
        missing: contribution_unavailable_message(branch, against),
    }
}

/// Root tree hash of `head`'s snapshot (the empty tree for no head), without
/// loading the manifest.
pub(crate) fn root_for_head(repo: &dyn Repository, head: Option<&Hash>) -> Result<Hash> {
    let Some(head) = head else {
        return Ok(oak_core::Tree::empty_hash());
    };
    let commit = repo
        .get_commit(head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    Ok(commit.manifest_hash)
}

pub(crate) fn manifest_for_head(repo: &dyn Repository, head: Option<&Hash>) -> Result<Manifest> {
    let Some(head) = head else {
        return Ok(Manifest::empty());
    };
    let commit = repo
        .get_commit(head)?
        .ok_or_else(|| OakError::CommitNotFound(head.to_string()))?;
    repo.get_manifest(&commit.manifest_hash)?
        .ok_or_else(|| OakError::ManifestNotFound(commit.manifest_hash.to_string()))
}

fn is_local_merge_data_unavailable(err: &OakError) -> bool {
    matches!(
        err,
        OakError::CommitNotFound(_)
            | OakError::ManifestNotFound(_)
            | OakError::IncompleteCommitData { .. }
            | OakError::IncompleteManifestData { .. }
            | OakError::IncompleteBlobData { .. }
    )
}

/// Manifest-to-manifest diff with full rename detection — exact-hash renames
/// plus content-similarity promotion of rename-with-edit pairs — so the
/// checkout-free branch diffs report the same R entries `oak log` records and
/// `oak diff` shows. Uses the default [`RenameConfig`] caps; blobs missing
/// locally or above the size cap simply stay Delete+Add.
pub(crate) fn diff_manifests_with_content_renames(
    repo: &dyn Repository,
    old: &Manifest,
    new: &Manifest,
) -> Result<Vec<FileChange>> {
    old.diff_with_content_renames(
        new,
        |h| Ok(repo.get_blob(h)?.map(|b| b.content)),
        &RenameConfig::default(),
    )
}

/// [`diff_manifests_with_content_renames`] between two stored trees, walking
/// only the directories whose hashes differ instead of flattening both
/// snapshots. Same changes, rename pairing included, as diffing the two
/// manifests `get_manifest` would load.
pub(crate) fn diff_roots_with_content_renames(
    repo: &dyn Repository,
    old_root: &Hash,
    new_root: &Hash,
) -> Result<Vec<FileChange>> {
    let config = RenameConfig::default();
    let mut fetch = |h: &Hash| {
        repo.get_tree(h)?
            .ok_or_else(|| OakError::ManifestNotFound(h.to_string()))
    };
    let mut changes = oak_core::diff_trees(Some(old_root), Some(new_root), &mut fetch, &config)?;
    oak_core::detect_renames_by_content(
        &mut changes,
        |h| Ok(repo.get_blob(h)?.map(|b| b.content)),
        &config,
    )?;
    Ok(changes)
}

/// [`diff_manifests_with_content_renames`], with predicted merged blobs
/// (in-memory only — see [`MergePrediction`]) taking precedence over the
/// store for content lookups.
fn diff_manifests_with_merged_blobs(
    repo: &dyn Repository,
    old: &Manifest,
    new: &Manifest,
    merged_blobs: &HashMap<Hash, Vec<u8>>,
) -> Result<Vec<FileChange>> {
    old.diff_with_content_renames(
        new,
        |h| {
            if let Some(content) = merged_blobs.get(h) {
                return Ok(Some(content.clone()));
            }
            Ok(repo.get_blob(h)?.map(|b| b.content))
        },
        &RenameConfig::default(),
    )
}

/// [`summarize_manifest_changes`], with predicted merged blobs (in-memory
/// only) taking precedence over the store, so cleanly content-merged
/// modify/modify files get real line counts instead of "blob missing".
fn summarize_manifest_changes_with_merged_blobs(
    repo: &dyn Repository,
    changes: &[FileChange],
    merged_blobs: &HashMap<Hash, Vec<u8>>,
) -> Result<Vec<FileSummaryJson>> {
    let lookup = |hash: Option<&Hash>| -> Result<Option<Vec<u8>>> {
        match hash {
            Some(hash) => match merged_blobs.get(hash) {
                Some(content) => Ok(Some(content.clone())),
                None => bytes_for_hash(repo, Some(hash)),
            },
            None => Ok(None),
        }
    };
    changes
        .iter()
        .map(|change| {
            let old_bytes = lookup(change.old_blob_hash.as_ref())?;
            let new_bytes = lookup(change.new_blob_hash.as_ref())?;
            Ok(file_summary(
                change,
                old_bytes.as_deref(),
                new_bytes.as_deref(),
            ))
        })
        .collect()
}

fn summarize_manifest_changes(
    repo: &dyn Repository,
    changes: &[FileChange],
) -> Result<Vec<FileSummaryJson>> {
    changes
        .iter()
        .map(|change| {
            let old_bytes = bytes_for_hash(repo, change.old_blob_hash.as_ref())?;
            let new_bytes = bytes_for_hash(repo, change.new_blob_hash.as_ref())?;
            Ok(file_summary(
                change,
                old_bytes.as_deref(),
                new_bytes.as_deref(),
            ))
        })
        .collect()
}

fn summarize_worktree_changes(
    repo: &dyn Repository,
    work_tree: &Path,
    changes: &[FileChange],
) -> Result<Vec<FileSummaryJson>> {
    changes
        .iter()
        .map(|change| {
            let old_bytes = bytes_for_hash(repo, change.old_blob_hash.as_ref())?;
            let new_bytes = match change.change_type {
                ChangeType::Deleted => None,
                _ => Some(fs::read(work_tree.join(&change.path)).unwrap_or_default()),
            };
            Ok(file_summary(
                change,
                old_bytes.as_deref(),
                new_bytes.as_deref(),
            ))
        })
        .collect()
}

fn bytes_for_hash(repo: &dyn Repository, hash: Option<&Hash>) -> Result<Option<Vec<u8>>> {
    let Some(hash) = hash else {
        return Ok(None);
    };
    Ok(repo.get_blob(hash)?.map(|b| b.content))
}

fn file_summary(
    change: &FileChange,
    old_bytes: Option<&[u8]>,
    new_bytes: Option<&[u8]>,
) -> FileSummaryJson {
    let missing_blob = (change.old_blob_hash.is_some() && old_bytes.is_none())
        || (change.new_blob_hash.is_some() && new_bytes.is_none());
    if missing_blob {
        return FileSummaryJson {
            path: change.path.clone(),
            status: output::change_type_name(change.change_type),
            old_path: change.old_path.clone(),
            additions: None,
            deletions: None,
            binary_or_large: false,
            stats_available: false,
            content_unavailable_reason: Some("missing_blob"),
            // The content is not locally readable (not hydrated), so only
            // path-derived categories apply; claiming "large" here would be
            // a false signal about content we never saw. Absent = unknown.
            category: classify_change(&change.path, None, None, false),
            patch: None,
            hunks: None,
            basis: None,
            patch_omitted: false,
            patch_omitted_reason: None,
            merge_safety: None,
        };
    }

    let (additions, deletions, binary_or_large, stats_available) =
        line_stats(old_bytes.unwrap_or(&[]), new_bytes.unwrap_or(&[]));
    FileSummaryJson {
        path: change.path.clone(),
        status: output::change_type_name(change.change_type),
        old_path: change.old_path.clone(),
        additions,
        deletions,
        binary_or_large,
        stats_available,
        content_unavailable_reason: None,
        category: classify_change(&change.path, old_bytes, new_bytes, binary_or_large),
        patch: None,
        hunks: None,
        basis: None,
        patch_omitted: false,
        patch_omitted_reason: None,
        merge_safety: None,
    }
}

/// Basenames that are dependency lockfiles: high-churn, machine-written,
/// rarely worth reading line by line.
const LOCKFILE_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
    "Gemfile.lock",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "composer.lock",
    "go.sum",
    "flake.lock",
    "packages.lock.json",
];

/// Path components that mark vendored/third-party trees.
const VENDORED_COMPONENTS: &[&str] = &["vendor", "node_modules", "third_party", "third-party"];

/// Classify a changed file so consumers can skip noise without reading it:
/// `lockfile`, `vendored`, `generated`, `binary`, `large` — or `None` for
/// ordinary source (omitted from JSON; absent means source).
///
/// Heuristics only, and deliberately cheap: basename and path-component
/// matches, plus a "@generated" / "DO NOT EDIT" marker scan over the first
/// few lines (bounded to 1 KiB) of whichever side is present — headers only,
/// per the git convention, so source that merely *mentions* a marker deeper
/// in the file is not misfiled. Wrong guesses are recoverable — the category
/// never hides a file, it only annotates it.
pub(crate) fn classify_change(
    path: &str,
    old_bytes: Option<&[u8]>,
    new_bytes: Option<&[u8]>,
    binary_or_large: bool,
) -> Option<&'static str> {
    let basename = path.rsplit('/').next().unwrap_or(path);
    if LOCKFILE_NAMES.contains(&basename) {
        return Some("lockfile");
    }
    if path
        .split('/')
        .any(|component| VENDORED_COMPONENTS.contains(&component))
    {
        return Some("vendored");
    }
    if basename.ends_with(".min.js") || basename.ends_with(".min.css") || basename.ends_with(".map")
    {
        return Some("generated");
    }
    // Generated-file markers count only in the header — the first few
    // lines — like git's `@generated` convention. A body line that merely
    // mentions the marker (e.g. code that *prints* a DO NOT EDIT banner)
    // must not reclassify real source.
    const GENERATED_MARKER_HEADER_LINES: usize = 5;
    let head_has_marker = |bytes: Option<&[u8]>| {
        bytes.is_some_and(|bytes| {
            let head = &bytes[..bytes.len().min(1024)];
            let head = String::from_utf8_lossy(head);
            head.lines()
                .take(GENERATED_MARKER_HEADER_LINES)
                .any(|line| line.contains("@generated") || line.contains("DO NOT EDIT"))
        })
    };
    if head_has_marker(new_bytes) || head_has_marker(old_bytes) {
        return Some("generated");
    }
    if binary_or_large {
        let is_binary = |bytes: Option<&[u8]>| {
            bytes.is_some_and(|bytes| bytes[..bytes.len().min(8192)].contains(&0))
        };
        return Some(if is_binary(new_bytes) || is_binary(old_bytes) {
            "binary"
        } else {
            "large"
        });
    }
    None
}

fn line_stats(old_bytes: &[u8], new_bytes: &[u8]) -> (Option<usize>, Option<usize>, bool, bool) {
    if old_bytes.len() > MAX_STAT_BYTES || new_bytes.len() > MAX_STAT_BYTES {
        return (None, None, true, false);
    }
    let (Ok(old), Ok(new)) = (
        std::str::from_utf8(old_bytes),
        std::str::from_utf8(new_bytes),
    ) else {
        return (None, None, true, false);
    };
    let diff = FileDiff::new("", old, new);
    let additions = diff
        .lines
        .iter()
        .filter(|line| matches!(line, DiffLine::Added(_)))
        .count();
    let deletions = diff
        .lines
        .iter()
        .filter(|line| matches!(line, DiffLine::Removed(_)))
        .count();
    (Some(additions), Some(deletions), false, true)
}

fn identical_files(
    branch_manifest: &Manifest,
    against_manifest: &Manifest,
    against: &str,
) -> IdenticalFilesJson {
    let against_by_path: HashMap<&str, &ManifestEntry> = against_manifest
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let mut files = Vec::new();
    for entry in &branch_manifest.entries {
        if let Some(other) = against_by_path.get(entry.path.as_str()) {
            if other.blob_hash == entry.blob_hash && other.mode == entry.mode {
                files.push(entry.path.clone());
            }
        }
    }
    files.sort();
    let count = files.len();
    files.truncate(IDENTICAL_SAMPLE_LIMIT);
    IdenticalFilesJson {
        available: true,
        against: against.to_string(),
        count,
        files_sample: files,
        caveats: vec![format!(
            "files_sample is capped at {IDENTICAL_SAMPLE_LIMIT} paths."
        )],
    }
}

fn identical_files_unavailable(against: &str, caveats: Vec<String>) -> IdenticalFilesJson {
    IdenticalFilesJson {
        available: false,
        against: against.to_string(),
        count: 0,
        files_sample: Vec::new(),
        caveats,
    }
}

/// Content-level merge prediction over the manifest-level conflicts.
///
/// Splits modify/modify paths into true conflicts (`conflict_files`) and
/// clean content merges (`resolved_entries`). A file edited on both sides in
/// disjoint regions merges cleanly, and the predicted merged tree must carry
/// its merged result — otherwise the path is simply absent from the merged
/// manifest and a manifest diff misreports it as a deletion. The merged blobs
/// exist only in memory (`merged_blobs`, keyed by content hash); prediction
/// never writes to the blob store.
struct MergePrediction {
    conflict_files: Vec<ConflictFileJson>,
    resolved_entries: Vec<ManifestEntry>,
    merged_blobs: HashMap<Hash, Vec<u8>>,
}

fn add_ambiguous_predictions(prediction: &mut MergePrediction, conflicts: Vec<MergeConflict>) {
    for conflict in conflicts {
        prediction.conflict_files.push(ConflictFileJson {
            path: conflict.path,
            conflict_type: "ambiguous_merge_base",
        });
        if let Some(entry) = conflict.branch_entry.or(conflict.parent_entry) {
            prediction.resolved_entries.push(entry);
        }
    }
    prediction
        .conflict_files
        .sort_by(|a, b| a.path.cmp(&b.path));
}

fn predict_conflicts_with(
    base_manifest: &Manifest,
    conflicts: Vec<MergeConflict>,
    branch_name: &str,
    parent_name: &str,
    load: impl Fn(&Hash) -> Result<Option<Vec<u8>>>,
) -> Result<MergePrediction> {
    let mut predicted = Vec::new();
    let mut resolved_entries = Vec::new();
    let mut merged_blobs: HashMap<Hash, Vec<u8>> = HashMap::new();
    for MergeConflict {
        path,
        branch_entry,
        parent_entry,
    } in conflicts
    {
        match (branch_entry, parent_entry) {
            (Some(be), Some(pe)) => {
                let branch_bytes = load(&be.blob_hash)?.unwrap_or_default();
                let parent_bytes = load(&pe.blob_hash)?.unwrap_or_default();
                let base_entry = base_manifest.get(&path);
                let base_text = base_entry
                    .and_then(|entry| load(&entry.blob_hash).ok().flatten())
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .unwrap_or_default();
                match (
                    String::from_utf8(branch_bytes),
                    String::from_utf8(parent_bytes),
                ) {
                    (Ok(branch_text), Ok(parent_text)) => {
                        let merged = crate::commands::merge::create_conflict_content(
                            &base_text,
                            &branch_text,
                            &parent_text,
                            branch_name,
                            parent_name,
                        );
                        if merged.conflicted {
                            predicted.push(ConflictFileJson {
                                path,
                                conflict_type: "content",
                            });
                        } else {
                            // Clean content merge: this path belongs in the
                            // predicted merged tree with its merged content,
                            // mirroring what `oak merge` would commit.
                            let content = merged.content.into_bytes();
                            let blob_hash = oak_core::hash_bytes(&content);
                            // Same one-side-wins rule as the manifest merge:
                            // take the branch's mode when the branch changed
                            // it, otherwise the parent's.
                            let base_mode = base_entry.map(|entry| entry.mode);
                            let mode = if Some(be.mode) != base_mode {
                                be.mode
                            } else {
                                pe.mode
                            };
                            merged_blobs.insert(blob_hash.clone(), content);
                            resolved_entries.push(ManifestEntry {
                                path,
                                blob_hash,
                                mode,
                            });
                        }
                    }
                    _ => predicted.push(ConflictFileJson {
                        path,
                        conflict_type: "binary",
                    }),
                }
            }
            (Some(_), None) | (None, Some(_)) => predicted.push(ConflictFileJson {
                path,
                conflict_type: "modify_delete",
            }),
            (None, None) => {}
        }
    }
    predicted.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(MergePrediction {
        conflict_files: predicted,
        resolved_entries,
        merged_blobs,
    })
}

fn overlay_bytes(
    repo: &dyn Repository,
    blobs: &HashMap<Hash, Vec<u8>>,
    hash: &Hash,
) -> Result<Option<Vec<u8>>> {
    match blobs.get(hash) {
        Some(bytes) => Ok(Some(bytes.clone())),
        None => bytes_for_hash(repo, Some(hash)),
    }
}

fn target_risk_from_manifest_conflicts(
    repo: &dyn Repository,
    blobs: &HashMap<Hash, Vec<u8>>,
    base_manifest: &Manifest,
    conflicts: &[MergeConflict],
) -> Result<TargetRisk> {
    for conflict in conflicts {
        match conflict_reverts_target(repo, blobs, base_manifest, conflict)? {
            Some(true) => return Ok(TargetRisk::RevertsTargetExact),
            Some(false) => {}
            None => return Ok(TargetRisk::Unknown),
        }
    }
    Ok(TargetRisk::None)
}

fn conflict_reverts_target(
    repo: &dyn Repository,
    blobs: &HashMap<Hash, Vec<u8>>,
    base_manifest: &Manifest,
    conflict: &MergeConflict,
) -> Result<Option<bool>> {
    let base_entry = base_manifest.get(&conflict.path);
    let parent_changed = entry_changed(base_entry, conflict.parent_entry.as_ref());
    if !parent_changed {
        return Ok(Some(false));
    }

    match (
        conflict.branch_entry.as_ref(),
        conflict.parent_entry.as_ref(),
    ) {
        (Some(_), None) => Ok(Some(true)),
        (None, Some(_)) => Ok(Some(false)),
        (None, None) => Ok(Some(false)),
        (Some(branch_entry), Some(parent_entry)) => {
            if mode_change_reverted(base_entry, branch_entry.mode, parent_entry.mode) {
                return Ok(Some(true));
            }

            if branch_entry.blob_hash == parent_entry.blob_hash {
                return Ok(Some(false));
            }

            let Some(branch_bytes) = overlay_bytes(repo, blobs, &branch_entry.blob_hash)? else {
                return Ok(None);
            };
            let Some(parent_bytes) = overlay_bytes(repo, blobs, &parent_entry.blob_hash)? else {
                return Ok(None);
            };

            let (Ok(branch_text), Ok(parent_text)) = (
                String::from_utf8(branch_bytes.clone()),
                String::from_utf8(parent_bytes.clone()),
            ) else {
                return Ok(Some(true));
            };

            let base_text = match base_entry {
                Some(entry) => match overlay_bytes(repo, blobs, &entry.blob_hash)? {
                    Some(bytes) => match String::from_utf8(bytes) {
                        Ok(text) => text,
                        Err(_) => return Ok(None),
                    },
                    None => return Ok(None),
                },
                None => String::new(),
            };
            let merged = crate::commands::merge::create_conflict_content(
                &base_text,
                &branch_text,
                &parent_text,
                "",
                "",
            );
            if merged.conflicted {
                return Ok(None);
            }
            Ok(Some(
                merged.content == branch_text && branch_text != parent_text,
            ))
        }
    }
}

fn entry_changed(base: Option<&ManifestEntry>, entry: Option<&ManifestEntry>) -> bool {
    match (base, entry) {
        (Some(base), Some(entry)) => base.blob_hash != entry.blob_hash || base.mode != entry.mode,
        (None, None) => false,
        _ => true,
    }
}

fn mode_change_reverted(
    base_entry: Option<&ManifestEntry>,
    branch_mode: FileMode,
    parent_mode: FileMode,
) -> bool {
    let parent_changed_mode = base_entry.map(|entry| entry.mode) != Some(parent_mode);
    parent_changed_mode && branch_mode != parent_mode
}

enum ForkPointResolution {
    Found(Hash),
    Unavailable { missing: Vec<Hash> },
    None,
}

fn first_common_ancestor(
    repo: &dyn Repository,
    left: &Hash,
    right: &Hash,
) -> Result<ForkPointResolution> {
    // One certification rule for merge base and review fork point: a fork
    // point on a partial graph is either the complete-graph result or
    // unavailable (see `certify_common_ancestor_from_walks`).
    use crate::commands::merge::CommonAncestorCertificate;
    let (certificate, left_walk, right_walk) =
        crate::commands::merge::certify_common_ancestor(repo, left, right)?;
    Ok(match certificate {
        CommonAncestorCertificate::Certified(hash) => ForkPointResolution::Found(hash),
        CommonAncestorCertificate::Uncertified { missing, .. } => {
            ForkPointResolution::Unavailable { missing }
        }
        CommonAncestorCertificate::NoCommonAncestor => {
            let missing: Vec<Hash> = left_walk
                .missing_edges()
                .iter()
                .chain(right_walk.missing_edges())
                .cloned()
                .collect();
            if missing.is_empty() {
                ForkPointResolution::None
            } else {
                ForkPointResolution::Unavailable { missing }
            }
        }
    })
}

/// Local ancestry of one head, for contribution counting. Merge-base / fork
/// point selection uses `merge::certify_common_ancestor` instead.
#[derive(Default)]
struct ReviewAncestorWalk {
    ancestors: Vec<Hash>,
    missing_edges: Vec<Hash>,
}

fn collect_ancestors(repo: &dyn Repository, head: &Hash) -> Result<ReviewAncestorWalk> {
    let mut out = Vec::new();
    let mut missing_edges = Vec::new();
    let mut queue = VecDeque::from([head.clone()]);
    let mut seen = HashSet::new();
    while let Some(hash) = queue.pop_front() {
        if !seen.insert(hash.to_string()) {
            continue;
        }
        let Some(commit) = repo.get_commit(&hash)? else {
            missing_edges.push(hash);
            continue;
        };
        out.push(hash);
        queue.extend(
            [commit.parent_hash, commit.merge_parent_hash]
                .into_iter()
                .flatten(),
        );
    }
    Ok(ReviewAncestorWalk {
        ancestors: out,
        missing_edges,
    })
}

fn format_missing_hashes(hashes: &[Hash]) -> String {
    let mut missing: Vec<String> = hashes.iter().map(|h| h.short().to_string()).collect();
    missing.sort();
    missing.dedup();
    missing.join(", ")
}

/// Document-level evidence kinds (fb-453). `snapshot`: two heads' trees
/// compared directly — a path absent on one side is not proof either side
/// removed it. `contribution`: fork point vs branch (what the branch did).
/// `predicted_merge`: target vs the predicted merge result. `unavailable`:
/// the requested comparison could not be computed (rows are empty).
const EVIDENCE_SNAPSHOT: &str = "snapshot";
const EVIDENCE_CONTRIBUTION: &str = "contribution";
const EVIDENCE_PREDICTED_MERGE: &str = "predicted_merge";
const EVIDENCE_UNAVAILABLE: &str = "unavailable";

/// Map the base source a diff was computed from to its evidence kind. Every
/// base that is not a certified fork point or a predicted merge result is a
/// snapshot comparison (including the net-merge tree fallback).
fn evidence_kind_for_source(source: &str) -> &'static str {
    match source {
        "fork_point" | "unborn_main_empty_tree" | "working_tree_vs_fork_point" => {
            EVIDENCE_CONTRIBUTION
        }
        "predicted_merge_result" => EVIDENCE_PREDICTED_MERGE,
        "contribution_unavailable" | "diff_unavailable" => EVIDENCE_UNAVAILABLE,
        _ => EVIDENCE_SNAPSHOT,
    }
}

/// fb-453: qualify each row of snapshot evidence so a snapshot-only absence
/// is never read as a contribution deletion. Other evidence kinds are left
/// untouched (their `status` already means what it says).
fn qualify_snapshot_rows(files: &mut [FileSummaryJson], evidence_kind: &str) {
    if evidence_kind != EVIDENCE_SNAPSHOT {
        return;
    }
    for file in files {
        file.basis = Some(match file.status {
            "deleted" => "snapshot_absence",
            "added" => "snapshot_presence",
            _ => "snapshot_difference",
        });
    }
}

/// How many hashes each `ancestry_diagnostic` list names before truncating.
const ANCESTRY_DIAGNOSTIC_HASH_LIMIT: usize = 64;

/// fb-470: read-only receipt of which ancestry edges the local/cached graph
/// lacks and whether they can matter for the merge base. Consumes the same
/// certification the fork point / merge base use; never fetches or repairs.
#[derive(Debug, Serialize)]
struct AncestryDiagnosticJson {
    /// `certified` (a base is proven despite any gaps), `incomplete_ancestry`
    /// (gaps could hide a nearer base), or `no_common_ancestor` (complete
    /// histories share no commit).
    resolution: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    proven_base: Option<String>,
    /// Commits referenced as parents but absent locally. For `certified`,
    /// the residual gaps of both walks; otherwise the gaps blocking proof.
    missing: Vec<String>,
    missing_count: usize,
    /// The first-parent gap below an uncertified candidate base: fetching it
    /// lets a retry link deep gaps into the candidate's ancestry.
    link_gaps: Vec<String>,
    link_gap_count: usize,
    /// `true`: every listed gap is irrelevant to the proven base (the
    /// complete graph would select the same base). `"unknown"`: a gap may
    /// hide a nearer base. `false`: no base exists and nothing is missing.
    below_proven_base: serde_json::Value,
    #[serde(skip_serializing_if = "is_false")]
    truncated: bool,
    /// False when a verified tip-to-tip path proves the base and only a
    /// bounded sample of irrelevant older ancestry was inspected. Counts
    /// then describe observed gaps, not all gaps in the repository history.
    #[serde(skip_serializing_if = "Option::is_none")]
    residual_scan_complete: Option<bool>,
}

fn ancestry_diagnostic(
    repo: &dyn Repository,
    comparison: &BranchComparison,
) -> Result<Option<AncestryDiagnosticJson>> {
    use crate::commands::merge::CommonAncestorCertificate;
    let (Some(left), Some(right)) = (
        comparison.branch_head.as_ref(),
        comparison.against_head.as_ref(),
    ) else {
        return Ok(None);
    };
    let (certificate, left_walk, right_walk) =
        crate::commands::merge::certify_common_ancestor(repo, left, right)?;
    let scan_complete = left_walk.residual_scan_complete() && right_walk.residual_scan_complete();
    let mut residual: Vec<Hash> = left_walk
        .missing_edges()
        .iter()
        .chain(right_walk.missing_edges())
        .cloned()
        .collect();
    let (resolution, proven_base, missing, link_gaps, below) = match certificate {
        CommonAncestorCertificate::Certified(base) => {
            if residual.is_empty() && scan_complete {
                return Ok(None);
            }
            (
                "certified",
                Some(base.to_string()),
                std::mem::take(&mut residual),
                Vec::new(),
                serde_json::Value::Bool(true),
            )
        }
        CommonAncestorCertificate::Uncertified { missing, link_gaps } => (
            "incomplete_ancestry",
            None,
            missing,
            link_gaps,
            serde_json::Value::from("unknown"),
        ),
        CommonAncestorCertificate::NoCommonAncestor if residual.is_empty() => (
            "no_common_ancestor",
            None,
            Vec::new(),
            Vec::new(),
            serde_json::Value::Bool(false),
        ),
        CommonAncestorCertificate::NoCommonAncestor => (
            "incomplete_ancestry",
            None,
            std::mem::take(&mut residual),
            Vec::new(),
            serde_json::Value::from("unknown"),
        ),
    };
    let listed = |hashes: Vec<Hash>| -> (Vec<String>, usize) {
        let mut hashes: Vec<String> = hashes.iter().map(ToString::to_string).collect();
        hashes.sort();
        hashes.dedup();
        let count = hashes.len();
        hashes.truncate(ANCESTRY_DIAGNOSTIC_HASH_LIMIT);
        (hashes, count)
    };
    let (missing, missing_count) = listed(missing);
    let (link_gaps, link_gap_count) = listed(link_gaps);
    Ok(Some(AncestryDiagnosticJson {
        resolution,
        proven_base,
        truncated: !scan_complete
            || missing_count > missing.len()
            || link_gap_count > link_gaps.len(),
        residual_scan_complete: (!scan_complete).then_some(false),
        missing,
        missing_count,
        link_gaps,
        link_gap_count,
        below_proven_base: below,
    }))
}

fn lineage_json(comparison: &BranchComparison) -> LineageJson {
    lineage_json_with_count(comparison, comparison.branch_commit_count)
}

fn lineage_json_with_count(
    comparison: &BranchComparison,
    branch_commit_count: usize,
) -> LineageJson {
    LineageJson {
        branch_parent: comparison.parent.clone(),
        branch_own_head: comparison.branch_own_head.as_ref().map(ToString::to_string),
        branch_effective_head: comparison.branch_head.as_ref().map(ToString::to_string),
        against_head: comparison.against_head.as_ref().map(ToString::to_string),
        comparison_head: comparison.comparison_head.as_ref().map(ToString::to_string),
        comparison_source: comparison.comparison_source.clone(),
        fork_point: comparison.fork_point.as_ref().map(ToString::to_string),
        branch_commit_count,
        caveats: comparison.caveats.clone(),
    }
}

pub(crate) fn summary_merge_preview(
    branch: &str,
    comparison: &BranchComparison,
) -> MergePreviewJson {
    unavailable_merge_preview(
        branch,
        comparison.parent.clone(),
        comparison.branch_head.clone(),
        comparison.against_head.clone(),
        comparison,
        "merge prediction skipped for summary analysis depth",
        Vec::new(),
    )
}

pub(crate) fn branch_triage_evidence(
    repo: &dyn Repository,
    branch: &str,
    against: &str,
    remote: bool,
    include_merge_preview: bool,
    target: &RemoteHeadObservation,
) -> Result<(BranchComparison, BranchTriageJson)> {
    let comparison = branch_comparison(repo, branch, against)?;
    let tree_evidence = tree_diff_evidence(repo, &comparison, branch, against)?;
    let merge_preview = if include_merge_preview {
        merge_preview_for_branch(repo, branch, target)?
    } else {
        summary_merge_preview(branch, &comparison)
    };
    let triage = branch_triage_json(
        repo,
        branch,
        remote,
        &comparison,
        &tree_evidence.changes,
        &tree_evidence.changed_files,
        &merge_preview,
    )?;
    Ok((comparison, triage))
}

pub(crate) fn remote_branch_triage_evidence(
    repo: &dyn Repository,
    source: &RemoteAnalysisBranch,
    target: &RemoteAnalysisBranch,
    include_merge_preview: bool,
) -> Result<(BranchComparison, BranchTriageJson)> {
    let comparison = remote_branch_comparison(repo, source, target)?;
    let tree_evidence = tree_diff_evidence(repo, &comparison, &source.name, &target.name)?;
    let merge_preview = if include_merge_preview {
        merge_preview_for_remote_branch(repo, source, target)?
    } else {
        summary_merge_preview(&source.name, &comparison)
    };
    let triage = branch_triage_json(
        repo,
        &source.name,
        true,
        &comparison,
        &tree_evidence.changes,
        &tree_evidence.changed_files,
        &merge_preview,
    )?;
    Ok((comparison, triage))
}

fn branch_triage_json(
    repo: &dyn Repository,
    branch: &str,
    remote: bool,
    comparison: &BranchComparison,
    changes: &[FileChange],
    changed_files: &[FileSummaryJson],
    merge_preview: &MergePreviewJson,
) -> Result<BranchTriageJson> {
    let missing_blob_paths: Vec<String> = changed_files
        .iter()
        .filter(|file| !file.stats_available)
        .map(|file| file.path.clone())
        .collect();
    derive_branch_triage(
        repo,
        BranchTriageInput {
            branch,
            remote,
            branch_commit_count: comparison.branch_commit_count,
            changed_files: changes,
            branch_manifest: &comparison.branch_manifest,
            against_manifest: &comparison.comparison_manifest,
            missing_blob_paths: &missing_blob_paths,
            local_snapshot_missing: !comparison.branch_snapshot_available
                || !comparison.comparison_snapshot_available,
            against_head_missing: comparison.against_head.is_none()
                && !merge_preview
                    .merge_safety
                    .as_ref()
                    .is_some_and(|s| s.certified && s.assessment_kind == "target_initialization"),
            merge_preview,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn review_json(
    branch: &str,
    against: &str,
    comparison: &BranchComparison,
    worktree_dirty: Option<bool>,
    dirty_file_count: Option<usize>,
    changed_file_count: usize,
    changed_files: Vec<FileSummaryJson>,
    changed_files_page: Option<ChangedFilesPageJson>,
    files_identical_to_against: IdenticalFilesJson,
    merge_preview: Option<ReviewMergePreviewJson>,
    caveats: Vec<String>,
    recommended_next_commands: Vec<String>,
    triage: BranchTriageJson,
) -> ReviewJson {
    let mut changed_files = changed_files;
    qualify_snapshot_rows(&mut changed_files, EVIDENCE_SNAPSHOT);
    ReviewJson {
        schema_version: SCHEMA_VERSION,
        branch: branch.to_string(),
        against: against.to_string(),
        branch_head: comparison.branch_head.as_ref().map(ToString::to_string),
        parent: comparison.parent.clone(),
        worktree_dirty,
        dirty_file_count,
        changed_file_count,
        evidence_kind: EVIDENCE_SNAPSHOT,
        changed_files,
        changed_files_page,
        files_identical_to_against,
        merge_lineage_evidence: lineage_json(comparison),
        ancestry_diagnostic: None,
        merge_preview,
        recommended_action: triage.recommended_action,
        recommended_action_detail: triage.recommended_action_detail,
        reason: triage.reason,
        confidence: triage.confidence,
        analysis_depth: triage.analysis_depth,
        analysis_budget_exhausted: triage.analysis_budget_exhausted,
        next_detail_command: triage.next_detail_command,
        close_allowed: triage.close_allowed,
        vcs_merge_safe: triage.vcs_merge_safe,
        merge_allowed: triage.merge_allowed,
        checks: triage.checks,
        mergeability: triage.mergeability,
        contribution: triage.contribution,
        target_risk: triage.target_risk,
        unique_contribution: triage.unique_contribution,
        missing_data: triage.missing_data,
        acquisition: None,
        caveats,
        recommended_next_commands,
    }
}
