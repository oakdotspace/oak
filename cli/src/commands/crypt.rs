//! `oak crypt`: encrypted paths. Their files and names are encrypted on this
//! machine, so the server never sees either. How it works is in
//! `oak_core::crypt`; this is the commands.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use oak_core::crypt::device::DeviceIdentity;
use oak_core::crypt::keylist::{display_fingerprint, Holder, HolderKey, KeyList, SignedEntry};
use oak_core::crypt::keyring;
use oak_core::{OakError, Repository, Result, SqliteRepository};
use serde::Serialize;

use super::access::RepoTarget;
use super::device::{self, Account};
use crate::crypt_state::{self, EncryptedPathJson, Listed, Recovery, Stale, Waiting};
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

fn open(cwd: &Path) -> Result<(crate::resolve::RepoContext, SqliteRepository)> {
    let ctx = crate::resolve::resolve(cwd)?;
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    Ok((ctx, repo))
}

fn target(repo: &dyn Repository) -> Result<RepoTarget> {
    RepoTarget::of_checkout(repo).ok_or(OakError::RemoteNotConfigured)
}

/// The repo path a PATH argument names: repo-relative, or relative to the
/// current directory inside the checkout.
fn repo_path(ctx: &crate::resolve::RepoContext, cwd: &Path, arg: &str) -> Result<String> {
    let cleaned = arg.replace('\\', "/");
    let joined = cwd.join(&cleaned);
    let relative = joined
        .strip_prefix(&ctx.work_tree)
        .ok()
        .and_then(|p| p.to_str())
        .map(|p| p.replace('\\', "/"))
        .unwrap_or(cleaned);
    let path = relative
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/");
    oak_core::validate_tree_path(&path)?;
    Ok(path)
}

#[derive(Serialize)]
struct AddJson {
    schema_version: u32,
    path: String,
    owner_group: String,
    folder_id: String,
    key_holders: usize,
    warnings: Vec<String>,
    recommended_next_commands: Vec<String>,
}

/// `oak crypt add PATH --owner GROUP`.
pub async fn add(
    cwd: &Path,
    path: &str,
    owner: &str,
    readers: Vec<String>,
    recovery: Option<&str>,
    json: bool,
) -> Result<()> {
    if json {
        output::route_narration_to_stderr();
    }
    let (ctx, repo) = open(cwd)?;
    let target = target(&repo)?;
    let path = repo_path(&ctx, cwd, path)?;
    let account = Account::of(&target)?;
    let username = account.devices().await?.username;
    let (device, _) = device::ensure_registered(&account).await?;
    let (folder, entry) = keyring::create(&path, &device, Some(&username))?;

    let mut body = serde_json::json!({
        "path": path,
        "owner_group": owner,
        "encrypted": entry,
    });
    let mut warnings = Vec::new();
    if !readers.is_empty() {
        warnings.push(format!(
            "{} can be given the encrypted files of {path} too. The default is its owner group \
             only",
            readers.join(", ")
        ));
        body["readers"] = serde_json::json!(readers);
    }
    let response = target
        .request(
            reqwest::Method::POST,
            target.url("boundaries"),
            REQUEST_TIMEOUT,
        )
        .json(&body)
        .send()
        .await
        .map_err(|e| OakError::Http(format!("adding {path}: {e}")))?;
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    let listed = crypt_state::fetch_listed(&target).await?;
    crypt_state::check_created(&listed, &path, &folder.to_hex(), &entry)?;
    crypt_state::store(&repo, listed.iter().map(|l| l.path.clone()).collect())?;
    let offered = listed
        .iter()
        .find(|l| l.path.path == path)
        .and_then(|l| l.missing_recovery.clone());
    let mut holders = 1;
    if let Some(key) = offered {
        let holder = recovery_holder(&key)?;
        let give = match recovery {
            Some(fingerprint) => names_fingerprint(fingerprint, &holder.id),
            None => !json && output::can_prompt() && confirm_recovery(&path, &holder)?,
        };
        if give {
            append(&repo, &target, &path, |now| {
                keyring::grant(&now.list, &now.device, &now.keys, vec![holder.clone()]).map(Some)
            })
            .await?;
            holders += 1;
        } else {
            warnings.push(recovery_warning(&path, &holder));
        }
    }
    if holders == 1 {
        warnings.push(single_holder_warning(&path));
    }

    if json {
        return output::print_json(&AddJson {
            schema_version: SCHEMA_VERSION,
            path,
            owner_group: owner.to_string(),
            folder_id: folder.to_hex(),
            key_holders: holders,
            warnings,
            recommended_next_commands: vec!["oak crypt status --json".to_string()],
        });
    }
    output::success(&format!(
        "{path} is encrypted. Files you put there are encrypted when you commit"
    ));
    for warning in &warnings {
        output::warning(warning);
    }
    Ok(())
}

fn single_holder_warning(path: &str) -> String {
    format!(
        "You are the only key holder of {path}. If this key is lost, its files are gone, from \
         every backup too. Grant a second person, or add an offline recovery key"
    )
}

// ---------------------------------------------------------------------------
// Changing a key list

/// One encrypted path as it is now, with this machine's keys to it.
struct Held {
    listed: Listed,
    list: KeyList,
    device: DeviceIdentity,
    keys: BTreeMap<u32, keyring::FolderKey>,
}

/// The encrypted path at or above `path`, from the server.
async fn held(repo: &dyn Repository, target: &RepoTarget, path: &str) -> Result<Held> {
    let listed = crypt_state::fetch_listed(target).await?;
    crypt_state::store(repo, listed.iter().map(|l| l.path.clone()).collect())?;
    let listed = listed
        .into_iter()
        .find(|l| oak_core::crypt::covers(&l.path.path, path))
        .ok_or_else(|| OakError::InvalidArgument(format!("{path} is not an encrypted path")))?;
    let list = KeyList::verify(&listed.path.key_list)?;
    let locked = || OakError::EncryptedPathLocked {
        path: listed.path.path.clone(),
    };
    let Some(device) = crypt_state::device()? else {
        if crypt_state::locked(std::slice::from_ref(&listed.path))?.is_empty() {
            return Err(OakError::InvalidArgument(
                "an SSH or hardware key can read, and can't change a key list: that takes a \
                 device that holds the key"
                    .to_string(),
            ));
        }
        return Err(locked());
    };
    let keys = keyring::unlock(&list, &device)?.ok_or_else(locked)?;
    Ok(Held {
        listed,
        list,
        device,
        keys,
    })
}

/// Send an entry. `false` when someone else changed the list first.
async fn send(target: &RepoTarget, id: i64, entry: &SignedEntry) -> Result<bool> {
    let response = target
        .request(
            reqwest::Method::POST,
            target.url(&format!("encrypted-paths/{id}/entries")),
            REQUEST_TIMEOUT,
        )
        .json(&serde_json::json!({ "entry": entry }))
        .send()
        .await
        .map_err(|e| OakError::Http(format!("changing the key list: {e}")))?;
    if response.status().is_success() {
        return Ok(true);
    }
    let status = response.status();
    let body = response.bytes().await.unwrap_or_default();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    if value["code"] == "key_list_moved" {
        return Ok(false);
    }
    let message = value["error"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!("the server refused the change to the key list (HTTP {status})")
        });
    Err(OakError::Server(message))
}

/// Append what `make` builds to the list of the path at `path`, again when
/// someone else got there first. Returns the path as it was and as it is now.
async fn append(
    repo: &dyn Repository,
    target: &RepoTarget,
    path: &str,
    make: impl Fn(&Held) -> Result<Option<SignedEntry>>,
) -> Result<(Held, Option<Held>)> {
    // A stored device made before post-quantum keys gets one, and the server
    // learns it, so this change (or the next rotation) can wrap to it.
    if !crypt_state::device_from_env()
        && crypt_state::device()?.is_some_and(|device| !device.has_pq())
    {
        device::ensure_registered(&Account::of(target)?).await?;
    }
    for _ in 0..5 {
        let before = held(repo, target, path).await?;
        let Some(entry) = make(&before)? else {
            return Ok((before, None));
        };
        if send(target, before.listed.id, &entry).await? {
            let keeps = before
                .list
                .extended(&entry)?
                .holders
                .contains_key(&before.device.fingerprint());
            let after = if keeps {
                Some(held(repo, target, path).await?)
            } else {
                None
            };
            return Ok((before, after));
        }
    }
    Err(OakError::Server(
        "the key list kept changing; run the command again".to_string(),
    ))
}

fn device_holder(waiting: &Waiting) -> Result<Holder> {
    let bytes = |hex: &str| -> Result<[u8; 32]> {
        oak_core::crypt::keylist::decode32(&hex.to_ascii_lowercase())
            .ok_or_else(|| OakError::Server("invalid device key".to_string()))
    };
    // The id is computed from the keys, so the fingerprint a person checked
    // is of the keys that are granted.
    let holder = Holder::device(
        &bytes(&waiting.ed25519)?,
        &bytes(&waiting.x25519)?,
        Some(&waiting.user),
        &waiting.name,
    );
    if holder.id != waiting.fingerprint {
        return Err(OakError::EncryptedPath(format!(
            "@{}'s device has another fingerprint than the server says",
            waiting.user
        )));
    }
    match (&waiting.pq, &waiting.pq_signature) {
        (Some(pq), Some(signature)) => {
            if !oak_core::crypt::keylist::verify_pq_key(&waiting.ed25519, pq, signature) {
                return Err(OakError::EncryptedPath(format!(
                    "@{}'s device has a post-quantum key it didn't sign",
                    waiting.user
                )));
            }
            Ok(holder.with_pq(pq, signature))
        }
        _ => Ok(holder),
    }
}

#[derive(Debug, Clone, Serialize)]
struct HolderJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    name: String,
    fingerprint: String,
}

impl From<&Holder> for HolderJson {
    fn from(holder: &Holder) -> Self {
        HolderJson {
            user: holder.user.clone(),
            name: holder.name.clone(),
            fingerprint: holder.id.clone(),
        }
    }
}

fn label(holder: &Holder) -> String {
    match &holder.user {
        Some(user) => format!("@{user} ({})", holder.name),
        None => holder.name.clone(),
    }
}

/// Does `text` (as a person types it, dashes or not) name fingerprint `id`?
fn names_fingerprint(text: &str, id: &str) -> bool {
    let plain = text.replace('-', "").to_ascii_lowercase();
    plain.len() >= 8 && id.starts_with(&plain)
}

pub struct GrantOptions {
    pub users: Vec<String>,
    pub fingerprints: Vec<String>,
    pub yes: bool,
    pub recipient: Option<String>,
    pub recovery: bool,
    pub name: String,
}

#[derive(Serialize)]
struct GrantJson {
    schema_version: u32,
    path: String,
    granted: Vec<HolderJson>,
    /// Still waiting: not named, or not confirmed.
    waiting: Vec<Waiting>,
    key_version: u32,
    key_holders: usize,
    recommended_next_commands: Vec<String>,
}

/// `oak crypt grant PATH [@user]`.
pub async fn grant(cwd: &Path, path: &str, options: GrantOptions, json: bool) -> Result<()> {
    if json {
        output::route_narration_to_stderr();
    }
    let (ctx, repo) = open(cwd)?;
    let target = target(&repo)?;
    let path = repo_path(&ctx, cwd, path)?;
    let before = held(&repo, &target, &path).await?;

    let mut add: Vec<Holder> = Vec::new();
    let mut left: Vec<Waiting> = Vec::new();
    if let Some(recipient) = &options.recipient {
        let holder = Holder::recipient(recipient, &options.name);
        keyring::check_recipient(&holder)?;
        add.push(holder);
    } else if options.recovery {
        let Some(key) = &before.listed.missing_recovery else {
            return Err(OakError::InvalidArgument(format!(
                "there is no recovery key to add to {}: the organization has none, or it holds \
                 the key already",
                before.listed.path.path
            )));
        };
        let holder = recovery_holder(key)?;
        let give = if options.fingerprints.is_empty() {
            options.yes
                || !json
                    && output::can_prompt()
                    && confirm_recovery(&before.listed.path.path, &holder)?
        } else {
            options
                .fingerprints
                .iter()
                .any(|f| names_fingerprint(f, &holder.id))
        };
        if !give {
            return Err(OakError::InvalidArgument(recovery_warning(
                &before.listed.path.path,
                &holder,
            )));
        }
        add.push(holder);
    } else {
        for waiting in &before.listed.waiting {
            let named = options.users.is_empty()
                || options.users.iter().any(|u| {
                    u.trim_start_matches('@')
                        .eq_ignore_ascii_case(&waiting.user)
                });
            let checked = options
                .fingerprints
                .iter()
                .any(|f| names_fingerprint(f, &waiting.fingerprint));
            let holder = device_holder(waiting)?;
            let give = if !options.fingerprints.is_empty() {
                named && checked
            } else if !named {
                false
            } else if options.yes {
                true
            } else {
                !json && output::can_prompt() && confirm_grant(&before.listed.path.path, &holder)?
            };
            if give {
                add.push(holder);
            } else {
                left.push(waiting.clone());
            }
        }
    }
    if add.is_empty() {
        let grant = |fingerprint: &str| {
            format!(
                "oak crypt grant {} --fingerprint {fingerprint}",
                output::shell_quote(&before.listed.path.path)
            )
        };
        if json {
            // Not with the fingerprints filled in: they are the server's, and
            // a program that runs what is recommended would grant them without
            // anyone having asked their owners.
            let needs = left.first().map(|_| grant("FINGERPRINT"));
            return output::print_json(&GrantJson {
                schema_version: SCHEMA_VERSION,
                path: before.listed.path.path,
                granted: Vec::new(),
                waiting: left,
                key_version: before.list.key_version,
                key_holders: before.list.people(),
                recommended_next_commands: needs.into_iter().collect(),
            });
        }
        if left.is_empty() {
            output::info(&format!(
                "Nobody is waiting for the key to {}. Someone needs to be a reader of it and to \
                 have run `oak device init`",
                before.listed.path.path
            ));
        } else {
            for waiting in &left {
                output::print_line(&format!(
                    "{}  @{} ({})",
                    display_fingerprint(&waiting.fingerprint),
                    waiting.user,
                    waiting.name
                ));
            }
            output::info("Nothing granted. Check a fingerprint with its owner, then grant it:");
            for waiting in &left {
                output::print_line(&format!("  {}", grant(&waiting.fingerprint)));
            }
        }
        return Ok(());
    }

    let granted: Vec<HolderJson> = add.iter().map(HolderJson::from).collect();
    let (_, after) = append(&repo, &target, &path, |now| {
        let add: Vec<Holder> = add
            .iter()
            .filter(|h| !now.list.holders.contains_key(&h.id))
            .cloned()
            .collect();
        if add.is_empty() {
            return Ok(None);
        }
        keyring::grant(&now.list, &now.device, &now.keys, add).map(Some)
    })
    .await?;
    let now = after.unwrap_or(before);
    if json {
        return output::print_json(&GrantJson {
            schema_version: SCHEMA_VERSION,
            path: now.listed.path.path,
            granted,
            waiting: left,
            key_version: now.list.key_version,
            key_holders: now.list.people(),
            recommended_next_commands: vec!["oak crypt status --json".to_string()],
        });
    }
    for holder in &add {
        output::success(&format!(
            "{} holds the key to {}",
            label(holder),
            now.listed.path.path
        ));
    }
    Ok(())
}

/// Key holders with the post-quantum keys their devices have since added, for
/// a rotation to wrap to. Each key is checked against the device's signature.
fn upgrades(now: &Held) -> Vec<Holder> {
    now.listed
        .upgrades
        .iter()
        .filter_map(|upgrade| {
            let holder = now.list.holders.get(&upgrade.fingerprint)?;
            let HolderKey::Device { ed25519, .. } = &holder.key else {
                return None;
            };
            oak_core::crypt::keylist::verify_pq_key(ed25519, &upgrade.pq, &upgrade.pq_signature)
                .then(|| holder.clone().with_pq(&upgrade.pq, &upgrade.pq_signature))
        })
        .collect()
}

/// The holder an organization's recovery key is. It belongs to no account.
fn recovery_holder(key: &Recovery) -> Result<Holder> {
    let device = Waiting {
        user: String::new(),
        name: key.name.clone(),
        ed25519: key.ed25519.clone(),
        x25519: key.x25519.clone(),
        pq: key.pq.clone(),
        pq_signature: key.pq_signature.clone(),
        fingerprint: key.fingerprint.clone(),
    };
    let mut holder = device_holder(&device)?;
    holder.user = None;
    Ok(holder)
}

fn recovery_warning(path: &str, holder: &Holder) -> String {
    format!(
        "The organization's recovery key ({}) doesn't hold the key to {path}. Check its \
         fingerprint, then `oak crypt grant {} --recovery --fingerprint {}`",
        holder.name,
        output::shell_quote(path),
        output::shell_quote(&holder.id)
    )
}

fn confirm_recovery(path: &str, holder: &Holder) -> Result<bool> {
    output::print_line(&format!(
        "The organization's recovery key: {}\n  {}",
        holder.name,
        display_fingerprint(&holder.id)
    ));
    dialoguer::Confirm::new()
        .with_prompt(format!(
            "Is that the fingerprint your organization publishes? Give it the key to {path}"
        ))
        .default(false)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))
}

fn confirm_grant(path: &str, holder: &Holder) -> Result<bool> {
    output::print_line(&format!(
        "{}\n  {}",
        label(holder),
        display_fingerprint(&holder.id)
    ));
    dialoguer::Confirm::new()
        .with_prompt(format!(
            "Is that the fingerprint they see in `oak whoami`? Give them the key to {path}"
        ))
        .default(false)
        .interact()
        .map_err(|e| OakError::Io(std::io::Error::other(e)))
}

#[derive(Serialize)]
struct RotateJson {
    schema_version: u32,
    path: String,
    removed: Vec<HolderJson>,
    key_version: u32,
    key_holders: usize,
    /// Files committed again under the new key (`rotate --rewrite`).
    #[serde(skip_serializing_if = "Option::is_none")]
    rewritten: Option<bool>,
    warnings: Vec<String>,
    recommended_next_commands: Vec<String>,
}

/// `oak crypt revoke PATH WHO...`.
pub async fn revoke(cwd: &Path, path: &str, who: &[String], json: bool) -> Result<()> {
    if json {
        output::route_narration_to_stderr();
    }
    let (ctx, repo) = open(cwd)?;
    let target = target(&repo)?;
    let path = repo_path(&ctx, cwd, path)?;
    let before = held(&repo, &target, &path).await?;
    let matches = |holder: &Holder| {
        who.iter().any(|w| match w.strip_prefix('@') {
            Some(user) => holder
                .user
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(user)),
            None => names_fingerprint(w, &holder.id),
        })
    };
    for w in who {
        let one = std::slice::from_ref(w);
        let known = before.list.holders.values().any(|h| {
            one.iter().any(|w| match w.strip_prefix('@') {
                Some(user) => h
                    .user
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(user)),
                None => names_fingerprint(w, &h.id),
            })
        });
        if !known {
            return Err(OakError::InvalidArgument(format!(
                "{w} doesn't hold the key to {}; `oak crypt status` lists who does",
                before.listed.path.path
            )));
        }
    }
    let removed: Vec<Holder> = before
        .list
        .holders
        .values()
        .filter(|h| matches(h))
        .cloned()
        .collect();
    if removed.iter().any(|h| h.id == before.device.fingerprint())
        && !before
            .list
            .holders
            .values()
            .any(|h| h.is_device() && !matches(h))
    {
        return Err(OakError::InvalidArgument(
            "that would leave no device holding the key, so nobody could grant it again"
                .to_string(),
        ));
    }

    // First the rule, where it names them, so the server stops serving them.
    let mut warnings = Vec::new();
    drop_from_rule(&target, &before.listed, who).await?;
    let now = crypt_state::fetch_listed(&target).await?;
    let still: Vec<&Holder> = removed
        .iter()
        .filter(|h| h.is_device())
        .filter(|h| {
            now.iter()
                .find(|l| l.id == before.listed.id)
                .is_none_or(|l| !l.stale.iter().any(|s| s.fingerprint == h.id))
        })
        .collect();
    if !still.is_empty() {
        let names: Vec<String> = still.iter().map(|h| label(h)).collect();
        if before.listed.automatic_grants {
            return Err(OakError::InvalidArgument(format!(
                "{} may still read {}, and this repository grants readers automatically, so the \
                 key would go straight back. Take them out of its readers or their group first",
                names.join(", "),
                before.listed.path.path
            )));
        }
        warnings.push(format!(
            "{} may still read {} under its rule, so the server still serves them its encrypted \
             files. Take them out of its readers or their group",
            names.join(", "),
            before.listed.path.path
        ));
    }

    let ids: Vec<String> = removed.iter().map(|h| h.id.clone()).collect();
    let (_, after) = append(&repo, &target, &path, |now| {
        let remove: Vec<String> = ids
            .iter()
            .filter(|id| now.list.holders.contains_key(*id))
            .cloned()
            .collect();
        if remove.is_empty() {
            return Ok(None);
        }
        keyring::rotate(&now.list, &now.device, remove, &upgrades(now)).map(Some)
    })
    .await?;
    warnings.push(format!(
        "They keep every file they already had. If {} held credentials, change those too",
        before.listed.path.path
    ));
    let (version, holders) = match &after {
        Some(now) => (now.list.key_version, now.list.people()),
        None => (before.list.key_version + 1, before.list.people()),
    };
    if json {
        return output::print_json(&RotateJson {
            schema_version: SCHEMA_VERSION,
            path: before.listed.path.path.clone(),
            removed: removed.iter().map(HolderJson::from).collect(),
            key_version: version,
            key_holders: holders,
            rewritten: None,
            warnings,
            recommended_next_commands: vec![format!(
                "oak crypt rotate {} --rewrite",
                output::shell_quote(&before.listed.path.path)
            )],
        });
    }
    for holder in &removed {
        output::success(&format!(
            "{} no longer holds the key to {}",
            label(holder),
            before.listed.path.path
        ));
    }
    output::info(&format!("New files use key {version}"));
    for warning in &warnings {
        output::warning(warning);
    }
    Ok(())
}

/// Take `@user`s out of the readers and writers the path's rule lists by name.
async fn drop_from_rule(target: &RepoTarget, listed: &Listed, who: &[String]) -> Result<()> {
    let rules = super::access::fetch_boundaries(target, REQUEST_TIMEOUT)
        .await?
        .unwrap_or_default();
    let Some(rule) = rules.into_iter().find(|rule| rule.id == listed.id) else {
        return Ok(());
    };
    let without = |list: &Option<Vec<String>>| {
        list.as_ref().map(|list| {
            list.iter()
                .filter(|p| !who.iter().any(|w| w.eq_ignore_ascii_case(p)))
                .cloned()
                .collect::<Vec<String>>()
        })
    };
    let (readers, writers) = (without(&rule.readers), without(&rule.writers));
    if readers == rule.readers && writers == rule.writers {
        return Ok(());
    }
    if !rule.can_edit {
        return Err(OakError::InvalidArgument(format!(
            "{}'s rule names them as a reader, and changing it takes a maintainer of @group/{}",
            rule.path, rule.owner_team
        )));
    }
    let response = target
        .request(
            reqwest::Method::PATCH,
            target.url(&format!("boundaries/{}", rule.id)),
            REQUEST_TIMEOUT,
        )
        .json(&serde_json::json!({ "readers": readers, "writers": writers }))
        .send()
        .await
        .map_err(|e| OakError::Http(format!("changing {}: {e}", rule.path)))?;
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    Ok(())
}

/// `oak crypt rotate PATH [--rewrite]`.
pub async fn rotate(cwd: &Path, path: &str, rewrite: bool, json: bool) -> Result<()> {
    if json {
        output::route_narration_to_stderr();
    }
    let (ctx, repo) = open(cwd)?;
    let target = target(&repo)?;
    let path = repo_path(&ctx, cwd, path)?;
    if rewrite {
        rewritable(&ctx, &repo)?;
    }
    let (before, after) = append(&repo, &target, &path, |now| {
        keyring::rotate(&now.list, &now.device, Vec::new(), &upgrades(now)).map(Some)
    })
    .await?;
    let now = after.unwrap_or(before);
    let encrypted = now.listed.path.path.clone();
    if rewrite {
        drop(repo);
        rewrite_files(&ctx, &encrypted)?;
    }
    if json {
        return output::print_json(&RotateJson {
            schema_version: SCHEMA_VERSION,
            path: encrypted,
            removed: Vec::new(),
            key_version: now.list.key_version,
            key_holders: now.list.people(),
            rewritten: rewrite.then_some(true),
            warnings: Vec::new(),
            recommended_next_commands: vec![if rewrite {
                "oak push --json".to_string()
            } else {
                "oak crypt status --json".to_string()
            }],
        });
    }
    output::success(&format!("{encrypted} uses key {}", now.list.key_version));
    if rewrite {
        output::info("Its files are committed again under it. `oak push` publishes them");
    }
    Ok(())
}

/// A rewrite makes a commit, so it needs a branch to make it on and nothing
/// else to sweep up.
fn rewritable(ctx: &crate::resolve::RepoContext, repo: &SqliteRepository) -> Result<()> {
    let branch = repo
        .get_current_branch_name()?
        .filter(|name| name != oak_core::DEFAULT_BRANCH)
        .ok_or_else(|| {
            OakError::InvalidArgument(
                "--rewrite makes a commit: run it on a branch, such as `oak switch -c`".to_string(),
            )
        })?;
    let head = super::commit::resolve_effective_head(repo, &branch)?;
    let manifest = super::commit::manifest_for_head_or_empty(repo, head.as_ref(), &branch)?;
    let dirty = super::commit::dirty_paths_in_scope(
        repo,
        &ctx.work_tree,
        &manifest,
        &|_| true,
        &|entry| repo.has_blob(&entry.blob_hash).unwrap_or(false),
    )?;
    match dirty.first() {
        None => Ok(()),
        Some(first) => Err(OakError::DirtyWorkingTree(format!(
            "commit or discard your changes first ({} file(s), such as {first})",
            dirty.len()
        ))),
    }
}

/// Commit every file under `encrypted` again, under its newest key.
fn rewrite_files(ctx: &crate::resolve::RepoContext, encrypted: &str) -> Result<()> {
    let repo = SqliteRepository::open(&ctx.db_path()?)?;
    let stale: Vec<String> = repo
        .load_stat_cache()?
        .into_keys()
        .filter(|path| oak_core::crypt::covers(encrypted, path))
        .collect();
    // So the commit reads and encrypts each file again.
    repo.update_stat_cache(&[], &stale)?;
    drop(repo);
    oak_core::crypt::set_rewrite(true);
    let done = super::commit::run_with_options(
        &ctx.work_tree,
        super::commit::CommitOptions {
            paths: vec![ctx.work_tree.join(encrypted)],
            quiet: true,
            no_verify: true,
            ..Default::default()
        },
    );
    oak_core::crypt::set_rewrite(false);
    done
}

// ---------------------------------------------------------------------------
// An organization's recovery key

#[derive(Serialize, serde::Deserialize)]
struct RecoveryJson {
    #[serde(default)]
    schema_version: u32,
    recovery_key: Option<Recovery>,
}

async fn recovery(
    remote: &str,
    org: &str,
    method: reqwest::Method,
    body: Option<serde_json::Value>,
) -> Result<RecoveryJson> {
    let account = Account::on(remote)?;
    let mut request = account.request(
        method,
        &format!("orgs/{}/recovery-key", oak_core::urlencoding::encode(org)),
    );
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|e| OakError::Http(format!("{org}'s recovery key: {e}")))?;
    if !response.status().is_success() {
        return Err(crate::http::server_error(response).await);
    }
    let mut answer: RecoveryJson = response
        .json()
        .await
        .map_err(|_| OakError::Server("invalid recovery key response".to_string()))?;
    answer.schema_version = SCHEMA_VERSION;
    Ok(answer)
}

fn show_recovery(org: &str, answer: &RecoveryJson, json: bool) -> Result<()> {
    if json {
        return output::print_json(answer);
    }
    match &answer.recovery_key {
        Some(key) => {
            output::print_line(&format!("{org}'s recovery key: {}", key.name));
            output::print_line(&format!("  {}", display_fingerprint(&key.fingerprint)));
        }
        None => output::print_line(&format!("{org} has no recovery key")),
    }
    Ok(())
}

/// `oak crypt recovery show`.
pub async fn recovery_show(remote: &str, org: &str, json: bool) -> Result<()> {
    let answer = recovery(remote, org, reqwest::Method::GET, None).await?;
    show_recovery(org, &answer, json)
}

/// `oak crypt recovery set`.
pub async fn recovery_set(remote: &str, org: &str, file: &Path, json: bool) -> Result<()> {
    let device = crypt_state::read_device_file(file)?;
    let public = device.public();
    let body = super::device::public_json(public);
    let answer = recovery(remote, org, reqwest::Method::PUT, Some(body)).await?;
    show_recovery(org, &answer, json)
}

/// `oak crypt recovery clear`.
pub async fn recovery_clear(remote: &str, org: &str, json: bool) -> Result<()> {
    let answer = recovery(remote, org, reqwest::Method::DELETE, None).await?;
    show_recovery(org, &answer, json)
}

// ---------------------------------------------------------------------------
// Pull

/// Before a pull, in a checkout that may have encrypted paths: learn what the
/// server says, leave out what became locked, bring in what became unlocked,
/// and see to readers who are waiting. `learn` asks even when the checkout
/// knows of no encrypted path.
pub fn before_pull(rt: &tokio::runtime::Runtime, cwd: &Path, learn: bool) -> Result<()> {
    let Ok((_, repo)) = open(cwd) else {
        return Ok(());
    };
    let known = crypt_state::stored(&repo)?;
    if known.paths.is_empty() && !learn {
        return Ok(());
    }
    let Ok(target) = target(&repo) else {
        return Ok(());
    };
    let listed = match rt.block_on(crypt_state::fetch_listed(&target)) {
        Ok(listed) => listed,
        Err(error) if learn => return Err(error),
        // The pull itself says what is wrong with the server.
        Err(_) => return Ok(()),
    };
    let paths: Vec<_> = listed.iter().map(|l| l.path.clone()).collect();
    let leave_out = crypt_state::locked_here(&repo, &paths)?;
    let locked_now = crypt_state::locked(&paths)?;
    let was_locked: Vec<String> = crypt_state::paths(&repo)?
        .into_iter()
        .filter(|p| !p.unlocked)
        .map(|p| p.path)
        .collect();
    // Only what was left out for being locked: a clone of a few directories
    // stays that.
    let left_out = super::view::left_out(&repo);
    let bring_in: Vec<String> = was_locked
        .into_iter()
        .filter(|path| left_out.contains(path) && !locked_now.contains(path))
        .collect();
    if leave_out.is_empty() {
        crypt_state::store(&repo, paths)?;
    }
    drop(repo);
    if !leave_out.is_empty() || !bring_in.is_empty() {
        super::view::adjust(rt, cwd, &leave_out, &bring_in).map_err(|error| match error {
            OakError::DirtyWorkingTree(_) | OakError::InvalidArgument(_) => {
                let what: Vec<&str> = leave_out
                    .iter()
                    .chain(&bring_in)
                    .map(String::as_str)
                    .collect();
                OakError::DirtyWorkingTree(format!(
                    "{} changed between locked and unlocked, so this checkout has to be made \
                     again. Commit and push your work, then pull: {error}",
                    what.join(", ")
                ))
            }
            error => error,
        })?;
        if let Some(view) = open(cwd)
            .ok()
            .and_then(|(_, repo)| crate::http::view_of_checkout(&repo))
        {
            crate::http::set_active_view(Some(view));
        }
        for path in &leave_out {
            output::warning(&format!(
                "{path} is encrypted and locked, so it was left out. Ask someone who holds its \
                 key to run `oak crypt grant {}`",
                output::shell_quote(path)
            ));
        }
        for path in &bring_in {
            output::info(&format!(
                "{path} is encrypted; its files were decrypted here"
            ));
        }
    }
    rt.block_on(see_to_waiting(cwd, &target, &listed))
}

/// Tell a key holder who is waiting, or grant them where the repository does
/// so automatically.
async fn see_to_waiting(cwd: &Path, target: &RepoTarget, listed: &[Listed]) -> Result<()> {
    let Some(device) = crypt_state::device()? else {
        return Ok(());
    };
    for path in listed {
        let list = KeyList::verify(&path.path.key_list)?;
        if path.waiting.is_empty() || !list.holders.contains_key(&device.fingerprint()) {
            continue;
        }
        let name = &path.path.path;
        if path.automatic_grants {
            let (_, repo) = open(cwd)?;
            let granted = append(&repo, target, name, |now| {
                let add: Vec<Holder> = now
                    .listed
                    .waiting
                    .iter()
                    .filter(|_| now.listed.automatic_grants)
                    .map(device_holder)
                    .collect::<Result<_>>()?;
                if add.is_empty() {
                    return Ok(None);
                }
                keyring::grant(&now.list, &now.device, &now.keys, add).map(Some)
            })
            .await;
            match granted {
                Ok((before, Some(_))) => {
                    for waiting in &before.listed.waiting {
                        output::info(&format!(
                            "Gave @{} ({}) the key to {name}",
                            waiting.user, waiting.name
                        ));
                    }
                }
                Ok(_) => {}
                Err(error) => output::warning(&format!(
                    "could not give waiting readers the key to {name}: {error}"
                )),
            }
            continue;
        }
        for waiting in &path.waiting {
            output::info(&format!(
                "@{} ({}) is waiting for the key to {name}: `oak crypt grant {} {}`",
                waiting.user,
                waiting.name,
                output::shell_quote(name),
                output::shell_quote(&format!("@{}", waiting.user))
            ));
        }
    }
    Ok(())
}

/// What a fresh clone leaves out: the paths whose key this machine doesn't
/// hold.
pub async fn locked_paths(target: &RepoTarget) -> Result<Vec<String>> {
    crypt_state::locked(&crypt_state::fetch(target).await?)
}

// ---------------------------------------------------------------------------
// Status

#[derive(Serialize)]
struct StatusPathJson {
    #[serde(flatten)]
    path: EncryptedPathJson,
    holders: Vec<HolderJson>,
    waiting: Vec<Waiting>,
    stale: Vec<Stale>,
    automatic_grants: bool,
}

#[derive(Serialize)]
struct StatusJson {
    schema_version: u32,
    paths: Vec<StatusPathJson>,
    /// This machine's device fingerprint, if it has a device key.
    device: Option<String>,
    warnings: Vec<String>,
    recommended_next_commands: Vec<String>,
}

/// `oak crypt status`.
pub async fn status(cwd: &Path, json: bool) -> Result<()> {
    if json {
        output::route_narration_to_stderr();
    }
    let (_, repo) = open(cwd)?;
    let mut server: Vec<Listed> = Vec::new();
    let mut pull_first = false;
    if let Ok(target) = target(&repo) {
        match crypt_state::fetch_listed(&target).await {
            Ok(listed) => {
                let paths: Vec<_> = listed.iter().map(|l| l.path.clone()).collect();
                pull_first = !crypt_state::locked_here(&repo, &paths)?.is_empty();
                if !pull_first {
                    crypt_state::store(&repo, paths)?;
                }
                server = listed;
            }
            Err(error) => output::warning(&format!(
                "could not ask the server, so this is what the checkout last saw: {error}"
            )),
        }
    }
    let paths = crypt_state::paths(&repo)?;
    let device = crypt_state::device()?.map(|d| d.fingerprint());
    let mut warnings: Vec<String> = paths
        .iter()
        .filter(|p| p.unlocked && p.key_holders == 1)
        .map(|p| single_holder_warning(&p.path))
        .collect();
    let mut next = Vec::new();
    for listed in &server {
        let path = output::shell_quote(&listed.path.path);
        if listed
            .waiting
            .iter()
            .any(|w| Some(&w.fingerprint) != device.as_ref())
        {
            next.push(format!("oak crypt grant {path} --json"));
        }
        if let (Some(key), true) = (
            &listed.missing_recovery,
            paths
                .iter()
                .any(|p| p.path == listed.path.path && p.unlocked),
        ) {
            warnings.push(recovery_warning(&listed.path.path, &recovery_holder(key)?));
        }
        for stale in &listed.stale {
            warnings.push(format!(
                "{} still holds the key to {}, but {}: `oak crypt revoke {} {}`",
                stale.name,
                listed.path.path,
                stale.describe(),
                path,
                output::shell_quote(&stale.fingerprint.chars().take(16).collect::<String>()),
            ));
        }
    }
    if pull_first {
        warnings.push(
            "An encrypted path here became locked: `oak pull` takes it out of this checkout"
                .to_string(),
        );
        next.push("oak pull --json".to_string());
    }
    let describe = |p: &oak_core::crypt::PathState| -> Result<StatusPathJson> {
        let listed = server.iter().find(|l| l.path.path == p.path);
        let holders = match listed {
            Some(listed) => KeyList::verify(&listed.path.key_list)?
                .holders
                .values()
                .map(HolderJson::from)
                .collect(),
            None => Vec::new(),
        };
        Ok(StatusPathJson {
            path: EncryptedPathJson::from(p),
            holders,
            waiting: listed.map(|l| l.waiting.clone()).unwrap_or_default(),
            stale: listed.map(|l| l.stale.clone()).unwrap_or_default(),
            automatic_grants: listed.is_some_and(|l| l.automatic_grants),
        })
    };
    let described = paths.iter().map(describe).collect::<Result<Vec<_>>>()?;
    if json {
        return output::print_json(&StatusJson {
            schema_version: SCHEMA_VERSION,
            paths: described,
            device,
            warnings,
            recommended_next_commands: next,
        });
    }
    if paths.is_empty() {
        output::print_line("No encrypted paths. `oak crypt add PATH --owner GROUP` makes one.");
    }
    for (path, described) in paths.iter().zip(&described) {
        output::print_line(&format!(
            "{}  encrypted, {}, key {}{}",
            path.path,
            if path.unlocked { "unlocked" } else { "locked" },
            path.key_version,
            path.owner_group
                .as_deref()
                .map(|g| format!(", owned by @group/{g}"))
                .unwrap_or_default()
        ));
        if !path.unlocked {
            output::print_line(&format!(
                "  ask someone who holds its key to run `oak crypt grant {}`",
                output::shell_quote(&path.path)
            ));
        }
        for holder in &described.holders {
            output::print_line(&format!(
                "  {}  {}{}",
                display_fingerprint(&holder.fingerprint),
                holder
                    .user
                    .as_deref()
                    .map(|u| format!("@{u} "))
                    .unwrap_or_default(),
                holder.name
            ));
        }
        for waiting in &described.waiting {
            output::print_line(&format!(
                "  {}  @{} {}, waiting for a grant",
                display_fingerprint(&waiting.fingerprint),
                waiting.user,
                waiting.name
            ));
        }
    }
    for warning in &warnings {
        output::warning(warning);
    }
    if device.is_none() && paths.iter().any(|p| !p.unlocked) {
        output::info("This machine has no device key: run `oak device init`");
    }
    Ok(())
}
