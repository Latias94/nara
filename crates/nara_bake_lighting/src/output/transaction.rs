use std::{
    fs::File,
    io::{self, Read as _, Seek as _, Write as _},
    path::{Path, PathBuf},
};

use super::{
    AssetId, BakeError, SourceDirectory, StagedSourceFile, filename, freshness_filename, invalid,
    io_at, stage,
};

const MAGIC: &[u8; 4] = b"NBP1";
const FILES: usize = 3;
type Generation = [Option<blake3::Hash>; FILES];

pub(super) struct Bundle<'a> {
    directory: &'a SourceDirectory,
    paths: [PathBuf; FILES],
    backups: [String; FILES],
    pending: String,
}

impl<'a> Bundle<'a> {
    pub(super) fn new(directory: &'a SourceDirectory, scene: &Path, baked: AssetId) -> Self {
        Self {
            directory,
            paths: [
                scene.with_extension("nscn.meta"),
                scene.with_file_name(freshness_filename(baked)),
                scene.to_owned(),
            ],
            backups: std::array::from_fn(|index| format!(".{baked}.bake-backup-{index}")),
            pending: format!(".{baked}.bake-pending"),
        }
    }

    pub(super) fn has_pending(&self) -> Result<bool, BakeError> {
        optional(self.directory.open_file(&self.pending))
            .map(|file| file.is_some())
            .map_err(self.journal_error("open the bake recovery record"))
    }

    pub(super) fn recover(&self) -> Result<(), BakeError> {
        let Some(mut pending) = optional(self.directory.open_publish_file(&self.pending))
            .map_err(self.journal_error("open the bake recovery record"))?
        else {
            return Ok(());
        };
        let previous = read_generation(pending.file())
            .map_err(self.journal_error("read the bake recovery record"))?;
        self.rollback(&previous)?;
        self.sync()?;
        self.finish(pending)
    }

    pub(super) fn publish(
        &self,
        bytes: [&[u8]; FILES],
        existing: bool,
        mut publish: impl FnMut(&mut StagedSourceFile<'_>, &str, bool) -> io::Result<()>,
    ) -> Result<(), BakeError> {
        let (previous, pending) = self.begin(existing)?;
        let mut published = 0;
        let result = self
            .paths
            .iter()
            .zip(bytes)
            .zip(previous)
            .try_for_each(|((path, bytes), old)| {
                let mut file = stage(self.directory, path, bytes)?;
                publish(&mut file, filename(path)?, old.is_some())
                    .map_err(io_at(path, "publish the baked output"))?;
                published += 1;
                Ok(())
            })
            .and_then(|()| self.sync());
        if let Err(error) = result {
            self.rollback(&previous[..published])
                .and_then(|()| self.sync())
                .and_then(|()| self.finish(pending))
                .map_err(|rollback| {
                    invalid(format!("{error}. Bake rollback failed ({rollback})"))
                })?;
            return Err(error);
        }
        self.finish(pending)
    }

    fn begin(&self, existing: bool) -> Result<(Generation, StagedSourceFile<'a>), BakeError> {
        self.remove_backups()?;
        let mut previous = [None; FILES];
        for (index, ((path, backup), digest)) in self
            .paths
            .iter()
            .zip(&self.backups)
            .zip(&mut previous)
            .enumerate()
        {
            let prior = optional(self.directory.open_file(filename(path)?))
                .map_err(io_at(path, "open the previous baked output"))?;
            // An existing bundle can predate its freshness manifest.
            if (prior.is_some() && !existing) || (prior.is_none() && existing && index != 1) {
                return Err(invalid(format!(
                    "baked output changed before publication at {}",
                    path.display()
                )));
            }
            if let Some(file) = prior {
                *digest = Some(
                    self.backup(file, backup)
                        .map_err(io_at(path, "back up the baked output"))?,
                );
            }
        }
        let mut pending = self
            .directory
            .stage_file(false)
            .map_err(self.journal_error("stage the bake recovery record"))?;
        write_generation(pending.file(), previous)
            .and_then(|()| pending.file().sync_all())
            .map_err(self.journal_error("write the bake recovery record"))?;
        self.sync()?;
        pending
            .publish(&self.pending, false)
            .map_err(self.journal_error("publish the bake recovery record"))?;
        self.sync()?;
        Ok((previous, pending))
    }

    fn backup(&self, mut original: File, name: &str) -> io::Result<blake3::Hash> {
        let mut backup = self.directory.stage_file(true)?;
        io::copy(&mut original, backup.file())?;
        backup.file().sync_all()?;
        backup.file().rewind()?;
        let digest = hash(backup.file())?;
        backup.publish(name, false)?;
        Ok(digest)
    }

    fn rollback(&self, previous: &[Option<blake3::Hash>]) -> Result<(), BakeError> {
        let mut failure = None;
        for (index, expected) in previous.iter().copied().enumerate().rev() {
            let path = &self.paths[index];
            if let Err(error) = self.restore(filename(path)?, &self.backups[index], expected) {
                failure
                    .get_or_insert_with(|| io_at(path, "restore the previous baked output")(error));
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn restore(&self, name: &str, backup: &str, expected: Option<blake3::Hash>) -> io::Result<()> {
        let Some(expected) = expected else {
            return self.remove(name);
        };
        // A prior recovery attempt may have already moved this backup into place.
        if let Some(mut file) = optional(self.directory.open_file(name))?
            && hash(&mut file)? == expected
        {
            return Ok(());
        }
        let mut original = self.directory.open_publish_file(backup)?;
        if hash(original.file())? != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bake backup digest does not match",
            ));
        }
        original.publish(name, true)
    }

    fn finish(&self, pending: StagedSourceFile<'_>) -> Result<(), BakeError> {
        pending
            .remove()
            .map_err(self.journal_error("remove the bake recovery record"))?;
        self.sync()?;
        self.remove_backups()
    }

    fn remove_backups(&self) -> Result<(), BakeError> {
        for backup in &self.backups {
            self.remove(backup).map_err(|error| {
                io_at(
                    &self.paths[2].with_file_name(backup),
                    "remove the bake backup",
                )(error)
            })?;
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        if let Some(file) = optional(self.directory.open_publish_file(name))? {
            file.remove()?;
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), BakeError> {
        self.directory
            .sync_entries()
            .map_err(io_at(&self.paths[2], "sync the bake output directory"))
    }

    fn journal_error(&self, operation: &'static str) -> impl FnOnce(io::Error) -> BakeError + '_ {
        move |error| io_at(&self.paths[2].with_file_name(&self.pending), operation)(error)
    }
}

fn write_generation(file: &mut File, previous: Generation) -> io::Result<()> {
    file.write_all(MAGIC)?;
    for digest in previous {
        file.write_all(&[u8::from(digest.is_some())])?;
        let bytes = digest.as_ref().map_or(&[0; 32], blake3::Hash::as_bytes);
        file.write_all(bytes)?;
    }
    Ok(())
}

fn read_generation(file: &mut File) -> io::Result<Generation> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid bake recovery record");
    let mut magic = [0; MAGIC.len()];
    if file.metadata()?.len() != (MAGIC.len() + FILES * 33) as u64 {
        return Err(invalid());
    }
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid());
    }
    let mut previous = [None; FILES];
    for digest in &mut previous {
        let mut presence = [0];
        let mut bytes = [0; 32];
        file.read_exact(&mut presence)?;
        file.read_exact(&mut bytes)?;
        *digest = match presence[0] {
            0 if bytes == [0; 32] => None,
            1 => Some(blake3::Hash::from_bytes(bytes)),
            _ => return Err(invalid()),
        };
    }
    Ok(previous)
}

fn hash(file: &mut File) -> io::Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    io::copy(file, &mut hash)?;
    Ok(hash.finalize())
}

pub(super) fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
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
            let (_, pending) = bundle.begin(false).unwrap();
            for path in &bundle.paths[..published] {
                stage(&directory, path, b"partial first bake")
                    .unwrap()
                    .publish(filename(path).unwrap(), false)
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
