//! Commit signatures: an SSH signature over a short statement naming a
//! commit.
//!
//! A commit's hash already covers its author, message, time, parents and
//! whole file tree, so the signature doesn't touch the commit: it is carried
//! beside it, the commit's bytes and hash are the same signed or not, and
//! peers that don't know about signatures ignore it.
//!
//! The statement repeats the tree and parents the hash covers. The commit
//! hash joins its fields with newlines and has an older form with one field
//! fewer, so a signature over the hash alone would lean on both never being
//! confused; naming the tree and parents leaves nothing to confuse.

use crate::ssh_signature::{SshPublicKey, SshSignature, SshSignatureError, TouchPolicy};
use crate::Commit;

/// The namespace commits are signed under (`ssh-keygen -Y sign -n`). A
/// signature made for anything else (a release, a git commit) never verifies
/// as a commit's.
pub const COMMIT_NAMESPACE: &str = "oak-commit";

/// The longest signature accepted, in bytes of armor. The largest supported
/// key's is under 1 KiB.
pub const MAX_SIGNATURE_BYTES: usize = 4096;

/// The exact bytes a commit's signature covers.
pub fn statement(commit: &Commit) -> String {
    fn or_none(hash: &Option<crate::Hash>) -> &str {
        hash.as_ref().map_or("none", |hash| hash.as_str())
    }
    format!(
        "oak-commit v1\ncommit {}\ntree {}\nparent {}\nmerge-parent {}\n",
        commit.hash,
        commit.manifest_hash,
        or_none(&commit.parent_hash),
        or_none(&commit.merge_parent_hash),
    )
}

/// Check that `signature` (armored) covers `commit`, and return the key that
/// made it. A security-key signature must assert a touch. Whose key it is, and
/// whether they may sign, is the caller's question.
pub fn verify(commit: &Commit, signature: &str) -> Result<SshPublicKey, SshSignatureError> {
    if signature.len() > MAX_SIGNATURE_BYTES {
        return Err(crate::ssh_signature::err("the signature is too long"));
    }
    let parsed = SshSignature::parse(signature)?;
    parsed.verify(
        statement(commit).as_bytes(),
        COMMIT_NAMESPACE,
        TouchPolicy::Touch,
    )?;
    Ok(parsed.into_public_key())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_string;
    use crate::ssh_signature::test_keys::FakeKey;

    fn commit(branch: &str) -> Commit {
        Commit::new(
            branch.to_string(),
            Some(hash_string("parent")),
            None,
            hash_string("tree"),
            "ana".to_string(),
            None,
            Vec::new(),
        )
        .unwrap()
    }

    fn sign(key: &FakeKey, commit: &Commit) -> String {
        key.sign(statement(commit).as_bytes(), COMMIT_NAMESPACE, 0x01)
    }

    #[test]
    fn every_key_type_signs_and_verifies() {
        let commit = commit("topic");
        for key in FakeKey::all() {
            let signer = verify(&commit, &sign(&key, &commit)).unwrap();
            assert_eq!(signer.to_line(), key.public().to_line());
        }
    }

    #[test]
    fn a_signature_is_for_one_commit() {
        let (signed, other) = (commit("topic"), commit("another"));
        let signature = sign(&FakeKey::ed25519(1), &signed);
        assert!(verify(&other, &signature).is_err());

        // The tree and parents are named, not only hashed.
        for tamper in [
            |c: &mut Commit| c.manifest_hash = hash_string("x"),
            |c: &mut Commit| c.parent_hash = None,
            |c: &mut Commit| c.merge_parent_hash = Some(hash_string("x")),
        ] {
            let mut tampered = signed.clone();
            tamper(&mut tampered);
            assert!(verify(&tampered, &signature).is_err());
        }
    }

    #[test]
    fn a_signature_for_something_else_or_without_a_touch_is_refused() {
        let commit = commit("topic");
        let text = statement(&commit);
        let key = FakeKey::ed25519(1);
        let release = key.sign(text.as_bytes(), "oak-cli-release", 0x01);
        assert!(verify(&commit, &release).is_err());
        let untouched = FakeKey::sk_ed25519(1).sign(text.as_bytes(), COMMIT_NAMESPACE, 0);
        assert!(verify(&commit, &untouched).is_err());
        assert!(verify(&commit, "").is_err());
        assert!(verify(&commit, &"x".repeat(MAX_SIGNATURE_BYTES + 1)).is_err());
    }

    /// The signed bytes are a format: changing them breaks every stored
    /// signature.
    #[test]
    fn statement_is_pinned() {
        let mut commit = commit("topic");
        commit.hash = crate::Hash("c".into());
        commit.manifest_hash = crate::Hash("t".into());
        commit.parent_hash = Some(crate::Hash("p".into()));
        assert_eq!(
            statement(&commit),
            "oak-commit v1\ncommit c\ntree t\nparent p\nmerge-parent none\n"
        );
    }
}
