//! Embeds the commit a binary was built from, as `RECORD_STORE_BUILD_COMMIT`.
//!
//! The version names a release; the commit names the build. Unreleased builds
//! carry the previous release's version, so without the commit a deployment, a
//! backup and a bug report cannot say which code they came from.
//!
//! `RECORD_STORE_BUILD_COMMIT` in the build environment wins: the container and
//! release builds pass it, because their build context has no `.git`. A build
//! from a checkout reads `HEAD`. Anything else reports `unknown` rather than a
//! guess.
//!
//! It also embeds the compiler, as `RECORD_STORE_BUILD_RUSTC`: the version a
//! Dockerfile or workflow names is a claim, and this is what actually ran.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=RECORD_STORE_BUILD_COMMIT");
    let commit = std::env::var("RECORD_STORE_BUILD_COMMIT")
        .ok()
        .filter(|value| is_commit(value))
        .or_else(checkout_head)
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=RECORD_STORE_BUILD_COMMIT={commit}");

    // A different compiler rebuilds the whole crate, this script included, so
    // the value cannot go stale.
    let rustc = compiler_version().unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=RECORD_STORE_BUILD_RUSTC={rustc}");
}

/// The version of the compiler Cargo is building with, as `rustc --version`
/// reports it without the leading `rustc `, for example
/// `1.97.1 (8bab26f4f 2026-07-14)`.
fn compiler_version() -> Option<String> {
    let rustc = std::env::var_os("RUSTC")?;
    let output = Command::new(rustc).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let version = text.trim().strip_prefix("rustc ")?;
    version
        .starts_with(|character: char| character.is_ascii_digit())
        .then(|| version.to_owned())
}

fn checkout_head() -> Option<String> {
    // Rebuild when HEAD moves: HEAD itself, the branch it names, and the packed
    // refs a branch may live in. Only files that exist are named, because a
    // missing one would make every build rerun this script.
    for name in ["HEAD", "packed-refs"] {
        watch(&git(&["rev-parse", "--git-path", name])?);
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch(&git(&["rev-parse", "--git-path", &branch])?);
    }
    git(&["rev-parse", "HEAD"]).filter(|value| is_commit(value))
}

fn watch(path: &str) {
    if Path::new(path).exists() {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").args(arguments).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
        .map(|text| text.trim().to_owned())
}

fn is_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
