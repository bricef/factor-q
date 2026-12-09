//! Unit tests for [`super`]. Extracted from the parent module so the
//! file that ships is the file you read (#390); `super::*` keeps the
//! same access it had inline.

use super::*;
use crate::fs::ChunkParams;

#[tokio::test]
async fn read_full_and_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let store = FilesystemStore::with_params(dir.path(), ChunkParams::small());
    let content: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
    let cid = store.put(&content).await.unwrap();

    assert_eq!(read(&store, &cid, None, None).await.unwrap(), content);
    assert_eq!(
        read(&store, &cid, Some(100), Some(50)).await.unwrap(),
        &content[100..150]
    );
    assert_eq!(
        read(&store, &cid, Some(4000), None).await.unwrap(),
        &content[4000..]
    );
    assert!(
        read(&store, &cid, Some(99999), None)
            .await
            .unwrap()
            .is_empty()
    );
}

/// `fq-cas --version` names the release and the commit, as `fq` and
/// `fqd` do — `fq-cas <semver> (<sha> <target>)` — so the bundle's
/// store CLI says which build it is (#1185). The commit is twelve hex
/// digits, or `unknown` outside a git checkout, with `-dirty` for an
/// unclean tree.
#[test]
fn version_names_the_release_and_the_commit() {
    let line = Cli::command().render_long_version();
    let rest = line
        .trim_end()
        .strip_prefix(concat!("fq-cas ", env!("CARGO_PKG_VERSION"), " ("))
        .unwrap_or_else(|| panic!("--version does not name the release: {line:?}"));
    let (sha, target) = rest
        .strip_suffix(')')
        .and_then(|inner| inner.split_once(' '))
        .unwrap_or_else(|| panic!("--version does not name a commit and a target: {line:?}"));
    let hex = sha.strip_suffix("-dirty").unwrap_or(sha);
    assert!(
        hex == "unknown" || (hex.len() == 12 && hex.chars().all(|c| c.is_ascii_hexdigit())),
        "--version names no commit: {line:?}"
    );
    assert!(
        !target.is_empty() && !target.contains(' '),
        "--version names no target: {line:?}"
    );
}
