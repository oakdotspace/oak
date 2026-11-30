//! Open a URL or file with the system's default handler (`open` on macOS,
//! `xdg-open` and friends elsewhere on Unix, the URL protocol handler on
//! Windows). Fails when no opener exists or the opener exits non-zero, so
//! callers can fall back to printing the URL.

use std::io;
use std::process::{Command, Stdio};

pub fn that(target: impl AsRef<std::ffi::OsStr>) -> io::Result<()> {
    let target = target.as_ref();
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no program to open it with");
    for (program, args) in openers() {
        let status = Command::new(program)
            .args(*args)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status();
        match status {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last_error = io::Error::other(format!("{program} exited with {status}")),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

#[cfg(target_os = "macos")]
fn openers() -> &'static [(&'static str, &'static [&'static str])] {
    &[("open", &[])]
}

// rundll32 rather than `cmd /c start`, which reads `&` in a URL as a command
// separator.
#[cfg(windows)]
fn openers() -> &'static [(&'static str, &'static [&'static str])] {
    &[("rundll32", &["url.dll,FileProtocolHandler"])]
}

// xdg-open first; gio for desktops without it; wslview for WSL, where the
// browser is on the Windows side.
#[cfg(not(any(target_os = "macos", windows)))]
fn openers() -> &'static [(&'static str, &'static [&'static str])] {
    &[("xdg-open", &[]), ("gio", &["open"]), ("wslview", &[])]
}
