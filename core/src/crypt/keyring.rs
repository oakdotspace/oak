//! Folder keys: making, wrapping and unwrapping them, and the
//! [`WorktreeCodec`] a checkout uses.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::str::FromStr;

use zeroize::Zeroizing;

use super::chunked::{ChunkKeys, CHUNKED_MIN};
use super::device::{random, recipient_string, DeviceIdentity};
use super::identity::KeyFile;
use super::names::NameKey;
use super::notes::SealedNote;
use super::seal::{ContentKey, Purpose};
use super::{
    covers, tampered, BlobHeader, EncryptedPaths, FolderId, PathState, WorktreeCodec,
    BLOB_FORMAT_V2,
};
use crate::crypt::keylist::{
    EntryBody, Holder, HolderKey, KeyList, NewKey, Op, SignedEntry, Wrap, CLASSIC_DEVICE_WRAP_TYPE,
    DEVICE_WRAP_TYPE, VERSION,
};
use crate::{OakError, Result};

/// One version of a folder key.
pub type FolderKey = Zeroizing<[u8; 32]>;

pub fn new_folder_key() -> Result<FolderKey> {
    let mut key = Zeroizing::new([0u8; 32]);
    random(key.as_mut())?;
    Ok(key)
}

pub fn new_folder_id() -> Result<FolderId> {
    let mut id = [0u8; 16];
    random(&mut id)?;
    Ok(FolderId(id))
}

fn key_check(key: &FolderKey, folder: FolderId, version: u32) -> String {
    let mut hasher = blake3::Hasher::new_derive_key("oak.space crypt v1 key check");
    hasher.update(key.as_ref());
    hasher.update(&folder.0);
    hasher.update(&version.to_be_bytes());
    hasher.finalize().to_hex().to_string()
}

fn recipient(holder: &Holder) -> Result<Box<dyn age::Recipient + Send>> {
    let invalid = || OakError::EncryptedPath(format!("{} has no usable key", holder.name));
    match &holder.key {
        // The key list has checked the device's signature over it.
        HolderKey::Device { pq: Some(pq), .. } => Ok(Box::new(
            age::pq::Recipient::from_str(pq).map_err(|_| invalid())?,
        )),
        HolderKey::Device { x25519, .. } => {
            let text = crate::crypt::keylist::decode32(x25519)
                .and_then(|key| recipient_string(&key))
                .ok_or_else(invalid)?;
            #[allow(deprecated)]
            let recipient = age::x25519::Recipient::from_str(&text).map_err(|_| invalid())?;
            Ok(Box::new(recipient))
        }
        HolderKey::Recipient { recipient } => super::identity::recipient(recipient),
    }
}

/// Whether a holder's key is one folder keys can be wrapped to.
pub fn check_recipient(holder: &Holder) -> Result<()> {
    recipient(holder).map(drop)
}

fn wrap(key: &FolderKey, version: u32, holder: &Holder) -> Result<Wrap> {
    let failed =
        |e: &dyn std::fmt::Display| OakError::EncryptedPath(format!("could not wrap a key: {e}"));
    let recipient = recipient(holder)?;
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&*recipient as &dyn age::Recipient))
            .map_err(|e| failed(&e))?;
    let mut data = Vec::new();
    let mut writer = encryptor.wrap_output(&mut data).map_err(|e| failed(&e))?;
    writer.write_all(key.as_ref()).map_err(|e| failed(&e))?;
    writer.finish().map_err(|e| failed(&e))?;
    Ok(Wrap {
        to: holder.id.clone(),
        version,
        kind: match &holder.key {
            HolderKey::Device { pq: Some(_), .. } => DEVICE_WRAP_TYPE.to_string(),
            HolderKey::Device { .. } => CLASSIC_DEVICE_WRAP_TYPE.to_string(),
            HolderKey::Recipient { recipient } => recipient_kind(recipient).to_string(),
        },
        data: data_encoding::BASE64.encode(&data),
    })
}

/// What an age recipient is, for [`Wrap::kind`].
fn recipient_kind(recipient: &str) -> &str {
    if recipient.starts_with("ssh-") {
        return "ssh";
    }
    if recipient.starts_with("age1pq1") {
        return DEVICE_WRAP_TYPE;
    }
    // `age1...` is X25519; `age1<plugin>1...` names its type.
    match recipient
        .strip_prefix("age1")
        .and_then(|r| r.rsplit_once('1'))
    {
        Some((kind, _)) if !kind.is_empty() => kind,
        _ => "x25519",
    }
}

/// Unwrap one key version with a holder's age identities.
pub fn unwrap(
    list: &KeyList,
    holder: &str,
    version: u32,
    identities: &[&dyn age::Identity],
) -> Result<FolderKey> {
    let failed = || {
        OakError::EncryptedPath(format!(
            "the copy of the key for {} could not be opened",
            list.path
        ))
    };
    let data = list
        .wraps
        .get(&(holder.to_string(), version))
        .and_then(|data| data_encoding::BASE64.decode(data.as_bytes()).ok())
        .ok_or_else(failed)?;
    let decryptor = age::Decryptor::new(&data[..]).map_err(|_| failed())?;
    let mut reader = decryptor
        .decrypt(identities.iter().copied())
        .map_err(|_| failed())?;
    let mut bytes = Zeroizing::new(Vec::new());
    reader.read_to_end(&mut bytes).map_err(|_| failed())?;
    let key: FolderKey = Zeroizing::new(bytes.as_slice().try_into().map_err(|_| failed())?);
    if list.checks.get(&version) != Some(&key_check(&key, list.folder, version)) {
        return Err(failed());
    }
    Ok(key)
}

/// Every version of a path's key, as `device` holds it. `None` when the list
/// doesn't name the device.
pub fn unlock(list: &KeyList, device: &DeviceIdentity) -> Result<Option<BTreeMap<u32, FolderKey>>> {
    let id = device.fingerprint();
    if !list.holders.contains_key(&id) {
        return Ok(None);
    }
    (1..=list.key_version)
        .map(|version| {
            let key = unwrap(list, &id, version, &device.age_identities())?;
            Ok((version, key))
        })
        .collect::<Result<_>>()
        .map(Some)
}

/// [`unlock`] with the first of `files` the list names.
pub fn unlock_with(list: &KeyList, files: &[KeyFile]) -> Result<Option<BTreeMap<u32, FolderKey>>> {
    for file in files {
        let id = file.id();
        if !list.holders.contains_key(&id) {
            continue;
        }
        let identities = file.identities()?;
        let identities: Vec<&dyn age::Identity> = identities.iter().map(|i| &**i).collect();
        return (1..=list.key_version)
            .map(|version| Ok((version, unwrap(list, &id, version, &identities)?)))
            .collect::<Result<_>>()
            .map(Some);
    }
    Ok(None)
}

fn entry(device: &DeviceIdentity, body: EntryBody) -> Result<SignedEntry> {
    Ok(device.sign_entry(serde_json::to_string(&body)?))
}

fn body_after(list: &KeyList, device: &DeviceIdentity, op: Op) -> EntryBody {
    EntryBody {
        version: VERSION,
        path: list.path.clone(),
        folder: list.folder.to_hex(),
        seq: list.seq + 1,
        prev: Some(list.head.clone()),
        op,
        by: device.fingerprint(),
        at: now(),
        add: Vec::new(),
        remove: Vec::new(),
        new_key: None,
        wraps: Vec::new(),
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Make a path's folder key and the first entry of its list, held by
/// `device`.
pub fn create(
    path: &str,
    device: &DeviceIdentity,
    user: Option<&str>,
) -> Result<(FolderId, SignedEntry)> {
    let folder = new_folder_id()?;
    let key = new_folder_key()?;
    let holder = device.public().holder(user);
    let body = EntryBody {
        version: VERSION,
        path: path.to_string(),
        folder: folder.to_hex(),
        seq: 0,
        prev: None,
        op: Op::Create,
        by: holder.id.clone(),
        at: now(),
        new_key: Some(NewKey {
            version: 1,
            check: key_check(&key, folder, 1),
        }),
        wraps: vec![wrap(&key, 1, &holder)?],
        add: vec![holder],
        remove: Vec::new(),
    };
    Ok((folder, entry(device, body)?))
}

/// Wrap every key version for new holders.
pub fn grant(
    list: &KeyList,
    device: &DeviceIdentity,
    keys: &BTreeMap<u32, FolderKey>,
    add: Vec<Holder>,
) -> Result<SignedEntry> {
    let mut body = body_after(list, device, Op::Grant);
    for holder in &add {
        for (version, key) in keys {
            body.wraps.push(wrap(key, *version, holder)?);
        }
    }
    body.add = add;
    entry(device, body)
}

/// Make a new key version, removing the holders in `remove` first (a plain
/// rotation when it is empty).
///
/// `newer` are holders' newer keys: devices in the list that have since got a
/// post-quantum key, as their own device records say (with the device's
/// signature, which the list checks). The new version is wrapped to those
/// keys and the list records them. Anything else in it is ignored.
pub fn rotate(
    list: &KeyList,
    device: &DeviceIdentity,
    remove: Vec<String>,
    newer: &[Holder],
) -> Result<SignedEntry> {
    let op = if remove.is_empty() {
        Op::Rotate
    } else {
        Op::Revoke
    };
    let mut body = body_after(list, device, op);
    let version = list.key_version + 1;
    let key = new_folder_key()?;
    for holder in list.holders.values() {
        if remove.contains(&holder.id) {
            continue;
        }
        let update = (holder.pq().is_none())
            .then(|| newer.iter().find(|h| h.id == holder.id && h.pq().is_some()))
            .flatten();
        match update {
            Some(update) => {
                body.wraps.push(wrap(&key, version, update)?);
                body.add.push(update.clone());
            }
            None => body.wraps.push(wrap(&key, version, holder)?),
        }
    }
    body.new_key = Some(NewKey {
        version,
        check: key_check(&key, list.folder, version),
    });
    body.remove = remove;
    entry(device, body)
}

/// What a file's contents are encrypted with: whole, or by chunk when large.
struct FileKeys {
    whole: ContentKey,
    chunks: ChunkKeys,
}

impl FileKeys {
    fn seal(&self, content: &[u8]) -> Result<Vec<u8>> {
        if content.len() >= CHUNKED_MIN {
            self.chunks.seal(content)
        } else {
            self.whole.seal(content)
        }
    }

    fn open(&self, header: &BlobHeader, blob: &[u8]) -> Result<Vec<u8>> {
        match header.format {
            BLOB_FORMAT_V2 => self.chunks.open(blob),
            _ => self.whole.open(blob),
        }
    }
}

/// The keys of one encrypted path, ready to use.
struct Unlocked {
    names: NameKey,
    files: BTreeMap<u32, FileKeys>,
    notes: BTreeMap<u32, ContentKey>,
}

struct CodecPath {
    state: PathState,
    folder: FolderId,
    keys: Option<Unlocked>,
}

/// The codec of a checkout: its encrypted paths, with the keys this machine
/// holds.
pub struct Keyring {
    /// Deepest first.
    paths: Vec<CodecPath>,
}

impl Keyring {
    /// Verify each path's key list and unlock the ones `device`, or a key in
    /// `files`, opens.
    pub fn open(
        state: &EncryptedPaths,
        device: Option<&DeviceIdentity>,
        files: &[KeyFile],
    ) -> Result<Keyring> {
        let mut paths = Vec::new();
        for path in &state.paths {
            let list = KeyList::verify(&path.key_list)?;
            if list.path != path.path || list.folder.to_hex() != path.folder_id {
                return Err(OakError::EncryptedPath(format!(
                    "the key list for {} is for another encrypted path",
                    path.path
                )));
            }
            let keys = match device {
                Some(device) => unlock(&list, device)?,
                None => None,
            };
            let keys = match keys {
                Some(keys) => Some(keys),
                None => unlock_with(&list, files)?,
            };
            paths.push(CodecPath {
                state: PathState {
                    path: path.path.clone(),
                    folder_id: path.folder_id.clone(),
                    unlocked: keys.is_some(),
                    key_version: list.key_version,
                    key_holders: list.people(),
                    owner_group: path.owner_group.clone(),
                },
                folder: list.folder,
                keys: keys.map(|keys| {
                    let content = |purpose| -> BTreeMap<u32, ContentKey> {
                        keys.iter()
                            .map(|(version, key)| {
                                (
                                    *version,
                                    ContentKey::derive(key, list.folder, *version, purpose),
                                )
                            })
                            .collect()
                    };
                    Unlocked {
                        names: NameKey::derive(&keys[&1], list.folder),
                        files: content(Purpose::File)
                            .into_iter()
                            .map(|(version, whole)| {
                                let chunks =
                                    ChunkKeys::derive(&keys[&version], list.folder, version);
                                (version, FileKeys { whole, chunks })
                            })
                            .collect(),
                        notes: content(Purpose::Note),
                    }
                }),
            });
        }
        paths.sort_by(|a, b| b.state.path.len().cmp(&a.state.path.len()));
        Ok(Keyring { paths })
    }

    fn find(&self, path: &str) -> Option<&CodecPath> {
        self.paths.iter().find(|p| covers(&p.state.path, path))
    }

    /// Encrypt `text` as the note of the encrypted path at `path`.
    pub fn seal_note(&self, path: &str, text: &str) -> Result<SealedNote> {
        let covering = self
            .paths
            .iter()
            .find(|p| p.state.path == path)
            .ok_or_else(|| OakError::InvalidArgument(format!("{path} is not encrypted")))?;
        let keys = covering
            .keys
            .as_ref()
            .ok_or_else(|| locked(&covering.state.path))?;
        Ok(SealedNote(
            keys.notes[&covering.state.key_version].seal(text.as_bytes())?,
        ))
    }

    /// The path a note belongs to and, when its key is held, its text.
    pub fn open_note(&self, note: &SealedNote) -> Result<(Option<String>, Option<String>)> {
        let Some(header) = note.header() else {
            return Ok((None, None));
        };
        let Some(path) = self.paths.iter().find(|p| p.folder == header.folder) else {
            return Ok((None, None));
        };
        let name = Some(path.state.path.clone());
        let Some(key) = path
            .keys
            .as_ref()
            .and_then(|keys| keys.notes.get(&header.key_version))
        else {
            return Ok((name, None));
        };
        let text =
            String::from_utf8(key.open(&note.0)?).map_err(|_| tampered("an encrypted note"))?;
        Ok((name, Some(text)))
    }
}

fn locked(path: &str) -> OakError {
    OakError::EncryptedPathLocked {
        path: path.to_string(),
    }
}

impl WorktreeCodec for Keyring {
    fn paths(&self) -> Vec<PathState> {
        let mut paths: Vec<PathState> = self.paths.iter().map(|p| p.state.clone()).collect();
        paths.sort_by(|a, b| a.path.cmp(&b.path));
        paths
    }

    fn covering(&self, path: &str) -> Option<PathState> {
        self.find(path).map(|p| p.state.clone())
    }

    fn encode_path<'a>(&self, path: &'a str) -> Result<Cow<'a, str>> {
        let Some(covering) = self.find(path) else {
            return Ok(Cow::Borrowed(path));
        };
        let base = &covering.state.path;
        if path.len() == base.len() {
            return Ok(Cow::Borrowed(path));
        }
        let relative = path[base.len()..].trim_start_matches('/');
        match &covering.keys {
            Some(keys) => Ok(Cow::Owned(format!(
                "{base}/{}",
                keys.names.encrypt_path(relative)?
            ))),
            // Already in repository form: entries of a path we can't read are
            // carried as they are.
            None if relative.split('/').all(super::is_encrypted_name) => Ok(Cow::Borrowed(path)),
            None => Err(locked(base)),
        }
    }

    fn decode_path<'a>(&self, path: &'a str) -> Cow<'a, str> {
        let Some(covering) = self.find(path) else {
            return Cow::Borrowed(path);
        };
        let base = &covering.state.path;
        let (Some(keys), true) = (&covering.keys, path.len() > base.len()) else {
            return Cow::Borrowed(path);
        };
        let relative = path[base.len()..].trim_start_matches('/');
        Cow::Owned(format!("{base}/{}", keys.names.decrypt_path(relative)))
    }

    fn seal(
        &self,
        path: &str,
        content: &[u8],
        key_version: Option<u32>,
    ) -> Result<Option<Vec<u8>>> {
        let Some(covering) = self.find(path) else {
            return Ok(None);
        };
        let keys = covering
            .keys
            .as_ref()
            .ok_or_else(|| locked(&covering.state.path))?;
        let version = key_version.unwrap_or(covering.state.key_version);
        let key = keys
            .files
            .get(&version)
            .ok_or_else(|| locked(&covering.state.path))?;
        key.seal(content).map(Some)
    }

    fn key_versions(&self, path: &str) -> Vec<u32> {
        self.find(path)
            .and_then(|p| p.keys.as_ref())
            .map(|keys| keys.files.keys().rev().copied().collect())
            .unwrap_or_default()
    }

    fn open(&self, blob: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(header) = BlobHeader::parse(blob) else {
            if super::is_encrypted_blob(blob) {
                return Err(OakError::EncryptedPath(
                    "an encrypted file is in a format this oak doesn't know: upgrade oak".into(),
                ));
            }
            return Ok(None);
        };
        let Some(path) = self.paths.iter().find(|p| p.folder == header.folder) else {
            return Ok(None);
        };
        let Some(keys) = &path.keys else {
            return Err(locked(&path.state.path));
        };
        match keys.files.get(&header.key_version) {
            Some(key) => key.open(&header, blob).map(Some),
            None => Err(tampered("an encrypted file")),
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
#[allow(deprecated)] // the tests make classical keys on purpose
mod tests {
    use super::super::EncryptedPath;
    use super::*;

    /// An unencrypted OpenSSH Ed25519 key: the private file, the public line.
    fn ssh_key() -> (String, String) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&new_folder_key().unwrap());
        let public = signing.verifying_key().to_bytes();
        fn put(out: &mut Vec<u8>, bytes: &[u8]) {
            out.extend((bytes.len() as u32).to_be_bytes());
            out.extend(bytes);
        }
        let mut blob = Vec::new();
        put(&mut blob, b"ssh-ed25519");
        put(&mut blob, &public);
        let mut private = vec![1, 2, 3, 4, 1, 2, 3, 4];
        put(&mut private, b"ssh-ed25519");
        put(&mut private, &public);
        put(&mut private, &[signing.to_bytes(), public].concat());
        put(&mut private, b"test");
        for pad in 1.. {
            if private.len().is_multiple_of(8) {
                break;
            }
            private.push(pad);
        }
        let mut key = b"openssh-key-v1 ".to_vec();
        for part in [&b"none"[..], b"none", b""] {
            put(&mut key, part);
        }
        key.extend(1u32.to_be_bytes());
        put(&mut key, &blob);
        put(&mut key, &private);
        let encoded = data_encoding::BASE64.encode(&key);
        let wrapped: Vec<&str> = (0..encoded.len())
            .step_by(70)
            .map(|at| &encoded[at..encoded.len().min(at + 70)])
            .collect();
        let label = "OPENSSH PRIVATE KEY";
        (
            format!(
                "-----BEGIN {label}-----
{}
-----END {label}-----
",
                wrapped.join(
                    "
"
                )
            ),
            format!(
                "ssh-ed25519 {} test
",
                data_encoding::BASE64.encode(&blob)
            ),
        )
    }

    fn device(name: &str) -> DeviceIdentity {
        DeviceIdentity::generate(name).unwrap()
    }

    fn state(path: &str, folder: FolderId, list: &[SignedEntry]) -> EncryptedPaths {
        EncryptedPaths {
            paths: vec![EncryptedPath {
                path: path.into(),
                folder_id: folder.to_hex(),
                owner_group: None,
                key_list: list.to_vec(),
            }],
        }
    }

    #[test]
    fn codec_round_trip() {
        let a = device("a");
        let (folder, first) = create("secrets", &a, Some("alice")).unwrap();
        let ring = Keyring::open(&state("secrets", folder, &[first]), Some(&a), &[]).unwrap();
        let path = "secrets/prod/db.env";
        let raw = ring.encode_path(path).unwrap().into_owned();
        assert!(raw.starts_with("secrets/") && raw != path);
        assert_eq!(ring.decode_path(&raw), path);
        assert_eq!(ring.encode_path(&raw).unwrap(), raw);
        assert_eq!(ring.encode_path("src/main.rs").unwrap(), "src/main.rs");
        assert_eq!(ring.encode_path("secrets2/x").unwrap(), "secrets2/x");
        assert_eq!(ring.encode_path("secrets").unwrap(), "secrets");
        let blob = ring.seal(path, b"hi", None).unwrap().unwrap();
        assert_eq!(ring.open(&blob).unwrap().unwrap(), b"hi");
        assert!(ring.seal("src/main.rs", b"hi", None).unwrap().is_none());
        assert!(ring.open(b"plain").unwrap().is_none());
        // A single encrypted file keeps its name.
        assert!(ring.covering("secrets").is_some());
        let note = ring.seal_note("secrets", "rotated the password").unwrap();
        assert_eq!(
            ring.open_note(&note).unwrap(),
            (Some("secrets".into()), Some("rotated the password".into()))
        );
    }

    #[test]
    fn locked_without_the_key() {
        let a = device("a");
        let b = device("b");
        let (folder, first) = create("secrets", &a, None).unwrap();
        let state = state("secrets", folder, &[first]);
        for other in [Some(&b), None] {
            let ring = Keyring::open(&state, other, &[]).unwrap();
            assert!(!ring.paths()[0].unlocked);
            assert!(matches!(
                ring.encode_path("secrets/a"),
                Err(OakError::EncryptedPathLocked { .. })
            ));
            assert!(ring.seal("secrets/a", b"x", None).is_err());
        }
    }

    #[test]
    fn grant_revoke_rotate() {
        let a = device("a");
        let b = device("b");
        let (folder, first) = create("s", &a, Some("alice")).unwrap();
        let mut list = vec![first];
        let v = KeyList::verify(&list).unwrap();
        assert_eq!(v.people(), 1);
        let keys = unlock(&v, &a).unwrap().unwrap();
        list.push(grant(&v, &a, &keys, vec![b.public().holder(Some("bob"))]).unwrap());
        let v = KeyList::verify(&list).unwrap();
        assert_eq!(v.people(), 2);
        let ring_a = Keyring::open(&state("s", folder, &list), Some(&a), &[]).unwrap();
        let ring_b = Keyring::open(&state("s", folder, &list), Some(&b), &[]).unwrap();
        let old = ring_a.seal("s/x", b"1", None).unwrap().unwrap();
        assert_eq!(ring_b.open(&old).unwrap().unwrap(), b"1");

        list.push(rotate(&v, &a, vec![b.fingerprint()], &[]).unwrap());
        let v = KeyList::verify(&list).unwrap();
        assert_eq!((v.key_version, v.people()), (2, 1));
        let after = Keyring::open(&state("s", folder, &list), Some(&a), &[]).unwrap();
        // Old contents and names stay readable; new ones use the new version.
        assert_eq!(after.open(&old).unwrap().unwrap(), b"1");
        assert_eq!(
            after.encode_path("s/x").unwrap(),
            ring_a.encode_path("s/x").unwrap()
        );
        assert_eq!(after.seal("s/x", b"1", Some(1)).unwrap().unwrap(), old);
        let new = after.seal("s/x", b"1", None).unwrap().unwrap();
        assert_ne!(new, old);
        assert!(ring_b.open(&new).is_err());
        assert!(
            !Keyring::open(&state("s", folder, &list), Some(&b), &[])
                .unwrap()
                .paths()[0]
                .unlocked
        );

        list.push(rotate(&v, &a, vec![], &[]).unwrap());
        assert_eq!(KeyList::verify(&list).unwrap().key_version, 3);
    }

    /// A device made before post-quantum keys is wrapped to with X25519
    /// until it has one; the next new key version moves it to the hybrid
    /// key, and every version stays readable.
    #[test]
    fn older_devices_move_to_post_quantum_wraps_on_rotate() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("b");
        DeviceIdentity::generate("b").unwrap().save(&dir).unwrap();
        std::fs::remove_file(dir.join("pq.key")).unwrap();
        let old_b = DeviceIdentity::load(&dir).unwrap().unwrap();
        assert!(!old_b.has_pq());

        let a = device("a");
        let (folder, first) = create("s", &a, Some("alice")).unwrap();
        let kinds = |entry: &SignedEntry| -> Vec<(String, String)> {
            entry
                .parse()
                .unwrap()
                .wraps
                .into_iter()
                .map(|w| (w.to, w.kind))
                .collect()
        };
        assert_eq!(
            kinds(&first),
            vec![(a.fingerprint(), DEVICE_WRAP_TYPE.to_string())]
        );
        let mut list = vec![first];
        let v = KeyList::verify(&list).unwrap();
        let keys = unlock(&v, &a).unwrap().unwrap();
        let granted = grant(&v, &a, &keys, vec![old_b.public().holder(Some("bob"))]).unwrap();
        assert_eq!(
            kinds(&granted),
            vec![(old_b.fingerprint(), CLASSIC_DEVICE_WRAP_TYPE.to_string())]
        );
        list.push(granted);
        let v = KeyList::verify(&list).unwrap();
        let ring = Keyring::open(&state("s", folder, &list), Some(&a), &[]).unwrap();
        let old = ring.seal("s/x", b"1", None).unwrap().unwrap();

        let b = old_b.add_pq(&dir).unwrap();
        let newer = b.public().holder(Some("bob"));
        // A rotation that ignores the newer key leaves bob on X25519.
        assert!(rotate(&v, &a, vec![], &[])
            .unwrap()
            .parse()
            .unwrap()
            .add
            .is_empty());
        let rotated = rotate(&v, &a, vec![], std::slice::from_ref(&newer)).unwrap();
        let mut wraps = kinds(&rotated);
        wraps.sort();
        let mut expected = vec![
            (a.fingerprint(), DEVICE_WRAP_TYPE.to_string()),
            (b.fingerprint(), DEVICE_WRAP_TYPE.to_string()),
        ];
        expected.sort();
        assert_eq!(wraps, expected);
        list.push(rotated);
        let v = KeyList::verify(&list).unwrap();
        assert_eq!(v.holders[&b.fingerprint()].pq(), newer.pq());
        assert_eq!(unlock(&v, &b).unwrap().unwrap().len(), 2);
        let ring_b = Keyring::open(&state("s", folder, &list), Some(&b), &[]).unwrap();
        assert_eq!(ring_b.open(&old).unwrap().unwrap(), b"1");
        let new = ring_b.seal("s/x", b"2", None).unwrap().unwrap();
        let ring_a = Keyring::open(&state("s", folder, &list), Some(&a), &[]).unwrap();
        assert_eq!(ring_a.open(&new).unwrap().unwrap(), b"2");
    }

    /// A post-quantum key the device didn't sign is refused, so a server
    /// can't slip its own key in to be wrapped to.
    #[test]
    fn a_post_quantum_key_needs_the_devices_signature() {
        let a = device("a");
        let b = device("b");
        let mallory = device("m");
        let (_, first) = create("s", &a, None).unwrap();
        let mut list = vec![first];
        let v = KeyList::verify(&list).unwrap();
        let keys = unlock(&v, &a).unwrap().unwrap();
        let swapped = b.public().holder(None).with_pq(
            mallory.public().pq.as_deref().unwrap(),
            b.public().pq_signature.as_deref().unwrap(),
        );
        list.push(grant(&v, &a, &keys, vec![swapped]).unwrap());
        assert!(KeyList::verify(&list).is_err());
    }

    #[test]
    fn large_files_are_chunked_and_unknown_formats_refused() {
        let a = device("a");
        let (folder, first) = create("s", &a, None).unwrap();
        let ring = Keyring::open(&state("s", folder, &[first]), Some(&a), &[]).unwrap();
        let mut large = vec![0u8; CHUNKED_MIN];
        blake3::Hasher::new().finalize_xof().fill(&mut large);
        let format = |content: &[u8]| {
            let blob = ring.seal("s/x", content, None).unwrap().unwrap();
            assert_eq!(ring.open(&blob).unwrap().unwrap(), content);
            BlobHeader::parse(&blob).unwrap().format
        };
        assert_eq!(format(&large), BLOB_FORMAT_V2);
        assert_eq!(format(&large[1..]), super::super::BLOB_FORMAT_V1);
        let mut later = ring.seal("s/x", b"x", None).unwrap().unwrap();
        later[8] = 9;
        assert!(ring
            .open(&later)
            .unwrap_err()
            .to_string()
            .contains("upgrade"));
    }

    #[test]
    fn an_ssh_key_or_an_age_key_reads() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("id_ed25519");
        let (private, public) = ssh_key();
        std::fs::write(&ssh, private).unwrap();
        std::fs::write(dir.path().join("id_ed25519.pub"), public).unwrap();
        let plain = dir.path().join("age.key");
        let identity = age::x25519::Identity::generate();
        std::fs::write(
            &plain,
            format!(
                "# created by a test\n{}\n",
                age::secrecy::ExposeSecret::expose_secret(&identity.to_string())
            ),
        )
        .unwrap();
        let files = [KeyFile::open(&ssh).unwrap(), KeyFile::open(&plain).unwrap()];
        assert_eq!(files[0].recipient.split(' ').count(), 2);

        let a = device("a");
        let (folder, first) = create("s", &a, None).unwrap();
        let v = KeyList::verify(std::slice::from_ref(&first)).unwrap();
        let keys = unlock(&v, &a).unwrap().unwrap();
        for file in &files {
            let holder = Holder::recipient(&format!("{} a comment", file.recipient), "laptop");
            let holder = match file.recipient.starts_with("ssh-") {
                true => holder,
                false => Holder::recipient(&file.recipient, "laptop"),
            };
            assert_eq!(holder.id, file.id());
            let grant = grant(&v, &a, &keys, vec![holder]).unwrap();
            let list = [first.clone(), grant];
            let state = state("s", folder, &list);
            let ring = Keyring::open(&state, None, std::slice::from_ref(file)).unwrap();
            assert!(ring.paths()[0].unlocked, "{}", file.recipient);
            assert!(!Keyring::open(&state, None, &[]).unwrap().paths()[0].unlocked);
            let other: Vec<KeyFile> = files.iter().filter(|f| *f != file).cloned().collect();
            assert!(!Keyring::open(&state, None, &other).unwrap().paths()[0].unlocked);
        }
        assert!(check_recipient(&Holder::recipient("age1nonsense", "x")).is_err());
    }

    #[test]
    fn a_list_that_was_changed_is_refused() {
        let a = device("a");
        let b = device("b");
        let (_, first) = create("s", &a, None).unwrap();
        let v = KeyList::verify(std::slice::from_ref(&first)).unwrap();
        let keys = unlock(&v, &a).unwrap().unwrap();
        let granted = grant(&v, &a, &keys, vec![b.public().holder(None)]).unwrap();
        let rotated = rotate(&v, &a, vec![], &[]).unwrap();

        // Reordered, forked, truncated at the start, duplicated.
        assert!(KeyList::verify(&[granted.clone(), first.clone()]).is_err());
        assert!(KeyList::verify(&[first.clone(), granted.clone(), rotated]).is_err());
        assert!(KeyList::verify(std::slice::from_ref(&granted)).is_err());
        assert!(KeyList::verify(&[first.clone(), first.clone()]).is_err());
        assert!(KeyList::verify(&[]).is_err());
        // A body that isn't the one signed.
        let mut edited = granted.clone();
        edited.body = edited.body.replace("\"grant\"", "\"rotate\"");
        assert!(KeyList::verify(&[first.clone(), edited]).is_err());
        // An entry by someone who doesn't hold the key.
        let outsider = device("m");
        let forged = {
            let mut body = granted.parse().unwrap();
            body.by = outsider.fingerprint();
            body.add = vec![outsider.public().holder(None)];
            outsider.sign_entry(serde_json::to_string(&body).unwrap())
        };
        assert!(KeyList::verify(&[first.clone(), forged]).is_err());
        // A holder whose id isn't its keys'.
        let swapped = {
            let mut body = granted.parse().unwrap();
            body.add[0].id = outsider.fingerprint();
            a.sign_entry(serde_json::to_string(&body).unwrap())
        };
        assert!(KeyList::verify(&[first.clone(), swapped]).is_err());
        // A grant that doesn't wrap the key.
        let empty = {
            let mut body = granted.parse().unwrap();
            body.wraps.clear();
            a.sign_entry(serde_json::to_string(&body).unwrap())
        };
        assert!(KeyList::verify(&[first, empty]).is_err());
    }

    #[test]
    fn entries_with_a_bad_signature_or_format_are_refused() {
        let a = device("a");
        let (_, first) = create("s", &a, None).unwrap();
        let b = device("b");
        let v = KeyList::verify(std::slice::from_ref(&first)).unwrap();
        let keys = unlock(&v, &a).unwrap().unwrap();
        let granted = grant(&v, &a, &keys, vec![b.public().holder(None)]).unwrap();
        let ok = [first.clone(), granted.clone()];
        assert!(KeyList::verify(&ok).is_ok());

        // Another device's signature over the same body, a flipped
        // signature, a non-hex one, a short one and an empty one.
        let by_other = SignedEntry {
            body: granted.body.clone(),
            signature: b.sign_entry(granted.body.clone()).signature,
        };
        let mut flipped = granted.clone();
        let last = flipped.signature.pop().unwrap();
        flipped.signature.push(if last == '0' { '1' } else { '0' });
        for signature in [
            by_other.signature,
            flipped.signature,
            "zz".repeat(64),
            granted.signature[..64].to_string(),
            String::new(),
        ] {
            let bad = SignedEntry {
                body: granted.body.clone(),
                signature,
            };
            assert!(KeyList::verify(&[first.clone(), bad]).is_err());
        }

        // Signed correctly, but written by a newer format.
        let newer = a.sign_entry(granted.body.replacen("\"version\":1", "\"version\":2", 1));
        assert_ne!(newer.body, granted.body);
        let err = KeyList::verify(&[first.clone(), newer]).unwrap_err();
        assert!(err.to_string().contains("newer format"), "{err}");

        // Not JSON, and too large to even parse.
        assert!(KeyList::verify(&[first.clone(), a.sign_entry("not json".into())]).is_err());
        let huge = a.sign_entry(" ".repeat(crate::crypt::keylist::MAX_BODY_BYTES + 1));
        assert!(huge.parse().is_err());
    }

    #[test]
    fn a_list_longer_than_the_limit_is_refused_before_it_is_checked() {
        let a = device("a");
        let (_, first) = create("s", &a, None).unwrap();
        let entries = vec![first; crate::crypt::keylist::MAX_ENTRIES + 1];
        let err = KeyList::verify(&entries).unwrap_err();
        assert!(err.to_string().contains("too long"), "{err}");
    }

    #[test]
    fn damaged_or_foreign_blobs_are_refused_not_returned() {
        let a = device("a");
        let (folder, first) = create("s", &a, None).unwrap();
        let ring = Keyring::open(&state("s", folder, &[first]), Some(&a), &[]).unwrap();
        // A second folder with its own key, same device.
        let (other_folder, other_first) = create("s", &a, None).unwrap();
        let other =
            Keyring::open(&state("s", other_folder, &[other_first]), Some(&a), &[]).unwrap();

        let mut large = vec![0u8; CHUNKED_MIN];
        blake3::Hasher::new().finalize_xof().fill(&mut large);
        for content in [&b"small secret"[..], &large[..]] {
            let blob = ring.seal("s/x", content, None).unwrap().unwrap();
            // Every shorter prefix is refused (it never panics or yields data).
            let step = (blob.len() / 64).max(1);
            for len in (0..blob.len()).step_by(step).chain([blob.len() - 1]) {
                let cut = &blob[..len];
                assert!(!matches!(ring.open(cut), Ok(Some(_))), "prefix {len}");
            }
            // A flipped byte in the middle and at the end.
            for at in [blob.len() / 2, blob.len() - 1] {
                let mut bad = blob.clone();
                bad[at] ^= 1;
                assert!(!matches!(ring.open(&bad), Ok(Some(_))), "flip {at}");
            }
            // Sealed under another folder's key.
            assert!(!matches!(other.open(&blob), Ok(Some(_))));
        }
    }
}
