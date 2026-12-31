//! Cleanup under the exclusive Cook lock, before rollback or after commit.

use std::{collections::BTreeSet, io};

use nara_asset::{
    cooked::{ASSET_BUILD_MANIFEST, AssetBuildManifest},
    source::SourceDirectory,
};
use nara_core::fs::{
    FileIdentity,
    journal::{JournaledDirCommit, optional_not_found as optional},
};

use super::COOK_JOURNAL;

// This guard lives inside the exclusive Cook lock through the manifest commit.
// Keeping identities instead of handles avoids exhausting file descriptors on large cooks.
pub(super) struct PendingPacks<'a> {
    pub(super) state: &'a SourceDirectory,
    pub(super) directory: &'a SourceDirectory,
    pub(super) created: Vec<(String, FileIdentity)>,
}

impl PendingPacks<'_> {
    pub(super) fn committed(mut self) {
        self.created.clear();
    }

    fn active(&self) -> io::Result<BTreeSet<String>> {
        let Some(mut file) = optional(self.state.open_file(ASSET_BUILD_MANIFEST))? else {
            return Ok(BTreeSet::new());
        };
        let bytes = nara_core::vfs::read_bounded(
            &mut file,
            nara_asset::cooked::MAX_ASSET_BUILD_MANIFEST_BYTES,
        )?;
        let manifest = AssetBuildManifest::decode(&bytes).map_err(io::Error::other)?;
        Ok(pack_names(&manifest))
    }
}

impl Drop for PendingPacks<'_> {
    fn drop(&mut self) {
        if self.created.is_empty()
            || !matches!(
                JournaledDirCommit::new(self.state, COOK_JOURNAL).has_pending(),
                Ok(false)
            )
        {
            return;
        }
        // A failed finish can leave a committed manifest. A new file may also
        // have repaired a missing pack from the previous generation.
        let Ok(active) = self.active() else { return };
        // Drop cannot report I/O failures. Leave uncertain entries for a later
        // successful Cook, and never remove a replacement by name alone.
        for (name, identity) in &self.created {
            if !active.contains(name) {
                let _ = remove_pack(self.directory, name, Some(*identity));
            }
        }
        let _ = self.directory.sync_entries();
    }
}

fn pack_names(manifest: &AssetBuildManifest) -> BTreeSet<String> {
    std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .map(|segment| format!("{}.npak", segment.digest.to_hex()))
        .collect()
}

/// Collection happens after commit. Keep a bounded summary so a directory
/// full of locked packs cannot flood the delivery diagnostics.
#[derive(Default)]
pub(super) struct PruneReport {
    failures: usize,
    first_error: Option<io::Error>,
}

impl PruneReport {
    fn record(&mut self, error: io::Error) {
        self.failures += 1;
        self.first_error.get_or_insert(error);
    }

    pub(super) fn warning(self) -> Option<crate::diagnostics::Diagnostic> {
        let error = self.first_error?;
        Some(crate::diagnostics::Diagnostic::warning(
            "nara.delivery.pack_cleanup",
            "cook",
            format!(
                "Cook published successfully. Obsolete pack cleanup reported {} error(s). First error: {error}",
                self.failures
            ),
        ))
    }
}

pub(super) fn prune_packs(
    directory: &mut SourceDirectory,
    manifest: &AssetBuildManifest,
) -> PruneReport {
    let mut report = PruneReport::default();
    let mut entries = match directory.read_dir() {
        Ok(entries) => entries,
        Err(error) => {
            report.record(error);
            return report;
        }
    };
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let active = pack_names(manifest);
    for entry in entries.into_iter().filter(|entry| !entry.is_dir) {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if let Some(digest) = name.strip_suffix(".npak")
            && digest.len() == 64
            && digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && !active.contains(name)
            && let Err(error) = remove_pack(directory, name, None)
        {
            // Readers can still hold an old file. The next Cook will retry it.
            report.record(io::Error::new(error.kind(), format!("{name}: {error}")));
        }
    }
    if let Err(error) = directory.sync_entries() {
        report.record(error);
    }
    report
}

fn remove_pack(
    directory: &SourceDirectory,
    name: &str,
    expected: Option<FileIdentity>,
) -> io::Result<()> {
    if let Some(mut file) = optional(directory.open_publish_file(name))? {
        if let Some(expected) = expected
            && FileIdentity::of(file.file())? != expected
        {
            return Ok(());
        }
        file.remove()?;
    }
    Ok(())
}

#[test]
fn rollback_preserves_replacements_and_packs_with_an_unreadable_manifest() {
    let root = tempfile::tempdir().unwrap();
    let state = SourceDirectory::open_root(root.path()).unwrap();
    let directory = state.ensure_dir("packs").unwrap();
    let packs = root.path().join("packs");
    let pending = || {
        let mut created = Vec::new();
        for name in ["one.npak", "two.npak"] {
            std::fs::write(packs.join(name), b"original").unwrap();
            let identity = FileIdentity::of(&directory.open_file(name).unwrap()).unwrap();
            created.push((name.to_owned(), identity));
        }
        PendingPacks {
            state: &state,
            directory: &directory,
            created,
        }
    };
    let guard = pending();
    std::fs::rename(packs.join("one.npak"), packs.join("moved")).unwrap();
    std::fs::write(packs.join("one.npak"), b"replacement").unwrap();
    drop(guard);
    assert_eq!(
        std::fs::read(packs.join("one.npak")).unwrap(),
        b"replacement"
    );
    assert!(!packs.join("two.npak").exists());

    let guard = pending();
    std::fs::write(root.path().join(ASSET_BUILD_MANIFEST), b"truncated").unwrap();
    drop(guard);
    assert!(packs.join("two.npak").is_file());
}
