//! What a key list refuses. A server stores the list and every client checks
//! it, so each rule here is what stops a server, or anyone who can write to
//! it, from adding a holder, keeping a revoked one, or rewriting history.

use super::*;
use ed25519_dalek::{Signer as _, SigningKey};

const PATH: &str = "secret";
const FOLDER: &str = "00112233445566778899aabbccddeeff";

/// A device for tests: a fixed Ed25519 seed, and an X25519 key that is only
/// ever hashed into the fingerprint here.
struct Dev {
    signing: SigningKey,
    x25519: [u8; 32],
    user: &'static str,
    name: &'static str,
}

impl Dev {
    fn new(seed: u8, user: &'static str, name: &'static str) -> Dev {
        Dev {
            signing: SigningKey::from_bytes(&[seed; 32]),
            x25519: [seed.wrapping_add(100); 32],
            user,
            name,
        }
    }

    fn holder(&self) -> Holder {
        Holder::device(
            &self.signing.verifying_key().to_bytes(),
            &self.x25519,
            Some(self.user),
            self.name,
        )
    }

    fn id(&self) -> String {
        self.holder().id
    }

    fn sign(&self, body: &EntryBody) -> SignedEntry {
        sign_text(&self.signing, serde_json::to_string(body).unwrap())
    }
}

fn sign_text(key: &SigningKey, body: String) -> SignedEntry {
    let signature = key.sign(&signed_bytes(&body));
    SignedEntry {
        body,
        signature: data_encoding::HEXLOWER.encode(&signature.to_bytes()),
    }
}

fn wrap(to: &str, version: u32) -> Wrap {
    Wrap {
        to: to.to_string(),
        version,
        kind: DEVICE_WRAP_TYPE.to_string(),
        data: format!("wrapped-{version}-for-{}", &to[..8]),
    }
}

fn new_key(version: u32) -> Option<NewKey> {
    Some(NewKey {
        version,
        check: format!("check-{version}"),
    })
}

fn body(op: Op, seq: u64, prev: Option<&SignedEntry>, by: &Dev) -> EntryBody {
    EntryBody {
        version: VERSION,
        path: PATH.to_string(),
        folder: FOLDER.to_string(),
        seq,
        prev: prev.map(SignedEntry::hash),
        op,
        by: by.id(),
        at: "2026-11-27T00:00:00Z".to_string(),
        add: Vec::new(),
        remove: Vec::new(),
        new_key: None,
        wraps: Vec::new(),
    }
}

fn create_body(by: &Dev) -> EntryBody {
    EntryBody {
        add: vec![by.holder()],
        new_key: new_key(1),
        wraps: vec![wrap(&by.id(), 1)],
        ..body(Op::Create, 0, None, by)
    }
}

/// Grant `to` every key version up to `versions`.
fn grant_body(prev: &SignedEntry, seq: u64, by: &Dev, to: Holder, versions: u32) -> EntryBody {
    EntryBody {
        wraps: (1..=versions).map(|v| wrap(&to.id, v)).collect(),
        add: vec![to],
        ..body(Op::Grant, seq, Some(prev), by)
    }
}

/// Remove `gone` and wrap `version` to everyone who is left.
fn revoke_body(
    prev: &SignedEntry,
    seq: u64,
    by: &Dev,
    gone: &[&Dev],
    left: &[&Dev],
    version: u32,
) -> EntryBody {
    EntryBody {
        remove: gone.iter().map(|d| d.id()).collect(),
        new_key: new_key(version),
        wraps: left.iter().map(|d| wrap(&d.id(), version)).collect(),
        ..body(Op::Revoke, seq, Some(prev), by)
    }
}

fn rotate_body(prev: &SignedEntry, seq: u64, by: &Dev, all: &[&Dev], version: u32) -> EntryBody {
    EntryBody {
        new_key: new_key(version),
        wraps: all.iter().map(|d| wrap(&d.id(), version)).collect(),
        ..body(Op::Rotate, seq, Some(prev), by)
    }
}

fn alice() -> Dev {
    Dev::new(1, "alice", "alice-laptop")
}
fn bob() -> Dev {
    Dev::new(2, "bob", "bob-laptop")
}
fn mallory() -> Dev {
    Dev::new(3, "mallory", "mallory-laptop")
}

/// The refusal's message, which must name `why`.
#[track_caller]
fn refused(entries: &[SignedEntry], why: &str) {
    match KeyList::verify(entries) {
        Ok(list) => panic!("expected a refusal ({why}), got a list at seq {}", list.seq),
        Err(e) => {
            let text = e.to_string();
            assert!(
                matches!(e, OakError::EncryptedPath(_)),
                "wrong error kind: {text}"
            );
            assert!(text.contains(why), "{text:?} should say {why:?}");
        }
    }
}

/// Alice creates the key and grants Bob.
fn alice_and_bob() -> (Dev, Dev, Vec<SignedEntry>) {
    let (a, b) = (alice(), bob());
    let e0 = a.sign(&create_body(&a));
    let e1 = a.sign(&grant_body(&e0, 1, &a, b.holder(), 1));
    (a, b, vec![e0, e1])
}

#[test]
fn a_whole_history_verifies_and_says_who_holds_what() {
    let (a, b, mut entries) = alice_and_bob();
    // Bob, once a holder, may sign too: he rotates, then Alice revokes him.
    let e2 = b.sign(&rotate_body(&entries[1], 2, &b, &[&a, &b], 2));
    entries.push(e2);
    let e3 = a.sign(&revoke_body(&entries[2], 3, &a, &[&b], &[&a], 3));
    entries.push(e3);

    let list = KeyList::verify(&entries).unwrap();
    assert_eq!(list.path, PATH);
    assert_eq!(list.folder.to_hex(), FOLDER);
    assert_eq!(list.seq, 3);
    assert_eq!(list.key_version, 3);
    assert_eq!(list.head, entries[3].hash());
    assert_eq!(
        list.history,
        entries.iter().map(SignedEntry::hash).collect::<Vec<_>>()
    );
    assert_eq!(list.holders.keys().cloned().collect::<Vec<_>>(), [a.id()]);
    assert_eq!(
        list.checks.keys().copied().collect::<Vec<_>>(),
        [1, 2, 3],
        "every version's check is kept"
    );
    // A revoked holder's wraps are dropped, every version of them.
    assert!(list.wraps.keys().all(|(to, _)| *to == a.id()));
    assert_eq!(list.wraps.len(), 3);
    assert_eq!(list.people(), 1);
}

#[test]
fn extending_one_entry_at_a_time_agrees_with_verifying_the_whole() {
    let (a, _b, entries) = alice_and_bob();
    let first = KeyList::verify(&entries[..1]).unwrap();
    assert_eq!(
        first.extended(&entries[1]).unwrap(),
        KeyList::verify(&entries).unwrap()
    );
    // `extended` doesn't change the list it extends.
    assert_eq!(first, KeyList::verify(&entries[..1]).unwrap());
    // And it applies every rule `verify` does: the same entry twice is refused.
    let both = KeyList::verify(&entries).unwrap();
    assert!(both.extended(&entries[1]).is_err());
    let _ = a;
}

#[test]
fn an_empty_or_overlong_list_is_refused() {
    refused(&[], "it is empty");
    let a = alice();
    let e0 = a.sign(&create_body(&a));
    refused(&vec![e0.clone(); MAX_ENTRIES + 1], "it is too long");
    // Nor can one be made overlong: nobody could read the path after that.
    let mut full = KeyList::verify(std::slice::from_ref(&e0)).unwrap();
    full.history = vec![full.head.clone(); MAX_ENTRIES];
    let error = full.extended(&e0).unwrap_err();
    assert!(error.to_string().contains("it is too long"), "{error}");
}

#[test]
fn a_changed_body_or_signature_is_refused() {
    let (_a, _b, entries) = alice_and_bob();

    // The body is signed exactly as stored: even whitespace counts.
    let mut spaced = entries.clone();
    spaced[1].body = format!("{} ", spaced[1].body);
    refused(&spaced, "its signature is wrong");

    let mut changed = entries.clone();
    changed[1].body = changed[1].body.replace("2026-11-27", "2026-11-28");
    assert_ne!(changed[1].body, entries[1].body);
    refused(&changed, "its signature is wrong");

    let mut flipped = entries.clone();
    let mut sig = flipped[1].signature.clone().into_bytes();
    sig[10] = if sig[10] == b'0' { b'1' } else { b'0' };
    flipped[1].signature = String::from_utf8(sig).unwrap();
    refused(&flipped, "its signature is wrong");

    for bad in ["", "zz", &entries[1].signature.to_ascii_uppercase()] {
        let mut odd = entries.clone();
        odd[1].signature = bad.to_string();
        refused(&odd, "its signature is wrong");
    }

    // The first entry's signature is checked too.
    let mut first = entries.clone();
    first[0].signature = entries[1].signature.clone();
    refused(&first[..1], "its signature is wrong");
}

#[test]
fn a_signature_without_the_domain_is_refused() {
    // A signature over the bare body (not what `signed_bytes` covers) must
    // not verify, so a signature made for something else can't be reused.
    let a = alice();
    let text = serde_json::to_string(&create_body(&a)).unwrap();
    let bare = a.signing.sign(text.as_bytes());
    let entry = SignedEntry {
        body: text,
        signature: data_encoding::HEXLOWER.encode(&bare.to_bytes()),
    };
    refused(&[entry], "its signature is wrong");
}

#[test]
fn an_entry_signed_by_someone_else_in_a_holders_name_is_refused() {
    let (a, b, mut entries) = alice_and_bob();
    let m = mallory();
    // Names Alice as signer, but Mallory signed it.
    let forged = sign_text(
        &m.signing,
        serde_json::to_string(&grant_body(&entries[1], 2, &a, m.holder(), 1)).unwrap(),
    );
    entries.push(forged);
    refused(&entries, "its signature is wrong");
    let _ = b;
}

#[test]
fn only_a_current_holder_may_sign() {
    let (a, b, entries) = alice_and_bob();
    let m = mallory();

    // Mallory can't grant herself.
    let mut grab = entries.clone();
    grab.push(m.sign(&grant_body(&entries[1], 2, &m, m.holder(), 1)));
    refused(&grab, "its signer did not hold the key");

    // Once revoked, Bob can't sign anything, not even a grant to himself.
    let mut revoked = entries.clone();
    revoked.push(a.sign(&revoke_body(&entries[1], 2, &a, &[&b], &[&a], 2)));
    let mut again = revoked.clone();
    again.push(b.sign(&grant_body(&revoked[2], 3, &b, m.holder(), 2)));
    refused(&again, "its signer did not hold the key");
    let mut rotate = revoked.clone();
    rotate.push(b.sign(&rotate_body(&revoked[2], 3, &b, &[&a], 3)));
    refused(&rotate, "its signer did not hold the key");
}

#[test]
fn a_recipient_holds_the_key_but_cannot_sign() {
    let (a, _b, mut entries) = alice_and_bob();
    let recovery = Holder::recipient("age1recoverykeyexample", "recovery");
    entries.push(a.sign(&grant_body(&entries[1], 2, &a, recovery.clone(), 1)));
    let list = KeyList::verify(&entries).unwrap();
    assert!(list.holders.contains_key(&recovery.id));
    assert!(!list.holders[&recovery.id].is_device());

    // An entry naming the recipient as signer, signed by any key, is refused.
    let mut by_recipient = body(Op::Rotate, 3, Some(&entries[2]), &a);
    by_recipient.by = recovery.id.clone();
    by_recipient.new_key = new_key(2);
    by_recipient.wraps = list.holders.keys().map(|id| wrap(id, 2)).collect();
    entries.push(a.sign(&by_recipient));
    refused(&entries, "its signer is not a device");
}

#[test]
fn the_first_entry_must_create_the_key_for_its_signer() {
    let (a, b) = (alice(), bob());

    for op in [Op::Grant, Op::Revoke, Op::Rotate] {
        let mut first = create_body(&a);
        first.op = op;
        refused(&[a.sign(&first)], "the first entry must create the key");
    }
    let mut late = create_body(&a);
    late.seq = 1;
    refused(&[a.sign(&late)], "the first entry must create the key");
    let mut with_prev = create_body(&a);
    with_prev.prev = Some("0".repeat(64));
    refused(&[a.sign(&with_prev)], "the first entry must create the key");

    // It adds its signer and nobody else.
    let mut none = create_body(&a);
    none.add.clear();
    refused(
        &[a.sign(&none)],
        "the first entry must add exactly its signer",
    );
    let mut two = create_body(&a);
    two.add.push(b.holder());
    two.wraps.push(wrap(&b.id(), 1));
    refused(
        &[a.sign(&two)],
        "the first entry must add exactly its signer",
    );
    let mut other = create_body(&a);
    other.add = vec![b.holder()];
    refused(
        &[a.sign(&other)],
        "the first entry must add exactly its signer",
    );

    // A creator who isn't a device (a recipient) can't sign it.
    let recovery = Holder::recipient("age1recoverykeyexample", "recovery");
    let mut recipient = create_body(&a);
    recipient.by = recovery.id.clone();
    recipient.add = vec![recovery.clone()];
    recipient.wraps = vec![wrap(&recovery.id, 1)];
    refused(&[a.sign(&recipient)], "its signer is not a device");

    // And only the first entry creates.
    let e0 = a.sign(&create_body(&a));
    let mut again = create_body(&a);
    again.seq = 1;
    again.prev = Some(e0.hash());
    refused(
        &[e0.clone(), a.sign(&again)],
        "only the first entry creates the key",
    );

    let mut bad_folder = create_body(&a);
    bad_folder.folder = "not-hex".to_string();
    assert!(KeyList::verify(&[a.sign(&bad_folder)]).is_err());
}

#[test]
fn every_entry_must_follow_the_one_before_it() {
    let (a, b, entries) = alice_and_bob();
    let rotate = |seq, prev: Option<&SignedEntry>| {
        let mut body = rotate_body(&entries[1], seq, &a, &[&a, &b], 2);
        body.prev = prev.map(SignedEntry::hash);
        a.sign(&body)
    };
    let follow = "it does not follow the entry before it";

    // Wrong hash, no hash, skipped and repeated sequence numbers.
    refused(
        &[entries.clone(), vec![rotate(2, Some(&entries[0]))]].concat(),
        follow,
    );
    refused(&[entries.clone(), vec![rotate(2, None)]].concat(), follow);
    refused(
        &[entries.clone(), vec![rotate(3, Some(&entries[1]))]].concat(),
        follow,
    );
    refused(
        &[entries.clone(), vec![rotate(1, Some(&entries[1]))]].concat(),
        follow,
    );

    // Replaying an entry, or dropping or reordering one, breaks the chain.
    refused(
        &[entries.clone(), vec![entries[1].clone()]].concat(),
        follow,
    );
    let e2 = rotate(2, Some(&entries[1]));
    refused(&[entries[0].clone(), e2.clone()], follow);
    refused(&[entries[0].clone(), e2, entries[1].clone()], follow);
}

#[test]
fn an_entry_for_another_path_or_folder_is_refused() {
    let (a, b, entries) = alice_and_bob();
    let mut path = rotate_body(&entries[1], 2, &a, &[&a, &b], 2);
    path.path = "elsewhere".to_string();
    refused(
        &[entries.clone(), vec![a.sign(&path)]].concat(),
        "it is for another encrypted path",
    );

    let mut folder = rotate_body(&entries[1], 2, &a, &[&a, &b], 2);
    folder.folder = "ffeeddccbbaa99887766554433221100".to_string();
    refused(
        &[entries.clone(), vec![a.sign(&folder)]].concat(),
        "it is for another encrypted path",
    );

    // The same folder spelled in capitals is another folder as far as the
    // list goes.
    let mut caps = rotate_body(&entries[1], 2, &a, &[&a, &b], 2);
    caps.folder = FOLDER.to_ascii_uppercase();
    refused(
        &[entries, vec![a.sign(&caps)]].concat(),
        "it is for another encrypted path",
    );
}

#[test]
fn a_holder_whose_id_is_not_its_keys_is_refused() {
    let (a, b, entries) = alice_and_bob();
    let m = mallory();

    // Mallory's keys under Bob's id (or any made-up id).
    let mut squat = m.holder();
    squat.id = b.id();
    let mut grant = grant_body(&entries[0], 1, &a, squat, 1);
    grant.wraps = vec![wrap(&b.id(), 1)];
    refused(
        &[entries[0].clone(), a.sign(&grant)],
        "a holder's id does not match its keys",
    );

    let mut recipient = Holder::recipient("age1recoverykeyexample", "recovery");
    recipient.id = recipient_id("age1somethingelse");
    refused(
        &[
            entries[0].clone(),
            a.sign(&grant_body(&entries[0], 1, &a, recipient, 1)),
        ],
        "a holder's id does not match its keys",
    );

    let mut not_hex = m.holder();
    if let HolderKey::Device { ed25519, .. } = &mut not_hex.key {
        *ed25519 = "zz".repeat(32);
    }
    refused(
        &[
            entries[0].clone(),
            a.sign(&grant_body(&entries[0], 1, &a, not_hex, 1)),
        ],
        "a holder's id does not match its keys",
    );

    // The creator is checked the same way.
    let mut creator = create_body(&a);
    creator.add[0].id = m.id();
    creator.by = m.id();
    refused(&[a.sign(&creator)], "a holder's id does not match its keys");
    let _ = entries;
}

#[test]
fn grants_add_holders_and_make_no_key() {
    let (a, b, entries) = alice_and_bob();
    let m = mallory();
    let e0 = &entries[0];

    let mut keyed = grant_body(e0, 1, &a, b.holder(), 1);
    keyed.new_key = new_key(2);
    refused(&[e0.clone(), a.sign(&keyed)], "a grant does not make a key");

    let mut empty = grant_body(e0, 1, &a, b.holder(), 1);
    empty.add.clear();
    empty.wraps.clear();
    refused(&[e0.clone(), a.sign(&empty)], "a grant must add someone");

    refused(
        &[
            entries.clone(),
            vec![a.sign(&grant_body(&entries[1], 2, &a, b.holder(), 1))],
        ]
        .concat(),
        "it adds someone who already holds the key",
    );
    refused(
        &[e0.clone(), a.sign(&grant_body(e0, 1, &a, a.holder(), 1))],
        "it adds someone who already holds the key",
    );
    let mut twice = grant_body(e0, 1, &a, b.holder(), 1);
    twice.add.push(b.holder());
    refused(
        &[e0.clone(), a.sign(&twice)],
        "it adds someone who already holds the key",
    );

    let mut removes = grant_body(e0, 1, &a, m.holder(), 1);
    removes.remove = vec![a.id()];
    refused(
        &[e0.clone(), a.sign(&removes)],
        "only a revoke removes holders",
    );
}

#[test]
fn revokes_and_rotates_make_a_new_key_and_only_revokes_remove() {
    let (a, b, entries) = alice_and_bob();
    let m = mallory();
    let e1 = &entries[1];
    let with = |entry: SignedEntry| [entries.clone(), vec![entry]].concat();

    let mut keyless = revoke_body(e1, 2, &a, &[&b], &[&a], 2);
    keyless.new_key = None;
    refused(&with(a.sign(&keyless)), "it must make a new key version");
    let mut keyless = rotate_body(e1, 2, &a, &[&a, &b], 2);
    keyless.new_key = None;
    keyless.wraps.clear();
    refused(&with(a.sign(&keyless)), "it must make a new key version");

    refused(
        &with(a.sign(&revoke_body(e1, 2, &a, &[], &[&a, &b], 2))),
        "a revoke must remove someone",
    );
    refused(
        &with(a.sign(&revoke_body(e1, 2, &a, &[&m], &[&a, &b], 2))),
        "it removes someone who does not hold the key",
    );
    refused(
        &with(a.sign(&revoke_body(e1, 2, &a, &[&a, &b], &[], 2))),
        "it leaves nobody holding the key",
    );

    let mut adds = revoke_body(e1, 2, &a, &[&b], &[&a], 2);
    adds.add = vec![m.holder()];
    adds.wraps.push(wrap(&m.id(), 2));
    refused(&with(a.sign(&adds)), "only a grant adds holders");
    let mut adds = rotate_body(e1, 2, &a, &[&a, &b], 2);
    adds.add = vec![m.holder()];
    refused(&with(a.sign(&adds)), "only a grant adds holders");

    let mut removes = rotate_body(e1, 2, &a, &[&a], 2);
    removes.remove = vec![b.id()];
    refused(&with(a.sign(&removes)), "only a revoke removes holders");

    // A holder may revoke itself while others remain.
    let list = KeyList::verify(&with(a.sign(&revoke_body(e1, 2, &a, &[&a], &[&b], 2)))).unwrap();
    assert_eq!(list.holders.keys().cloned().collect::<Vec<_>>(), [b.id()]);
}

#[test]
fn key_versions_go_up_by_one() {
    let (a, b, entries) = alice_and_bob();
    let with = |entry: SignedEntry| [entries.clone(), vec![entry]].concat();
    for version in [0, 1, 3, u32::MAX] {
        let body = rotate_body(&entries[1], 2, &a, &[&a, &b], version);
        refused(&with(a.sign(&body)), "its key version is out of order");
    }
    let mut first = create_body(&a);
    first.new_key = new_key(2);
    first.wraps = vec![wrap(&a.id(), 2)];
    refused(&[a.sign(&first)], "its key version is out of order");
    let mut none = create_body(&a);
    none.new_key = None;
    refused(&[a.sign(&none)], "it must make a new key version");
}

#[test]
fn wraps_go_only_to_who_should_have_them_and_everyone_has_every_version() {
    let (a, b, entries) = alice_and_bob();
    let m = mallory();
    let e1 = &entries[1];
    let with = |entry: SignedEntry| [entries.clone(), vec![entry]].concat();
    let should_not = "it wraps a key it should not";

    // A grant wraps only to those it adds, and only versions that exist.
    let mut to_holder = grant_body(e1, 2, &a, m.holder(), 1);
    to_holder.wraps.push(wrap(&b.id(), 1));
    refused(&with(a.sign(&to_holder)), should_not);
    let mut to_stranger = grant_body(e1, 2, &a, m.holder(), 1);
    to_stranger.wraps.push(wrap(&"9".repeat(64), 1));
    refused(&with(a.sign(&to_stranger)), should_not);
    let mut future = grant_body(e1, 2, &a, m.holder(), 1);
    future.wraps.push(wrap(&m.id(), 2));
    refused(&with(a.sign(&future)), should_not);

    // A revoke or rotate wraps only its new version, and only to holders.
    let mut old = rotate_body(e1, 2, &a, &[&a, &b], 2);
    old.wraps.push(wrap(&m.id(), 2));
    refused(&with(a.sign(&old)), should_not);
    let mut to_revoked = revoke_body(e1, 2, &a, &[&b], &[&a], 2);
    to_revoked.wraps.push(wrap(&b.id(), 2));
    refused(&with(a.sign(&to_revoked)), should_not);
    let mut old_version = rotate_body(e1, 2, &a, &[&a, &b], 2);
    old_version.wraps.push(wrap(&a.id(), 1));
    refused(&with(a.sign(&old_version)), should_not);

    let mut dup = rotate_body(e1, 2, &a, &[&a, &b], 2);
    dup.wraps.push(wrap(&b.id(), 2));
    refused(&with(a.sign(&dup)), "it wraps one key twice");

    // Leaving someone without a version is refused, whoever it is.
    let left = "a holder is left without a key version";
    refused(&with(a.sign(&rotate_body(e1, 2, &a, &[&a], 2)))[..], left);
    let rotated = with(a.sign(&rotate_body(e1, 2, &a, &[&a, &b], 2)));
    refused(
        &[
            rotated.clone(),
            vec![a.sign(&grant_body(&rotated[2], 3, &a, m.holder(), 1))],
        ]
        .concat(),
        left,
    );
    let mut creator = create_body(&a);
    creator.wraps.clear();
    refused(&[a.sign(&creator)], left);
}

#[test]
fn entries_in_another_format_are_refused() {
    let a = alice();
    let mut newer = create_body(&a);
    newer.version = VERSION + 1;
    refused(&[a.sign(&newer)], "in a newer format");

    // A field this version doesn't know is refused rather than ignored.
    let mut value = serde_json::to_value(create_body(&a)).unwrap();
    value["admin"] = serde_json::json!(true);
    refused(
        &[sign_text(&a.signing, value.to_string())],
        "an entry can't be read",
    );
    refused(
        &[sign_text(&a.signing, "not json".into())],
        "an entry can't be read",
    );

    let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(MAX_BODY_BYTES));
    refused(&[sign_text(&a.signing, big)], "an entry is too large");
}

#[test]
fn people_counts_accounts_not_devices() {
    let (a, b, mut entries) = alice_and_bob();
    let phone = Dev::new(4, "alice", "alice-phone");
    entries.push(a.sign(&grant_body(&entries[1], 2, &a, phone.holder(), 1)));
    let list = KeyList::verify(&entries).unwrap();
    assert_eq!(list.holders.len(), 3);
    assert_eq!(list.people(), 2, "two devices of alice count once");

    let recovery = Holder::recipient("age1recoverykeyexample", "recovery");
    entries.push(phone.sign(&grant_body(&entries[2], 3, &phone, recovery, 1)));
    assert_eq!(KeyList::verify(&entries).unwrap().people(), 3);
    let _ = b;
}

#[test]
fn recipients_and_fingerprints_have_one_form() {
    let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIO6Etk+ma3NgzvtFBWOpSM+WG/Z0Hsm6gJbfcQwMk77P";
    assert_eq!(normalize_recipient(&format!("  {key} laptop key\n")), key);
    assert_eq!(recipient_id(&format!("{key} a")), recipient_id(key));
    assert_eq!(normalize_recipient(" age1abc \n"), "age1abc");
    assert_eq!(
        Holder::recipient(&format!("{key} c"), "n").id,
        recipient_id(key)
    );

    let a = alice();
    let id = a.id();
    assert_eq!(id.len(), 64);
    let shown = display_fingerprint(&id);
    assert_eq!(shown.len(), 32 + 7);
    assert_eq!(shown.replace('-', ""), id[..32]);

    assert_eq!(decode32(&encode32(&[7; 32])), Some([7; 32]));
    assert_eq!(
        decode32(&"AB".repeat(32)),
        None,
        "upper case isn't the form"
    );
    assert_eq!(decode32(&"ab".repeat(31)), None);
}

// Post-quantum device keys. The list doesn't parse an `age1pq1…` recipient;
// it only trusts one its device signed, so a server (or another holder)
// can't slip in a key whose secret it holds and have new key versions
// wrapped to it.

/// A stand-in post-quantum recipient; only its prefix and length matter here.
fn pq_recipient(tag: char) -> String {
    format!("age1pq1{}", tag.to_string().repeat(60))
}

/// `by`'s signature over the post-quantum recipient `pq`.
fn pq_signature(by: &Dev, pq: &str) -> String {
    data_encoding::HEXLOWER.encode(&by.signing.sign(&pq_key_signed_bytes(pq)).to_bytes())
}

impl Dev {
    fn holder_with_pq(&self, pq: &str) -> Holder {
        self.holder().with_pq(pq, &pq_signature(self, pq))
    }
}

fn set_pq(holder: &mut Holder, new_pq: Option<String>, new_signature: Option<String>) {
    if let HolderKey::Device {
        pq, pq_signature, ..
    } = &mut holder.key
    {
        *pq = new_pq;
        *pq_signature = new_signature;
    }
}

#[test]
fn verify_pq_key_wants_the_devices_signature_over_that_key() {
    let (b, m) = (bob(), mallory());
    let ed = encode32(&b.signing.verifying_key().to_bytes());
    let pq = pq_recipient('q');
    assert!(verify_pq_key(&ed, &pq, &pq_signature(&b, &pq)));

    // Someone else's signature, or Bob's over another key.
    assert!(!verify_pq_key(&ed, &pq, &pq_signature(&m, &pq)));
    assert!(!verify_pq_key(
        &ed,
        &pq,
        &pq_signature(&b, &pq_recipient('z'))
    ));
    // Bob's signature without the domain, or as a key-list entry: a signature
    // made for one purpose must not pass for the other.
    let raw = data_encoding::HEXLOWER.encode(&b.signing.sign(pq.as_bytes()).to_bytes());
    assert!(!verify_pq_key(&ed, &pq, &raw));
    let as_entry = data_encoding::HEXLOWER.encode(&b.signing.sign(&signed_bytes(&pq)).to_bytes());
    assert!(!verify_pq_key(&ed, &pq, &as_entry));
    // Not hex, or the wrong length.
    assert!(!verify_pq_key(&ed, &pq, "zz"));
    assert!(!verify_pq_key(&ed, &pq, &pq_signature(&b, &pq)[..126]));
    assert!(!verify_pq_key(&ed, &pq, ""));

    // Only `age1pq1…` recipients, and none longer than the bound, even
    // when signed.
    for other in [
        "age1qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqs3290gq".to_string(),
        format!("age1pq1{}", "q".repeat(MAX_PQ_RECIPIENT_LEN)),
    ] {
        assert!(
            !verify_pq_key(&ed, &other, &pq_signature(&b, &other)),
            "{} accepted",
            &other[..12]
        );
    }
    let longest = format!("age1pq1{}", "q".repeat(MAX_PQ_RECIPIENT_LEN - 7));
    assert!(verify_pq_key(&ed, &longest, &pq_signature(&b, &longest)));
}

#[test]
fn a_holders_post_quantum_key_needs_its_devices_signature() {
    let (a, b, m) = (alice(), bob(), mallory());
    let e0 = a.sign(&create_body(&a));
    let grant = |to: Holder| vec![e0.clone(), a.sign(&grant_body(&e0, 1, &a, to, 1))];
    let pq = pq_recipient('q');

    // Signed by Bob's device: the list keeps it.
    let list = KeyList::verify(&grant(b.holder_with_pq(&pq))).unwrap();
    assert_eq!(list.holders[&b.id()].pq(), Some(pq.as_str()));
    assert_eq!(
        list.holders[&b.id()].id,
        b.id(),
        "the pq key isn't in the id"
    );

    let no_match = "a holder's id does not match its keys";
    // Without a signature, or a signature without a key.
    let mut unsigned = b.holder();
    set_pq(&mut unsigned, Some(pq.clone()), None);
    refused(&grant(unsigned), no_match);
    let mut sig_only = b.holder();
    set_pq(&mut sig_only, None, Some(pq_signature(&b, &pq)));
    refused(&grant(sig_only), no_match);
    // Signed by Alice, the granter, rather than Bob's own device.
    refused(
        &grant(b.holder().with_pq(&pq, &pq_signature(&a, &pq))),
        no_match,
    );
    // Bob's signature over a different key.
    refused(
        &grant(
            b.holder()
                .with_pq(&pq_recipient('z'), &pq_signature(&b, &pq)),
        ),
        no_match,
    );
    // Another device's signed key, under Bob's keys.
    let theirs = m.holder_with_pq(&pq);
    let HolderKey::Device {
        pq: their_pq,
        pq_signature: their_signature,
        ..
    } = theirs.key
    else {
        unreachable!()
    };
    let mut borrowed = b.holder();
    set_pq(&mut borrowed, their_pq, their_signature);
    refused(&grant(borrowed), no_match);

    // The creator's key is checked the same way.
    let mut create = create_body(&a);
    create.add = vec![a.holder().with_pq(&pq, &pq_signature(&m, &pq))];
    refused(&[a.sign(&create)], no_match);
    let mut create = create_body(&a);
    create.add = vec![a.holder_with_pq(&pq)];
    let list = KeyList::verify(&[a.sign(&create)]).unwrap();
    assert_eq!(list.holders[&a.id()].pq(), Some(pq.as_str()));
}

#[test]
fn a_new_key_version_may_add_a_holders_post_quantum_key_and_nothing_else() {
    let (a, b, entries) = alice_and_bob();
    let m = mallory();
    let e1 = &entries[1];
    let with = |entry: SignedEntry| [entries.clone(), vec![entry]].concat();
    let changes = "it changes a holder's keys";
    let pq = pq_recipient('q');

    // A rotate carries Bob's newly signed post-quantum key.
    let mut upgrade = rotate_body(e1, 2, &a, &[&a, &b], 2);
    upgrade.add = vec![b.holder_with_pq(&pq)];
    let list = KeyList::verify(&with(a.sign(&upgrade))).unwrap();
    assert_eq!(list.holders[&b.id()].pq(), Some(pq.as_str()));
    assert_eq!(list.holders.len(), 2);
    assert_eq!(list.key_version, 2);

    // So does a revoke, for a holder it keeps.
    let c = Dev::new(4, "carol", "carol-laptop");
    let e2 = a.sign(&grant_body(e1, 2, &a, c.holder(), 1));
    let mut revoke = revoke_body(&e2, 3, &a, &[&c], &[&a, &b], 2);
    revoke.add = vec![b.holder_with_pq(&pq)];
    let list =
        KeyList::verify(&[entries.clone(), vec![e2.clone(), a.sign(&revoke)]].concat()).unwrap();
    assert_eq!(list.holders[&b.id()].pq(), Some(pq.as_str()));
    assert!(!list.holders.contains_key(&c.id()));
    // But not for the holder it removes.
    let mut revoke = revoke_body(&e2, 3, &a, &[&c], &[&a, &b], 2);
    revoke.add = vec![c.holder_with_pq(&pq)];
    refused(
        &[entries.clone(), vec![e2, a.sign(&revoke)]].concat(),
        "it updates someone it removes",
    );

    // A forged post-quantum key fails like any other mismatched holder.
    let mut forged = rotate_body(e1, 2, &a, &[&a, &b], 2);
    forged.add = vec![b.holder().with_pq(&pq, &pq_signature(&a, &pq))];
    refused(
        &with(a.sign(&forged)),
        "a holder's id does not match its keys",
    );

    // Re-adding a holder unchanged, or with no post-quantum key, is not an
    // upgrade.
    let mut same = rotate_body(e1, 2, &a, &[&a, &b], 2);
    same.add = vec![b.holder()];
    refused(&with(a.sign(&same)), changes);

    // Once Bob has one, a later version can't take it away.
    let e2 = a.sign(&upgrade);
    let mut downgrade = rotate_body(&e2, 3, &a, &[&a, &b], 3);
    downgrade.add = vec![b.holder()];
    refused(
        &[entries.clone(), vec![e2.clone(), a.sign(&downgrade)]].concat(),
        changes,
    );

    // An upgrade names a current holder; it never adds one.
    let mut adds = rotate_body(e1, 2, &a, &[&a, &b], 2);
    adds.add = vec![m.holder_with_pq(&pq)];
    refused(&with(a.sign(&adds)), "only a grant adds holders");

    // A recipient holder has no device keys to upgrade.
    let recovery = Holder::recipient("age1recoverykeyexample", "recovery");
    let e2r = a.sign(&grant_body(e1, 2, &a, recovery.clone(), 1));
    let mut to_recipient = EntryBody {
        new_key: new_key(2),
        wraps: vec![wrap(&a.id(), 2), wrap(&b.id(), 2), wrap(&recovery.id, 2)],
        ..body(Op::Rotate, 3, Some(&e2r), &a)
    };
    to_recipient.add = vec![recovery];
    refused(
        &[entries.clone(), vec![e2r, a.sign(&to_recipient)]].concat(),
        changes,
    );

    // A grant can't be used to upgrade: Bob already holds the key.
    refused(
        &with(a.sign(&grant_body(e1, 2, &a, b.holder_with_pq(&pq), 1))),
        "it adds someone who already holds the key",
    );
}
