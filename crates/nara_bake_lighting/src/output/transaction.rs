use std::{
    io,
    path::{Path, PathBuf},
};

pub(super) use nara_core::fs::journal::optional_not_found as optional;
use nara_core::fs::journal::{JournalOp, JournalSpec, JournaledDirCommit, PendingJournal};

use super::{
    AssetId, BakeError, SourceDirectory, StagedSourceFile, filename, freshness_filename, invalid,
    io_at, stage,
};

// Keep the lighting bake journal distinct from the NBP1 scene boot index.
const MAGIC: &[u8; 4] = b"NBL1";
const FILES: usize = 3;

pub(super) struct BundleSlot<'a, 'dir, 'spec> {
    pending: &'a mut PendingJournal<'dir, 'spec>,
    stage: StagedSourceFile<'dir>,
    index: usize,
    name: &'a str,
}
impl BundleSlot<'_, '_, '_> {
    pub(super) fn publish(&mut self, name: &str, replace: bool) -> io::Result<()> {
        if self.name != name {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.pending.publish(self.index, &mut self.stage, replace)
    }
}

pub(super) struct Bundle<'a> {
    directory: &'a SourceDirectory,
    paths: [PathBuf; FILES],
    names: [String; FILES],
    backups: [String; FILES],
    pending: String,
}

impl<'a> Bundle<'a> {
    pub(super) fn new(directory: &'a SourceDirectory, scene: &Path, baked: AssetId) -> Self {
        let paths = [
            scene.with_extension("nscn.meta"),
            scene.with_file_name(freshness_filename(baked)),
            scene.to_owned(),
        ];
        let names = paths.each_ref().map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned()
        });
        Self {
            directory,
            paths,
            names,
            backups: std::array::from_fn(|index| format!(".{baked}.bake-backup-{index}")),
            pending: format!(".{baked}.bake-pending"),
        }
    }

    fn entries(&self) -> [(&str, &str); FILES] {
        std::array::from_fn(|index| (self.names[index].as_str(), self.backups[index].as_str()))
    }

    fn with_journal<T>(
        &self,
        run: impl FnOnce(JournaledDirCommit<'a, '_>) -> Result<T, BakeError>,
    ) -> Result<T, BakeError> {
        let entries = self.entries();
        let spec = JournalSpec {
            magic: MAGIC,
            pending_name: &self.pending,
            entries: &entries,
            public_backups: true,
            record_next_digests: false,
        };
        run(JournaledDirCommit::new(self.directory, spec))
    }

    pub(super) fn has_pending(&self) -> Result<bool, BakeError> {
        self.with_journal(|journal| {
            journal
                .has_pending()
                .map_err(self.journal_error("open the bake recovery record"))
        })
    }

    pub(super) fn recover(&self) -> Result<(), BakeError> {
        self.with_journal(|journal| {
            journal.recover_with(|op, index, error| self.map_journal_io(op, index, error))
        })
    }

    pub(super) fn publish(
        &self,
        bytes: [&[u8]; FILES],
        existing: bool,
        mut publish: impl FnMut(&mut BundleSlot<'_, '_, '_>, &str, bool) -> io::Result<()>,
    ) -> Result<(), BakeError> {
        let entries = self.entries();
        let spec = JournalSpec {
            magic: MAGIC,
            pending_name: &self.pending,
            entries: &entries,
            public_backups: true,
            record_next_digests: false,
        };
        let journal = JournaledDirCommit::new(self.directory, spec);
        let mut pending = self.begin_with_journal(&journal, existing)?;
        let mut published = 0;
        let result = self
            .paths
            .iter()
            .zip(bytes)
            .enumerate()
            .try_for_each(|(index, (path, bytes))| {
                let replace = pending.previous()[index].is_some();
                let name = filename(path)?;
                let mut slot = BundleSlot {
                    pending: &mut pending,
                    index,
                    name,
                    stage: stage(self.directory, path, bytes)?,
                };
                publish(&mut slot, name, replace)
                    .map_err(io_at(path, "publish the baked output"))?;
                published += 1;
                Ok(())
            })
            .and_then(|()| self.sync());
        if let Err(error) = result {
            pending
                .rollback_prefix_with(published, |op, index, io_error| {
                    self.map_journal_io(op, index, io_error)
                })
                .and_then(|()| {
                    pending
                        .finish_with(|op, index, io_error| self.map_journal_io(op, index, io_error))
                })
                .map_err(|rollback| {
                    invalid(format!("{error}. Bake rollback failed ({rollback})"))
                })?;
            return Err(error);
        }
        pending.finish_with(|op, index, io_error| self.map_journal_io(op, index, io_error))
    }

    fn begin_with_journal<'spec>(
        &self,
        journal: &JournaledDirCommit<'a, 'spec>,
        existing: bool,
    ) -> Result<PendingJournal<'a, 'spec>, BakeError> {
        journal.begin_with(
            None,
            |index, exists| {
                // An existing bundle can predate its freshness manifest.
                if (exists && !existing) || (!exists && existing && index != 1) {
                    return Err(invalid(format!(
                        "baked output changed before publication at {}",
                        self.paths[index].display()
                    )));
                }
                Ok(())
            },
            |op, index, error| self.map_journal_io(op, index, error),
        )
    }

    fn sync(&self) -> Result<(), BakeError> {
        self.directory
            .sync_entries()
            .map_err(io_at(&self.paths[2], "sync the bake output directory"))
    }

    fn journal_error(&self, operation: &'static str) -> impl FnOnce(io::Error) -> BakeError + '_ {
        move |error| io_at(&self.paths[2].with_file_name(&self.pending), operation)(error)
    }

    fn map_journal_io(&self, op: JournalOp, index: Option<usize>, error: io::Error) -> BakeError {
        match op {
            JournalOp::OpenJournal => self.journal_error("open the bake recovery record")(error),
            JournalOp::StageJournal => self.journal_error("stage the bake recovery record")(error),
            JournalOp::WriteJournal => self.journal_error("write the bake recovery record")(error),
            JournalOp::ReadJournal => self.journal_error("read the bake recovery record")(error),
            JournalOp::PublishJournal => {
                self.journal_error("publish the bake recovery record")(error)
            }
            JournalOp::RemoveJournal => {
                self.journal_error("remove the bake recovery record")(error)
            }
            JournalOp::OpenTarget => io_at(
                &self.paths[index.unwrap_or(2)],
                "open the previous baked output",
            )(error),
            JournalOp::BackupTarget => {
                io_at(&self.paths[index.unwrap_or(2)], "back up the baked output")(error)
            }
            JournalOp::RestoreTarget => io_at(
                &self.paths[index.unwrap_or(2)],
                "restore the previous baked output",
            )(error),
            JournalOp::RemoveBackup => {
                let backup = &self.backups[index.unwrap_or(0)];
                io_at(
                    &self.paths[2].with_file_name(backup),
                    "remove the bake backup",
                )(error)
            }
            JournalOp::SyncDirectory => {
                io_at(&self.paths[2], "sync the bake output directory")(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nara_cook::{baked_scene::SceneFreshness, delivery::cook_project, process::ProjectTrust};
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    use super::*;
    use crate::{BakeLightingOptions, BakedLightingScene, bake_project_lighting};

    const AUTHORED: &str = "0193a100-1111-7000-8000-000000000001";

    fn fixture() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let mut scene = SceneDocument::new(AUTHORED.parse().unwrap());
        scene.entities.push(SceneEntity::new(
            "0193a100-1111-7000-8000-000000000002".parse().unwrap(),
            "Fixture",
        ));
        scene.write(assets.join("level.scene.ron")).unwrap();
        fs::write(
            assets.join("level.scene.ron.meta"),
            format!(r#"AssetMeta(id: "{AUTHORED}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
        select(project.path(), AUTHORED);
        project
    }

    fn select(project: &Path, id: impl std::fmt::Display) {
        fs::write(project.join("nara.toml"), format!(
            "[project]\nname = 'Transaction'\nversion = '0.1.0'\n[delivery]\nscenes = ['{id}']\n"
        )).unwrap();
    }

    fn bake(project: &Path) -> BakedLightingScene {
        let report = bake_project_lighting(
            project,
            &BakeLightingOptions {
                samples: 1,
                ..Default::default()
            },
            || false,
        );
        assert!(report.ok, "{:?}", report.diagnostics);
        let [scene] = report.scenes.try_into().unwrap();
        scene
    }

    fn assert_delivers_fresh(project: &Path, baked: AssetId) {
        select(project, baked);
        let cooked = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        assert_eq!(cooked.delivery_scenes[0].entry_uuid, baked);
        assert_eq!(cooked.delivery_scenes[0].freshness, SceneFreshness::Fresh);
    }

    #[test]
    fn failed_manifest_or_scene_publish_restores_the_previous_bundle() {
        let project = fixture();
        let root = project.path();
        let baked = bake(root);
        let path = root.join(baked.output);
        let parent = path.parent().unwrap();
        let directory = SourceDirectory::open_root(parent).unwrap();
        let bundle = Bundle::new(&directory, &path, baked.baked_asset_id);
        let read_bundle = || bundle.paths.each_ref().map(|path| fs::read(path).unwrap());
        let original = read_bundle();
        for failed_step in [1, 2] {
            let failed_path = &bundle.paths[failed_step];
            let error = bundle
                .publish(
                    [b"new sidecar", b"new manifest", b"new scene"],
                    true,
                    |file, name, replace| {
                        if failed_path.file_name().unwrap() == name {
                            return Err(io::Error::other("injected publish failure"));
                        }
                        file.publish(name, replace)
                    },
                )
                .unwrap_err();
            assert!(matches!(error, BakeError::Io { path, source, .. }
                if path == *failed_path && source.to_string() == "injected publish failure"));
            assert_eq!(read_bundle(), original);
            assert_eq!(fs::read_dir(parent).unwrap().count(), FILES);
            assert_delivers_fresh(root, baked.baked_asset_id);
        }
    }

    #[test]
    fn interrupted_first_publish_is_recovered_on_retry() {
        for published in 1..FILES {
            let project = fixture();
            let root = project.path();
            let baked = crate::output::baked_id(AUTHORED.parse().unwrap()).unwrap();
            let parent = root.join("assets/baked-lighting").join(baked.to_string());
            fs::create_dir_all(&parent).unwrap();
            let path = parent.join(format!("{baked}.nscn"));
            let directory = SourceDirectory::open_root(&parent).unwrap();
            let bundle = Bundle::new(&directory, &path, baked);
            let entries = bundle.entries();
            let spec = JournalSpec {
                magic: MAGIC,
                pending_name: &bundle.pending,
                entries: &entries,
                public_backups: true,
                record_next_digests: false,
            };
            let journal = JournaledDirCommit::new(&directory, spec);
            let mut pending = bundle.begin_with_journal(&journal, false).unwrap();
            assert!(
                fs::read(parent.join(&bundle.pending))
                    .unwrap()
                    .starts_with(b"NBL1")
            );
            for (i, path) in bundle.paths[..published].iter().enumerate() {
                pending
                    .publish(
                        i,
                        &mut stage(&directory, path, b"partial first bake").unwrap(),
                        false,
                    )
                    .unwrap();
            }
            bundle.sync().unwrap();
            drop(pending);

            assert!(bundle.has_pending().unwrap());
            assert_eq!(bake(root).baked_asset_id, baked);
            assert_eq!(fs::read_dir(&parent).unwrap().count(), FILES);
            assert_delivers_fresh(root, baked);
        }
    }
}
