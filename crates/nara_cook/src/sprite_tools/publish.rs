//! Each sprite operation publishes into one directory. The locked plan records
//! the journal's dynamic slot order even if the next request packs different pages.
use nara_core::fs::{
    SafeDir, StagedFile,
    journal::{JournalOutcome, JournalSpec, JournaledDirCommit, optional_not_found},
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

// One page per sprite in up to four layers plus the manifest.
const MAX_TARGETS: usize = crate::sprite_atlas::MAX_SPRITES * 4 + 1;
const MAX_PLAN_BYTES: usize = MAX_TARGETS * 512;
const PLAN: &str = ".nara-sprite-plan";
const STAGE: &str = ".nara-sprite-stage-";
const PENDING: &str = ".nara-sprite-pending";

#[derive(serde::Serialize, serde::Deserialize)]
struct Plan {
    #[serde(deserialize_with = "read_targets")]
    sprite_targets: Vec<String>,
}

// A short JSON element can otherwise expand into a full String for each slot
// before a post-deserialization length check gets a chance to run.
fn read_targets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    struct Targets;
    impl<'de> serde::de::Visitor<'de> for Targets {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX_TARGETS} sprite targets")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut targets = Vec::new();
            while let Some(name) = seq.next_element()? {
                if targets.len() == MAX_TARGETS {
                    return Err(serde::de::Error::invalid_length(MAX_TARGETS + 1, &self));
                }
                targets.push(name);
            }
            Ok(targets)
        }
    }
    deserializer.deserialize_seq(Targets)
}

impl Plan {
    fn validate(&self) -> io::Result<()> {
        if self.sprite_targets.is_empty() || self.sprite_targets.len() > MAX_TARGETS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid sprite target count",
            ));
        }
        Ok(())
    }
    fn entries(&self) -> Vec<(String, String)> {
        self.sprite_targets
            .iter()
            .enumerate()
            .map(|(i, name)| (name.clone(), format!(".nara-sprite-{i}.bak")))
            .collect()
    }

    fn record<'a>(&self, dir: &'a SafeDir) -> io::Result<StagedFile<'a>> {
        let mut file = dir.stage_file(false)?;
        file.try_lock()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_PLAN_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        file.file().write_all(&bytes)?;
        file.file().sync_all()?;
        file.publish(PLAN, false)?;
        Ok(file)
    }
}

fn spec<'a>(entries: &'a [(&'a str, &'a str)]) -> JournalSpec<'a> {
    JournalSpec {
        magic: b"NSP1",
        pending_name: PENDING,
        entries,
        public_backups: true,
        record_next_digests: true,
    }
}

fn recover(dir: &mut SafeDir) -> io::Result<()> {
    if optional_not_found(dir.file_entry(PLAN))?.is_none() {
        return Ok(());
    }
    let listing = dir.read_dir()?;
    let Some(mut file) = optional_not_found(dir.open_publish_file(PLAN))? else {
        return Ok(());
    };
    file.try_lock()?;
    let bytes = nara_core::vfs::read_bounded(file.file(), MAX_PLAN_BYTES)?;
    let plan: Plan = serde_json::from_slice(&bytes)?;
    plan.validate()?;
    let entries = plan.entries();
    let slots: Vec<_> = entries
        .iter()
        .map(|(name, backup)| (name.as_str(), backup.as_str()))
        .collect();
    if let JournalOutcome::CleanupPending(error) =
        JournaledDirCommit::new(dir, spec(&slots)).recover_outcome_with(|_, _, e| e)?
    {
        return Err(error);
    }
    // The plan lock spans all staging. A killed writer cannot drop its remaining
    // StagedFiles, so reclaim only sprite temporaries with SafeDir's random suffix.
    for entry in listing {
        if let Some(name) = entry.name.to_str()
            && name
                .strip_prefix(STAGE)
                .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            && let Some(temp) = optional_not_found(dir.open_publish_file(name))?
        {
            temp.remove()?;
        }
    }
    file.remove()?;
    dir.sync_entries()
}

pub(super) fn recover_before_scan(dir: &mut SafeDir, dry_run: bool) -> io::Result<()> {
    if dry_run {
        if optional_not_found(dir.file_entry(PLAN))?.is_some() {
            return Err(io::Error::other(
                "atlas publication requires recovery before preview",
            ));
        }
        Ok(())
    } else {
        recover(dir)
    }
}

pub(super) fn publish(
    files: &[(PathBuf, Vec<u8>)],
    overwrite: bool,
    expected: Option<&SafeDir>,
    prior: Option<&super::PriorAtlas>,
) -> io::Result<()> {
    publish_with(files, overwrite, expected, prior, |_| Ok(()))
}

fn publish_with(
    files: &[(PathBuf, Vec<u8>)],
    overwrite: bool,
    expected: Option<&SafeDir>,
    prior: Option<&super::PriorAtlas>,
    mut before_publish: impl FnMut(usize) -> io::Result<()>,
) -> io::Result<()> {
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    for (path, bytes) in files {
        let root = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(io::ErrorKind::InvalidInput)?;
        groups
            .entry(root)
            .or_default()
            .push((name, Some(bytes.as_slice())));
    }
    for (root, mut group) in groups {
        nara_core::vfs::reject_link_components(root)?;
        if expected.is_none() {
            fs::create_dir_all(root)?;
        }
        let mut dir = SafeDir::open_root(root)?;
        if let Some(expected) = expected
            && !dir.is_same_directory(expected)?
        {
            return Err(io::Error::other(
                "sprite output directory was replaced during packing",
            ));
        }
        recover(&mut dir)?;
        if let Some(prior) = prior
            && overwrite
        {
            // Keep the manifest last, including on rollback. Absent digests
            // record retirements in the same journal as page replacements.
            let manifest = group.pop().ok_or(io::ErrorKind::InvalidInput)?;
            let pages: std::collections::BTreeSet<_> =
                group.iter().map(|&(name, _)| name).collect();
            for name in &prior.pages {
                if !pages.contains(name.as_str()) {
                    group.push((name.as_str(), None));
                }
            }
            group.push(manifest);
        }
        let plan = Plan {
            sprite_targets: group.iter().map(|&(name, _)| name.to_owned()).collect(),
        };
        plan.validate()?;
        let entries = plan.entries();
        let slots: Vec<_> = entries
            .iter()
            .map(|(name, backup)| (name.as_str(), backup.as_str()))
            .collect();
        let journal = JournaledDirCommit::new(&dir, spec(&slots));
        if journal.has_pending()? {
            return Err(io::Error::other("missing sprite recovery plan"));
        }
        for &(name, backup) in &slots {
            if (optional_not_found(dir.file_entry(name))?.is_some() && !overwrite)
                || optional_not_found(dir.file_entry(backup))?.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    root.join(name).display().to_string(),
                ));
            }
        }
        let marker = plan.record(&dir)?;
        let result = (|| {
            dir.sync_entries()?;
            let mut staged = Vec::with_capacity(group.len());
            let mut next = Vec::with_capacity(group.len());
            for (_, bytes) in group {
                let Some(bytes) = bytes else {
                    staged.push(None);
                    next.push(None);
                    continue;
                };
                let mut file = dir.stage_file_with_prefix(STAGE, true)?;
                file.file().write_all(bytes)?;
                file.file().sync_all()?;
                staged.push(Some(file));
                next.push(Some(blake3::hash(bytes)));
            }
            let pending = journal.begin_with(
                Some(&next),
                |_, exists| {
                    if exists && !overwrite {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                    Ok(())
                },
                |_, _, e| e,
            )?;
            if let Some(expected) = prior.and_then(|atlas| atlas.manifest_hash)
                && pending.previous().last() != Some(&Some(expected))
            {
                pending.finish()?;
                return Err(io::Error::other("atlas manifest changed during packing"));
            }
            // Withdraw the old manifest before replacing any referenced page.
            // Planned recovery restores pages first and the manifest last.
            if slots.len() > 1 && pending.previous().last().is_some_and(Option::is_some) {
                dir.open_publish_file(slots[slots.len() - 1].0)?.remove()?;
                dir.sync_entries()?;
            }
            for (i, (file, &(name, _))) in staged.into_iter().zip(&slots).enumerate() {
                if i > 0 && i + 1 == slots.len() {
                    dir.sync_entries()?;
                }
                let apply = || match file {
                    Some(mut file) => file.publish(name, overwrite),
                    None => {
                        if let Some(old) = optional_not_found(dir.open_publish_file(name))? {
                            old.remove()?;
                        }
                        Ok(())
                    }
                };
                if let Err(error) = before_publish(i).and_then(|()| apply()) {
                    if overwrite {
                        pending.rollback_planned()?;
                    } else {
                        // Leave a concurrent creator's conflicting file intact.
                        pending.rollback_prefix_with(i, |_, _, e| e)?;
                    }
                    pending.finish()?;
                    return Err(error);
                }
            }
            // The final rename is the commit point. If syncing it fails, hide
            // the manifest again before restoring the previously durable set.
            if let Err(error) = dir.sync_entries() {
                if slots.len() > 1 {
                    dir.open_publish_file(slots[slots.len() - 1].0)?.remove()?;
                }
                pending.rollback_planned()?;
                pending.finish()?;
                return Err(error);
            }
            // All targets are durable. Recovery recognizes their recorded digests
            // and retries cleanup if finish was interrupted.
            pending
                .finish_outcome_with(|_, _, e| e)
                .or_else(|_| journal.recover_outcome_with(|_, _, e| e))
        })();
        match &result {
            // The next publisher needs this plan to discover every leftover backup.
            Ok(JournalOutcome::CleanupPending(_)) => continue,
            Err(_) => {
                if let JournalOutcome::CleanupPending(error) =
                    journal.recover_outcome_with(|_, _, e| e)?
                {
                    return Err(error);
                }
            }
            Ok(JournalOutcome::Complete) => {}
        }
        marker.remove()?;
        dir.sync_entries()?;
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn snapshot(path: &Path) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
        fs::read_dir(path)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect()
    }

    #[test]
    fn rejects_excess_recovery_slots_before_processing_any_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = Plan {
            sprite_targets: vec!["a".into(); MAX_TARGETS + 1],
        };
        fs::write(tmp.path().join(PLAN), serde_json::to_vec(&plan).unwrap()).unwrap();
        let mut dir = SafeDir::open_root(tmp.path()).unwrap();
        assert_eq!(
            recover(&mut dir).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(tmp.path().join(PLAN).exists());
    }

    #[test]
    fn replaced_output_directory_cannot_inherit_generated_page_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("atlas");
        fs::create_dir(&path).unwrap();
        let original = SafeDir::open_root(&path).unwrap();
        fs::rename(&path, tmp.path().join("prior")).unwrap();
        fs::create_dir(&path).unwrap();
        let file = path.join("a_page0.png");
        fs::write(&file, b"original artwork").unwrap();
        assert!(publish(&[(file.clone(), vec![1])], true, Some(&original), None).is_err());
        assert_eq!(fs::read(file).unwrap(), b"original artwork");
    }

    #[test]
    fn durable_sprite_keeps_dynamic_plan_until_backup_cleanup_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let blocker = path.join(".nara-sprite-0.bak");
        let file = path.join("new.png");
        publish_with(&[(file.clone(), vec![42])], true, None, None, |_| {
            fs::create_dir(&blocker)
        })
        .unwrap();
        assert_eq!(fs::read(&file).unwrap(), [42]);
        let mut dir = SafeDir::open_root(path).unwrap();
        assert!(recover(&mut dir).is_err());
        assert!(path.join(PLAN).exists());
        fs::remove_dir(&blocker).unwrap();
        recover(&mut dir).unwrap();
        assert!(!path.join(PLAN).exists());
        assert_eq!(fs::read(file).unwrap(), [42]);
    }

    #[test]
    fn conflict_on_last_target_leaves_earlier_slots_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        fs::write(path.join("a.json"), b"existing").unwrap();
        let before = snapshot(path);
        let files = [
            (path.join("a_page0.png"), vec![1]),
            (path.join("a.json"), vec![2]),
        ];
        let error =
            publish_with(&files, false, None, None, |_| panic!("unexpected publish")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(snapshot(path), before);
    }

    #[test]
    fn failed_page_or_manifest_restores_entire_directory() {
        for overwrite in [false, true] {
            for fail in [1, 2, 3] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path();
                let files = ["a_page0.png", "a_page1.png", "a_page2.png", "a.json"]
                    .map(|name| (path.join(name), name.as_bytes().to_vec()));
                fs::write(path.join("keep"), b"unrelated").unwrap();
                if overwrite {
                    for i in [0, 1, 3] {
                        fs::write(&files[i].0, [i as u8, 42]).unwrap();
                    }
                }
                let before = snapshot(path);
                let error = publish_with(&files, overwrite, None, None, |i| {
                    assert!(!files[3].0.exists());
                    if i == fail {
                        return Err(io::Error::other("injected publication failure"));
                    }
                    Ok(())
                })
                .unwrap_err();
                assert_eq!(error.to_string(), "injected publication failure");
                assert_eq!(snapshot(path), before);
            }
        }
    }

    #[test]
    fn retired_pages_are_backed_up_until_manifest_commit_and_recover_after_interruption() {
        for interrupted in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path();
            for name in ["a_page0.png", "a_page1.png", "a_page0_normal.png", "a.json"] {
                fs::write(path.join(name), name).unwrap();
            }
            let before = snapshot(path);
            let files = [
                (path.join("a_page0.png"), vec![1]),
                (path.join("a.json"), vec![2]),
            ];
            let prior = super::super::PriorAtlas {
                pages: ["a_page0.png", "a_page1.png", "a_page0_normal.png"]
                    .map(str::to_owned)
                    .into(),
                manifest_hash: Some(blake3::hash(b"a.json")),
            };
            let result = std::panic::catch_unwind(|| {
                publish_with(&files, true, None, Some(&prior), |i| {
                    if i == 3 {
                        assert!(!path.join("a_page1.png").exists());
                        assert!(!path.join("a_page0_normal.png").exists());
                        assert!(path.join(".nara-sprite-2.bak").exists());
                        if interrupted {
                            panic!("interrupt before manifest publication");
                        }
                        return Err(io::Error::other("manifest failure"));
                    }
                    Ok(())
                })
            });
            if interrupted {
                assert!(result.is_err());
                assert!(path.join(PENDING).exists());
                recover(&mut SafeDir::open_root(path).unwrap()).unwrap();
            } else {
                assert_eq!(result.unwrap().unwrap_err().to_string(), "manifest failure");
            }
            assert_eq!(snapshot(path), before);
        }
    }

    #[test]
    fn interrupted_transaction_recovers_original_slots_before_a_different_request() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        fs::write(path.join("a_page0.png"), b"old").unwrap();
        fs::write(path.join("a.json"), b"old manifest").unwrap();
        let before = snapshot(path);
        {
            let dir = SafeDir::open_root(path).unwrap();
            let plan = Plan {
                sprite_targets: vec!["a_page0.png".into(), "a_page1.png".into(), "a.json".into()],
            };
            let _marker = plan.record(&dir).unwrap();
            let entries = plan.entries();
            let slots: Vec<_> = entries
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            let _pending = JournaledDirCommit::new(&dir, spec(&slots))
                .begin(Some(&[Some(blake3::hash(b"new")); 3]))
                .unwrap();
            fs::write(
                path.join(format!("{STAGE}{}", "a".repeat(32))),
                b"unpublished",
            )
            .unwrap();
            fs::remove_file(path.join("a.json")).unwrap();
            fs::write(path.join("a_page0.png"), b"new").unwrap();
            fs::write(path.join("a_page1.png"), b"new").unwrap();
        }
        assert!(publish(&[(path.join("a.json"), vec![])], false, None, None).is_err());
        assert_eq!(snapshot(path), before);
    }
    #[cfg(unix)]
    #[test]
    fn sprite_output_rejects_linked_ancestors_before_creating_directories() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = project.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let file = link.join("new/page.png");
        assert!(publish(&[(file, vec![1])], false, None, None).is_err());
        assert!(!outside.path().join("new").try_exists().unwrap());
    }
}
