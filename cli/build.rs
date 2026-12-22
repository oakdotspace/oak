//! Windows gives a program's main thread 1 MiB of stack, where macOS and
//! Linux give 8. Parsing the full command tree needs more than 1 in a debug
//! build, so ask the linker for the same 8 everywhere.

// Cargo reads a build script's instructions from its stdout.
#[allow(clippy::disallowed_macros)]
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    } else {
        println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608");
    }
}
