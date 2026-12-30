use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use dialoguer::Confirm;
use oak_core::release_signature::{self, RELEASE_SIGNERS};
use oak_core::{OakError, Result};

use crate::output;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Check a release's signed manifest and the downloaded `platform` binary
/// against it. The manifest lists every binary's SHA-256 and is signed with a
/// security key held by the people who release (`RELEASE_SIGNERS`), never by
/// oak.space, so a tampered binary or manifest fails here even if the server
/// that serves them is compromised.
pub(crate) fn verify_release(
    manifest: &str,
    signature: &str,
    version: &str,
    platform: &str,
    binary: &[u8],
    signers: &[&str],
) -> Result<()> {
    let (manifest, _signer) =
        release_signature::verify_manifest(manifest, signature, version, signers)
            .map_err(|e| OakError::Server(format!("Release signature verification failed: {e}")))?;
    manifest
        .check_binary(platform, binary)
        .map_err(|e| OakError::Server(format!("Release verification failed: {e}")))
}

/// Base URL of the oak.space release API every `oak upgrade` path, the daily
/// update check read: `OAK_URL`, default
/// `https://oak.space` (the knob `install.sh` honors too).
pub(crate) fn release_base_url() -> String {
    env::var("OAK_URL")
        .ok()
        .map(|url| url.trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| "https://oak.space".to_string())
}

/// The `platform` binary of release `version` (`v0.106.0`).
pub(crate) fn release_url(version: &str, platform: &str) -> String {
    format!("{}/api/releases/{version}/{platform}", release_base_url())
}

/// Client for the release API. Carries the standard CLI User-Agent:
/// bot rules in front of a server can reject UA-less requests.
fn download_client() -> Result<reqwest::Client> {
    crate::http::ensure_crypto_provider();
    crate::http::stall_bounds(reqwest::Client::builder())
        .user_agent(crate::http::USER_AGENT)
        .build()
        .map_err(|e| OakError::Http(e.to_string()))
}

/// `GET /api/releases/latest`. Unknown fields are ignored.
#[derive(serde::Deserialize)]
struct LatestRelease {
    version: String,
}

fn parse_latest_version(body: &str) -> Result<String> {
    let latest: LatestRelease = serde_json::from_str(body)
        .map_err(|e| OakError::Server(format!("Malformed latest-release response: {e}")))?;
    if latest.version.is_empty() {
        return Err(OakError::Server(
            "Malformed latest-release response: empty version".to_string(),
        ));
    }
    Ok(latest.version)
}

/// The newest release (`v0.106.0`), from oak.space's `/api/releases/latest`:
/// the lookup `install.sh` makes too, so the installer, `oak upgrade` and the
/// daily check always agree on "latest". Only promoted releases count.
/// Returns `Ok(None)` when nothing has been released.
pub(crate) async fn fetch_latest_version(client: &reqwest::Client) -> Result<Option<String>> {
    let resp = client
        .get(format!("{}/api/releases/latest", release_base_url()))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    let status = resp.status();
    if status.as_u16() == 404 {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(OakError::Server(format!(
            "Unexpected response resolving latest release: HTTP {status}"
        )));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    parse_latest_version(&body).map(Some)
}

/// Detect the current platform string
pub(crate) fn detect_platform() -> Result<&'static str> {
    let os = env::consts::OS;
    let arch = env::consts::ARCH;

    match (os, arch) {
        ("macos", "aarch64") => Ok("darwin-arm64"),
        ("macos", "x86_64") => Ok("darwin-x86_64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("linux", "x86_64") => Ok("linux-x86_64"),
        ("windows", "x86_64") => Ok("windows-x86_64"),
        _ => Err(OakError::Server(format!(
            "Unsupported platform: {os}-{arch}"
        ))),
    }
}

/// Compare version strings (assumes semver format vX.Y.Z)
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let parse_version = |v: &str| -> (u32, u32, u32) {
        let v = v.trim_start_matches('v');
        let parts: Vec<&str> = v.split('.').collect();
        let major = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let patch = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
        (major, minor, patch)
    };

    let current_v = parse_version(current);
    let latest_v = parse_version(latest);

    latest_v > current_v
}

/// Download release `version`'s binary for `platform` and its signed
/// manifest, verify both (see [`verify_release`]), and return the verified
/// bytes. Fails closed: a missing or bad signature aborts.
async fn download_and_verify(
    client: &reqwest::Client,
    version: &str,
    platform: &str,
) -> Result<Vec<u8>> {
    let url = release_url(version, platform);
    let manifest_url = format!("{}/api/releases/{version}/manifest", release_base_url());
    let signature_url = format!("{manifest_url}.sig");
    // All three at once: none of them depends on another's answer.
    let (binary_data, manifest, signature) = tokio::join!(
        download_binary(client, &url, version, platform),
        fetch_release_text(client, &manifest_url, version),
        fetch_release_text(client, &signature_url, version),
    );
    // A release without a build for this platform says so first.
    let binary_data = binary_data?;

    output::info("Verifying signature...");
    let (manifest, signature) = (manifest?, signature?);
    verify_release(
        &manifest,
        &signature,
        version,
        platform,
        &binary_data,
        RELEASE_SIGNERS,
    )?;
    output::success("Signature verified!");

    Ok(binary_data)
}

/// A release's manifest or its signature.
async fn fetch_release_text(client: &reqwest::Client, url: &str, version: &str) -> Result<String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(OakError::Server(format!(
            "Release {version} has no signed manifest (HTTP {}), refusing to upgrade. \
             Reinstall with the installer if this persists.",
            resp.status()
        )));
    }
    let bytes = crate::http::bytes_capped(resp, 64 * 1024, "release manifest").await?;
    String::from_utf8(bytes)
        .map_err(|_| OakError::Server(format!("Release {version}'s manifest isn't text")))
}

/// Download the binary of `release` for `platform` from `url`.
async fn download_binary(
    client: &reqwest::Client,
    url: &str,
    release: &str,
    platform: &str,
) -> Result<Vec<u8>> {
    output::info("Downloading new version...");
    let download_resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;

    if download_resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(OakError::Server(format!(
            "Release {release} has no build for this platform ({platform}), so there is nothing to upgrade to."
        )));
    }
    if !download_resp.status().is_success() {
        return Err(OakError::Server(format!(
            "Failed to download release {release} for platform {platform} (HTTP {})",
            download_resp.status()
        )));
    }

    crate::http::bytes_capped(download_resp, MAX_RELEASE_BINARY_BYTES, "release binary").await
}

/// Far above any real `oak` binary; only stops a runaway download.
const MAX_RELEASE_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// Atomically swap `binary_data` into place of the currently running executable,
/// keeping a `.old` backup until the rename succeeds (and restoring it on
/// failure). The bytes must already be signature-verified.
fn install_in_place(binary_data: &[u8]) -> Result<()> {
    let current_exe = env::current_exe().map_err(OakError::Io)?;
    install_over(&current_exe, binary_data, cfg!(windows))
}

/// [`install_in_place`] for the binary at `current_exe`.
fn install_over(current_exe: &std::path::Path, binary_data: &[u8], windows: bool) -> Result<()> {
    let backup_path = backup_path(current_exe, windows);
    let temp_path = current_exe.with_extension("new");

    output::info("Installing new version...");
    fs::write(&temp_path, binary_data).map_err(|e| cannot_replace(current_exe, e))?;

    // Make it executable (unix only)
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(&temp_path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&temp_path, perms)?;
    }

    // Backup current binary
    if current_exe.exists() {
        fs::rename(current_exe, &backup_path).map_err(|e| cannot_replace(current_exe, e))?;
    }

    // Move new binary into place
    if let Err(e) = fs::rename(&temp_path, current_exe) {
        // Try to restore backup
        if backup_path.exists() {
            let _ = fs::rename(&backup_path, current_exe);
        }
        return Err(OakError::Io(e));
    }

    // Remove backup
    let _ = fs::remove_file(&backup_path);
    Ok(())
}

/// A permission error says which program couldn't be replaced, and by whom it
/// could be.
fn cannot_replace(current_exe: &std::path::Path, error: std::io::Error) -> OakError {
    if error.kind() != std::io::ErrorKind::PermissionDenied {
        return OakError::Io(error);
    }
    OakError::Io(std::io::Error::new(
        error.kind(),
        format!(
            "you can't write to {}, where oak is installed. Run `oak upgrade` as a user who can, or run the installer again to install it in your home directory.",
            current_exe
                .parent()
                .unwrap_or(current_exe)
                .display()
        ),
    ))
}

/// Where the running binary is moved. Windows can't delete a program while it
/// runs, so there the last upgrade left its backup behind: that one goes now,
/// or, if something still runs it, this upgrade's gets another name.
fn backup_path(current_exe: &std::path::Path, windows: bool) -> std::path::PathBuf {
    let usual = current_exe.with_extension("old");
    if windows && usual.exists() && fs::remove_file(&usual).is_err() {
        return current_exe.with_extension(format!("{}.old", std::process::id()));
    }
    usual
}

/// Prompt for confirmation unless `force`. Returns `true` to proceed.
fn confirm_upgrade(force: bool) -> Result<bool> {
    if force {
        return Ok(true);
    }
    if !output::can_prompt() {
        return Err(OakError::InvalidArgument(
            "there is no terminal to ask on; run `oak upgrade --yes` to upgrade".to_string(),
        ));
    }
    let confirm = Confirm::new()
        .with_prompt("Do you want to upgrade?")
        .default(true)
        .interact()
        .map_err(|e| OakError::Server(e.to_string()))?;
    if !confirm {
        output::info("Upgrade cancelled.");
    }
    Ok(confirm)
}

/// Run the upgrade command. There is one release line, and every release
/// comes from oak.space (see [`release_base_url`]); the downloaded binary is
/// verified against the release's signed manifest before being swapped into
/// place.
pub async fn run(force: bool) -> Result<()> {
    let platform = detect_platform()?;
    let current_version = format!("v{VERSION}");

    output::info(&format!("Current version: {current_version}"));
    output::info(&format!("Platform: {platform}"));
    output::info("Checking for updates...");

    let client = download_client()?;
    let latest_version = match fetch_latest_version(&client).await? {
        Some(version) => version,
        None => {
            output::info("No releases available.");
            return Ok(());
        }
    };

    output::info(&format!("Latest version: {latest_version}"));

    if !is_newer_version(&current_version, &latest_version) {
        output::success("You are already running the latest version!");
        return Ok(());
    }

    output::print_line("");
    output::info(&format!(
        "A new version is available: {current_version} -> {latest_version}"
    ));

    if !confirm_upgrade(force)? {
        return Ok(());
    }

    let binary_data = download_and_verify(&client, &latest_version, platform).await?;
    install_in_place(&binary_data)?;

    output::print_line("");
    output::success(&format!(
        "Upgraded oak from {current_version} to {latest_version}"
    ));
    if let Some(hint) = crate::commands::skill::upgrade_hint() {
        output::info(&hint);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_upgrade_leaves_only_the_new_binary() {
        for windows in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let exe = temp.path().join("oak.exe");
            fs::write(&exe, "old").unwrap();
            // What an upgrade on Windows leaves until the next one.
            fs::write(temp.path().join("oak.old"), "older").unwrap();
            install_over(&exe, b"new", windows).unwrap();
            assert_eq!(fs::read(&exe).unwrap(), b"new");
            assert_eq!(names(temp.path()), ["oak.exe"]);
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
    }

    /// Another `oak` can still run the binary the last upgrade moved aside. A
    /// folder of that name stands in for a file that can't be deleted.
    #[test]
    fn an_upgrade_on_windows_works_while_the_last_backup_is_in_use() {
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join("oak.exe");
        fs::write(&exe, "old").unwrap();
        fs::create_dir(temp.path().join("oak.old")).unwrap();
        fs::write(temp.path().join("oak.old/in-use"), "").unwrap();
        install_over(&exe, b"new", true).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert!(temp.path().join("oak.old/in-use").exists());
    }

    // A manifest signed with `ssh-keygen -Y sign -n oak-cli-release` by a
    // throwaway (non-hardware) Ed25519 key; `binary` is the payload it lists
    // for darwin-arm64.
    const TEST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDmjDd/AVsbhdlxagnaBbXjk61r+ogVbRRfaJdQA9Kzm test";

    fn fixture() -> (String, String) {
        (
            include_str!("upgrade/test-manifest.txt").to_string(),
            include_str!("upgrade/test-manifest.txt.sig").to_string(),
        )
    }

    #[test]
    fn without_a_terminal_the_way_to_say_yes_is_named() {
        assert!(confirm_upgrade(true).unwrap());
        // Tests run with no terminal to ask on.
        let error = confirm_upgrade(false).unwrap_err();
        assert!(error.to_string().contains("oak upgrade --yes"), "{error}");
    }

    #[test]
    fn a_folder_that_cant_be_written_is_named() {
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let error = cannot_replace(std::path::Path::new("/opt/tools/oak"), denied());
        let said = error.to_string();
        assert!(said.contains("can't write to /opt/tools,"), "{said}");
    }

    #[test]
    fn accepts_a_signed_manifest_and_its_binary() {
        let (manifest, sig) = fixture();
        verify_release(
            &manifest,
            &sig,
            "v9.9.9",
            "darwin-arm64",
            b"binary\n",
            &[TEST_KEY],
        )
        .expect("a genuine signature and binary must verify");
    }

    #[test]
    fn rejects_a_binary_the_manifest_doesnt_list() {
        let (manifest, sig) = fixture();
        assert!(verify_release(
            &manifest,
            &sig,
            "v9.9.9",
            "darwin-arm64",
            b"tampered",
            &[TEST_KEY]
        )
        .is_err());
        assert!(verify_release(
            &manifest,
            &sig,
            "v9.9.9",
            "linux-x86_64",
            b"binary\n",
            &[TEST_KEY]
        )
        .is_err());
    }

    #[test]
    fn rejects_other_signers_versions_and_edits() {
        let (manifest, sig) = fixture();
        assert!(
            verify_release(&manifest, &sig, "v9.9.9", "darwin-arm64", b"binary\n", &[]).is_err()
        );
        assert!(verify_release(
            &manifest,
            &sig,
            "v9.9.8",
            "darwin-arm64",
            b"binary\n",
            &[TEST_KEY]
        )
        .is_err());
        let edited = manifest.replace("v9.9.9", "v9.9.9 ");
        assert!(verify_release(
            &edited,
            &sig,
            "v9.9.9",
            "darwin-arm64",
            b"binary\n",
            &[TEST_KEY]
        )
        .is_err());
        assert!(verify_release(
            &manifest,
            "not a signature",
            "v9.9.9",
            "darwin-arm64",
            b"binary\n",
            &[TEST_KEY]
        )
        .is_err());
    }

    #[test]
    fn reads_the_latest_version() {
        assert_eq!(
            parse_latest_version(r#"{"version":"v0.106.0"}"#).unwrap(),
            "v0.106.0"
        );
        // Fields a newer server adds are ignored.
        assert_eq!(
            parse_latest_version(r#"{"version":"v0.107.0","promoted_at":"2026-11-01T00:00:00Z"}"#)
                .unwrap(),
            "v0.107.0"
        );
    }

    #[test]
    fn rejects_malformed_latest_responses() {
        assert!(parse_latest_version("<html>").is_err());
        assert!(parse_latest_version(r#"{"error":"No releases found"}"#).is_err());
        assert!(parse_latest_version(r#"{"version":""}"#).is_err());
    }
}
