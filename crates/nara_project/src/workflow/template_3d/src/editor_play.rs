use std::{
    error::Error,
    ffi::OsString,
    path::{self, Path, PathBuf},
};

use game_components::Turntable;
use nara::{
    asset::{
        AssetError, AssetLoadError, AssetMeta, AssetPath, AssetProductRef, NpakEntryKind,
        PREFAB_IMPORTER, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
        RuntimeAssetSource, SCENE_IMPORTER,
    },
    core::AssetId,
    ecs::World,
    reflect::{ComponentSchemaCatalog, Schema},
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    scene::{authoring::SceneDocument, cook::cook_scene},
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};

use super::{ENTRY_SCENE, build_app};

pub(super) fn snapshot_argument(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Option<PathBuf>, &'static str> {
    let Some(option) = arguments.next() else {
        return Ok(None);
    };
    let usage = "usage: game [--editor-play <snapshot.scene.ron>]";
    if option != "--editor-play" {
        return Err(usage);
    }
    let snapshot = arguments
        .next()
        .filter(|path| !path.is_empty() && path != "--editor-play")
        .ok_or("--editor-play requires a scene snapshot path")?;
    if arguments.next().is_some() {
        return Err(usage);
    }
    Ok(Some(snapshot.into()))
}

pub(super) fn run(snapshot: &Path) -> Result<(), Box<dyn Error>> {
    let project = project_root(snapshot)?;
    let source = mount_snapshot(&project, snapshot)?;
    run_supervised_play(
        build_app(source)?,
        Box::new(DesktopPresentationDriver::default()),
        Presented,
    )
}

struct Presented;

impl SupervisedPlayHooks for Presented {
    fn is_ready(&mut self, world: &World) -> bool {
        world
            .resource::<DesktopPresentation>()
            .latest()
            .is_some_and(|frame| frame.direct_surface)
    }
}

fn project_root(snapshot: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let configured = std::env::var_os("NARA_PROJECT_ROOT").map(PathBuf::from);
    let snapshot = path::absolute(snapshot)?;
    let current = std::env::current_dir().ok();
    configured
        .as_deref()
        .into_iter()
        .chain(snapshot.ancestors().skip(1))
        .chain(current.as_deref())
        .filter(|root| !root.as_os_str().is_empty())
        .find(|root| root.join("nara.toml").is_file() && root.join("assets").is_dir())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            "could not find nara.toml and assets/ for the snapshot; set NARA_PROJECT_ROOT"
                .into()
        })
}

fn mount_snapshot(
    project: &Path,
    snapshot: &Path,
) -> Result<RuntimeAssetSource, Box<dyn Error>> {
    let entry: AssetId = ENTRY_SCENE.parse()?;
    let source = RuntimeAssetSource::from_project_dir(project, "assets")?;
    if source
        .backend()
        .meta(entry)
        .is_none_or(|meta| meta.importer() != SCENE_IMPORTER)
    {
        return Err(format!(
            "project '{}' does not register entry scene {entry} with {SCENE_IMPORTER}",
            project.display()
        )
        .into());
    }
    let schemas = ComponentSchemaCatalog::from_components([Turntable::type_schema()?])?;
    let document = SceneDocument::read_with(snapshot, schemas.components())?;
    let cooked = cook_scene(&document, &schemas, |id| -> Result<_, Box<dyn Error>> {
        let backend = source.backend();
        if backend
            .meta(id)
            .is_none_or(|meta| meta.importer() != PREFAB_IMPORTER)
        {
            return Err(
                format!("asset {id} does not use the {PREFAB_IMPORTER} importer").into(),
            );
        }
        let bytes = backend.read_asset(id, None)?;
        Ok(SceneDocument::parse_with(
            std::str::from_utf8(&bytes)?,
            schemas.components(),
        )?)
    })?;
    Ok(RuntimeAssetSource::new(SnapshotMount {
        source,
        entry,
        scene: cooked.bytes,
    }))
}

struct SnapshotMount {
    source: RuntimeAssetSource,
    entry: AssetId,
    scene: Vec<u8>,
}

impl RuntimeAssetBackend for SnapshotMount {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Source
    }

    fn read_asset(
        &self,
        id: AssetId,
        kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        Ok(self.read_product(AssetProductRef::primary(id), kind)?.bytes)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        kind: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        if reference != AssetProductRef::primary(self.entry) {
            return self.source.backend().read_product(reference, kind);
        }
        if let Some(expected) = kind.filter(|kind| *kind != NpakEntryKind::Scene) {
            return Err(AssetLoadError::WrongKind {
                id: self.entry,
                expected,
                actual: NpakEntryKind::Scene,
            });
        }
        Ok(RuntimeAssetPayload::new(
            self.scene.clone(),
            RuntimeAssetMode::Cooked,
        ))
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        if id == self.entry {
            Ok(Some(NpakEntryKind::Scene))
        } else {
            self.source.backend().kind(id)
        }
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        if reference == AssetProductRef::primary(self.entry) {
            Ok(Some(NpakEntryKind::Scene))
        } else {
            self.source.backend().product_kind(reference)
        }
    }

    fn validate_kind(&self, id: AssetId, expected: NpakEntryKind) -> Result<(), AssetError> {
        if id == self.entry {
            if expected == NpakEntryKind::Scene {
                Ok(())
            } else {
                Err(AssetError::WrongRuntimeKind {
                    id,
                    expected,
                    actual: NpakEntryKind::Scene,
                })
            }
        } else {
            self.source.backend().validate_kind(id, expected)
        }
    }

    fn validate_product_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        if reference == AssetProductRef::primary(self.entry) {
            self.validate_kind(self.entry, expected)
        } else {
            self.source
                .backend()
                .validate_product_kind(reference, expected)
        }
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        self.source.backend().resolve_path(path)
    }

    fn meta(&self, id: AssetId) -> Option<AssetMeta> {
        self.source.backend().meta(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_optional_snapshot_path() {
        let parse =
            |arguments: &[&str]| snapshot_argument(arguments.iter().map(OsString::from));
        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(
            parse(&["--editor-play", "drafts/beacon preview.scene.ron"]),
            Ok(Some(PathBuf::from("drafts/beacon preview.scene.ron")))
        );
        assert!(parse(&["--editor-play"]).is_err());
        assert!(parse(&["--editor-play", "preview.scene.ron", "extra"]).is_err());
    }

    #[test]
    fn mounts_a_cooked_snapshot_with_the_project_prefab_and_schema()
    -> Result<(), Box<dyn Error>> {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let snapshot = project.join("assets/main.scene.ron");
        let source = mount_snapshot(project, &snapshot)?;
        let entry = AssetProductRef::primary(ENTRY_SCENE.parse()?);
        let payload = source
            .backend()
            .read_product(entry, Some(NpakEntryKind::Scene))?;
        assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
        assert!(payload.bytes.starts_with(b"NSCN"));
        let mut app = build_app(source)?;
        let world = app.world_mut()?;
        let turntable = world.query::<&Turntable>().single(world)?;
        assert_eq!(turntable.radians_per_second, 0.75);
        Ok(())
    }
}
