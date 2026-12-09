//! Build script: stamps the git SHA and target into `fq-cas --version`,
//! which prints `fq-cas <semver> (<sha> <target>)` as `fq` and `fqd` do
//! (mirrors fq-cli/build.rs), so the release bundle's store CLI says
//! which build it is (#1185). A "-dirty" suffix marks an unclean tree.
//! Degrades to "unknown" when git or the `.git` directory is unavailable
//! (e.g. building from a crate tarball).

use std::process::Command;

fn main() {
    let sha = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let dirty = git(&["status", "--porcelain"])
        .map(|out| !out.is_empty())
        .unwrap_or(false);
    let sha = if dirty { format!("{sha}-dirty") } else { sha };
    let semver = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let target = std::env::var("TARGET").unwrap_or_default();

    println!("cargo:rustc-env=FQ_VERSION_LONG={semver} ({sha} {target})");

    // Re-run when HEAD moves, not on every source edit.
    if let Some(git_dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={git_dir}/HEAD");
    }
}

/// Run `git <args>` and return trimmed stdout, or `None` on any failure.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
