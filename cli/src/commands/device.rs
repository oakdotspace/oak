//! `oak device`: this machine's device identity, and the ones registered to
//! your account. Encrypted paths wrap their keys to it.

use std::time::Duration;

use oak_core::crypt::device::{DeviceIdentity, DevicePublic};
use oak_core::crypt::identity::KeyFile;
use oak_core::crypt::keylist::display_fingerprint;
use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};

use super::access::RepoTarget;
use crate::output;

pub const SCHEMA_VERSION: u32 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A device as the server lists it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteDevice {
    pub id: i64,
    pub name: String,
    pub ed25519: String,
    pub x25519: String,
    /// Its post-quantum age recipient and the device's signature over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq_signature: Option<String>,
    pub fingerprint: String,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
pub struct RemoteDevices {
    pub username: String,
    pub devices: Vec<RemoteDevice>,
}

/// The server whose account a device is registered to.
pub struct Account {
    remote: String,
    token: String,
}

impl Account {
    pub fn on(remote: &str) -> Result<Self> {
        let remote = remote.trim_end_matches('/').to_string();
        let token = super::credentials::effective_token(&remote).ok_or(OakError::NotLoggedIn {
            remote: remote.clone(),
        })?;
        Ok(Account { remote, token })
    }

    pub fn of(target: &RepoTarget) -> Result<Self> {
        Self::on(&target.remote)
    }

    pub(super) fn request(&self, method: reqwest::Method, tail: &str) -> reqwest::RequestBuilder {
        crate::http::api_client()
            .request(method, format!("{}/api/{tail}", self.remote))
            .timeout(REQUEST_TIMEOUT)
            .header("authorization", format!("Bearer {}", self.token))
    }

    pub async fn devices(&self) -> Result<RemoteDevices> {
        let response = self
            .request(reqwest::Method::GET, "device-keys")
            .send()
            .await
            .map_err(|e| OakError::Http(format!("listing devices: {e}")))?;
        if !response.status().is_success() {
            return Err(crate::http::server_error(response).await);
        }
        response
            .json()
            .await
            .map_err(|_| OakError::Server("invalid devices response".to_string()))
    }

    /// Register a device; nothing happens when it is registered already.
    pub async fn register(&self, device: &DevicePublic) -> Result<RemoteDevice> {
        let response = self
            .request(reqwest::Method::POST, "device-keys")
            .json(&public_json(device))
            .send()
            .await
            .map_err(|e| OakError::Http(format!("registering this device: {e}")))?;
        if !response.status().is_success() {
            return Err(crate::http::server_error(response).await);
        }
        response
            .json()
            .await
            .map_err(|_| OakError::Server("invalid device response".to_string()))
    }

    async fn remove(&self, id: i64) -> Result<()> {
        let response = self
            .request(reqwest::Method::DELETE, &format!("device-keys/{id}"))
            .send()
            .await
            .map_err(|e| OakError::Http(format!("removing a device: {e}")))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(crate::http::server_error(response).await)
        }
    }
}

/// A device's public keys as the server takes them.
pub(super) fn public_json(device: &DevicePublic) -> serde_json::Value {
    let mut body = serde_json::json!({
        "name": device.name,
        "ed25519": oak_core::crypt::keylist::encode32(&device.ed25519),
        "x25519": oak_core::crypt::keylist::encode32(&device.x25519),
    });
    if let (Some(pq), Some(signature)) = (&device.pq, &device.pq_signature) {
        body["pq"] = pq.clone().into();
        body["pq_signature"] = signature.clone().into();
    }
    body
}

/// This machine's name, for a device that isn't given one.
fn default_name() -> String {
    let mut name = std::env::var("HOSTNAME").unwrap_or_default();
    #[cfg(unix)]
    if name.trim().is_empty() {
        let mut buffer = [0u8; 256];
        // SAFETY: the buffer is valid for its length, and the last byte stays
        // zero whatever gethostname writes.
        let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
        if ok == 0 {
            let end = buffer.iter().position(|b| *b == 0).unwrap_or(0);
            name = String::from_utf8_lossy(&buffer[..end]).into_owned();
        }
    }
    #[cfg(windows)]
    if name.trim().is_empty() {
        name = std::env::var("COMPUTERNAME").unwrap_or_default();
    }
    let name: String = name
        .trim()
        .trim_end_matches(".local")
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect();
    if name.is_empty() {
        "device".to_string()
    } else {
        name
    }
}

/// This machine's identity, made (and its private half stored) if there is
/// none. Returns whether it is new.
pub fn ensure(name: Option<&str>) -> Result<(DeviceIdentity, bool)> {
    if let Some(device) = crate::crypt_state::device()? {
        // A stored identity made before post-quantum keys gets one. An
        // identity from the environment or a file stays as it is: `oak
        // device new` makes a replacement.
        if !device.has_pq() && !crate::crypt_state::device_from_env() {
            let device = device.add_pq(&crate::crypt_state::device_dir()?)?;
            return Ok((device, false));
        }
        return Ok((device, false));
    }
    let device = DeviceIdentity::generate(name.unwrap_or(&default_name()))?;
    device.save(&crate::crypt_state::device_dir()?)?;
    Ok((device, true))
}

/// [`ensure`], registered to the account.
pub async fn ensure_registered(account: &Account) -> Result<(DeviceIdentity, RemoteDevice)> {
    let (device, _) = ensure(None)?;
    // Registering takes a signed-in session; using a registered device doesn't.
    let fingerprint = device.fingerprint();
    let listed = account.devices().await?.devices;
    if let Some(remote) = listed.into_iter().find(|d| d.fingerprint == fingerprint) {
        if remote.pq.is_some() || !device.has_pq() {
            return Ok((device, remote));
        }
        // Registering it again adds its post-quantum key.
    }
    let remote = account.register(device.public()).await?;
    Ok((device, remote))
}

#[derive(Serialize)]
struct DeviceJson<'a> {
    schema_version: u32,
    name: &'a str,
    fingerprint: &'a str,
    id: i64,
    created: bool,
}

/// `oak device init` (and `oak crypt init`).
pub async fn init(remote: &str, name: Option<&str>, json: bool) -> Result<()> {
    let account = Account::on(remote)?;
    let (device, created) = ensure(name)?;
    let registered = account.register(device.public()).await?;
    if json {
        return output::print_json(&DeviceJson {
            schema_version: SCHEMA_VERSION,
            name: &registered.name,
            fingerprint: &registered.fingerprint,
            id: registered.id,
            created,
        });
    }
    if created {
        output::success(&format!("Made a device key for {}", registered.name));
    } else {
        output::success(&format!("{} already has a device key", registered.name));
    }
    output::print_line(&format!(
        "  fingerprint {}",
        display_fingerprint(&registered.fingerprint)
    ));
    Ok(())
}

#[derive(Serialize)]
struct ListJson {
    schema_version: u32,
    /// The fingerprint of this machine's identity.
    this_device: Option<String>,
    devices: Vec<RemoteDevice>,
    /// SSH and hardware keys this machine also opens keys with.
    key_files: Vec<KeyFile>,
}

/// `oak device list`.
pub async fn list(remote: &str, json: bool) -> Result<()> {
    let devices = Account::on(remote)?.devices().await?.devices;
    let this_device = crate::crypt_state::device()?.map(|d| d.fingerprint());
    if json {
        return output::print_json(&ListJson {
            schema_version: SCHEMA_VERSION,
            this_device,
            devices,
            key_files: crate::crypt_state::key_files()?,
        });
    }
    if devices.is_empty() {
        output::print_line("No devices. `oak device init` adds this one.");
    }
    for device in &devices {
        output::print_line(&format!(
            "{:>4}  {}  {}{}",
            device.id,
            display_fingerprint(&device.fingerprint),
            device.name,
            if Some(&device.fingerprint) == this_device.as_ref() {
                "  (this one)"
            } else {
                ""
            }
        ));
    }
    for file in crate::crypt_state::key_files()? {
        output::print_line(&format!(
            "      {}  {}",
            file.path.display(),
            file.recipient
        ));
    }
    Ok(())
}

/// `oak device remove DEVICE`: by id, fingerprint or name.
pub async fn remove(remote: &str, which: &str, json: bool) -> Result<()> {
    let account = Account::on(remote)?;
    let devices = account.devices().await?.devices;
    let plain = which.replace('-', "");
    let matches: Vec<&RemoteDevice> = devices
        .iter()
        .filter(|d| {
            d.id.to_string() == which
                || d.name == which
                || (plain.len() >= 8 && d.fingerprint.starts_with(&plain))
        })
        .collect();
    let device = match matches.as_slice() {
        [device] => *device,
        [] => {
            return Err(OakError::InvalidArgument(format!(
                "you have no device {which:?}; `oak device list` shows them"
            )))
        }
        _ => {
            return Err(OakError::InvalidArgument(format!(
                "{which:?} names more than one device; use its number from `oak device list`"
            )))
        }
    };
    account.remove(device.id).await?;
    if json {
        return output::print_json(&serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "removed": device,
        }));
    }
    output::success(&format!("Removed {}", device.name));
    output::info(
        "It can still open what it holds keys to: run `oak crypt revoke` on each encrypted path \
         it could read",
    );
    Ok(())
}

#[derive(Serialize)]
struct NewJson {
    schema_version: u32,
    name: String,
    file: String,
    fingerprint: String,
    ed25519: String,
    x25519: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pq: Option<String>,
    recommended_next_commands: Vec<String>,
}

/// `oak device new`: an identity in a file of its own.
pub fn new(out: &std::path::Path, name: &str, json: bool) -> Result<()> {
    let device = DeviceIdentity::generate(name)?;
    device.save_token(out)?;
    let public = device.public();
    if json {
        return output::print_json(&NewJson {
            schema_version: SCHEMA_VERSION,
            name: name.to_string(),
            file: out.display().to_string(),
            fingerprint: public.fingerprint(),
            ed25519: oak_core::crypt::keylist::encode32(&public.ed25519),
            x25519: oak_core::crypt::keylist::encode32(&public.x25519),
            pq: public.pq.clone(),
            recommended_next_commands: Vec::new(),
        });
    }
    output::success(&format!("Wrote a device key to {}", out.display()));
    output::print_line(&format!(
        "  fingerprint {}",
        display_fingerprint(&public.fingerprint())
    ));
    Ok(())
}

#[derive(Serialize)]
struct KeyFilesJson {
    schema_version: u32,
    key_files: Vec<KeyFile>,
}

/// `oak device use FILE`.
pub fn use_file(cwd: &std::path::Path, file: &std::path::Path, json: bool) -> Result<()> {
    let key = KeyFile::open(&crate::pathutil::canonicalize(cwd.join(file))?)?;
    let mut files = crate::crypt_state::key_files()?;
    files.retain(|f| f.path != key.path);
    files.push(key.clone());
    crate::crypt_state::store_key_files(&files)?;
    if json {
        return output::print_json(&KeyFilesJson {
            schema_version: SCHEMA_VERSION,
            key_files: files,
        });
    }
    output::success(&format!(
        "Encrypted paths open with {} too",
        key.path.display()
    ));
    output::print_line(&format!("  {}", key.recipient));
    output::info(
        "Someone who holds a path's key grants it with `oak crypt grant PATH --recipient`",
    );
    Ok(())
}

/// `oak device forget FILE`.
pub fn forget(cwd: &std::path::Path, file: &std::path::Path, json: bool) -> Result<()> {
    let path = cwd.join(file);
    let path = crate::pathutil::canonicalize(&path).unwrap_or(path);
    let mut files = crate::crypt_state::key_files()?;
    let before = files.len();
    files.retain(|f| f.path != path);
    if files.len() == before {
        return Err(OakError::InvalidArgument(format!(
            "{} isn't in use; `oak device list` shows the key files that are",
            path.display()
        )));
    }
    crate::crypt_state::store_key_files(&files)?;
    if json {
        return output::print_json(&KeyFilesJson {
            schema_version: SCHEMA_VERSION,
            key_files: files,
        });
    }
    output::success(&format!("{} is no longer used", path.display()));
    Ok(())
}
