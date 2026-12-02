use std::path::{self, Path, PathBuf};

use nara::{
    app::App,
    asset::{
        AssetLoadError, AssetMeta, AssetPath, AssetPathScope, AssetProductRef, AssetScanMode,
        AssetSourcePath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
        NpakEntryKind, ProjectAssetDatabase, RuntimeAssetBackend, RuntimeAssetMode,
        RuntimeAssetPayload, RuntimeAssetSource,
        cooked::MAX_NPAK_ENTRY_BYTES,
        source::{MemoryAssetSource, ProjectAssetSource, asset_id_path},
    },
    audio::{NAUD_HEADER_BYTES, cook_audio},
    core::{AssetId, vfs::DirAssetSource},
    ecs::World,
    nav::bake::{MAX_NAV_RECIPE_SOURCE_BYTES, bake_recipe_with_scene_overrides},
    reflect::ComponentSchemaCatalog,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    scene::{
        authoring::{SceneDocument, builtin_component_schemas, prefab::expand_prefabs},
        cook::cook_flattened_scene,
    },
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};
use nara_asset::cook::{IMAGE_IMPORTER_VERSION, cook_png};

use crate::{GameResult, drone::VAULT_NAV, simulation::VAULT_SCENE};

pub(super) fn run(app: App) -> GameResult<()> {
    run_supervised_play(
        app,
        Box::new(DesktopPresentationDriver::default()),
        RelayVaultHooks,
    )
}

struct RelayVaultHooks;

impl SupervisedPlayHooks for RelayVaultHooks {
    fn is_ready(&mut self, world: &World) -> bool {
        world
            .resource::<DesktopPresentation>()
            .latest()
            .is_some_and(|frame| frame.direct_surface && frame.world_instances > 0)
    }
}

const RECIPE: &str = "vault.nav.ron";
const ROOM: &str = "vault-lighting.scene.ron";

pub(super) fn project_root(snapshot: &Path, archive: Option<&Path>) -> GameResult<PathBuf> {
    let configured = std::env::var_os("NARA_PROJECT_ROOT").map(PathBuf::from);
    let snapshot = path::absolute(snapshot)?;
    let archive = archive.map(path::absolute).transpose()?;
    let current = std::env::current_dir().ok();
    find_project_root(configured.as_deref(), &snapshot, current.as_deref(), archive.as_deref())
        .ok_or_else(|| {
            "could not find a Relay Vault project with nara.toml and assets/vault.nav.ron; set NARA_PROJECT_ROOT"
                .into()
        })
}

fn find_project_root(
    configured: Option<&Path>,
    snapshot: &Path,
    current: Option<&Path>,
    archive: Option<&Path>,
) -> Option<PathBuf> {
    let checkout = current.map(|directory| directory.join("reference-game-3d"));
    configured
        .into_iter()
        .chain(snapshot.ancestors().skip(1))
        .chain(current)
        .chain(checkout.as_deref())
        .chain(
            archive
                .into_iter()
                .flat_map(|path| path.ancestors().skip(1)),
        )
        .filter(|root| !root.as_os_str().is_empty())
        .find(|root| root.join("nara.toml").is_file() && root.join("assets").join(RECIPE).is_file())
        .map(Path::to_path_buf)
}

pub(super) fn mount_snapshot(
    project: &Path,
    snapshot: &Path,
    archive: Option<&Path>,
) -> GameResult<RuntimeAssetSource> {
    let scene_id: AssetId = VAULT_SCENE.parse()?;
    let scene = SceneDocument::read(snapshot)?;
    if scene.id.as_uuid() != scene_id.as_uuid() {
        return Err(format!(
            "snapshot scene ID {} does not match the Relay Vault room {scene_id}",
            scene.id
        )
        .into());
    }
    let nav_id: AssetId = VAULT_NAV.parse()?;
    let root = AssetSourcePath::new("assets")?;
    let directory = DirAssetSource::new(project)?;
    let database = ProjectAssetDatabase::scan(
        project,
        std::slice::from_ref(&root),
        AssetScanMode::ReadOnly,
    )?;
    let recipe_meta = database
        .record_for_stable_id(nav_id.into())
        .and_then(|row| row.meta())
        .filter(|meta| meta.importer() == "nara.nav-mesh")
        .ok_or("the vault navigation recipe is missing its registered sidecar")?;
    let sources = ProjectAssetSource::new(&directory, &database);
    let context = ImportContext::new(recipe_meta, "snapshot")
        .with_project_source(&sources, AssetPathScope::under(root));
    let io = context
        .dependency_io()
        .ok_or("the vault navigation recipe has no asset root")?;
    let recipe = io.read_path(RECIPE, MAX_NAV_RECIPE_SOURCE_BYTES)?;

    let schemas = ComponentSchemaCatalog::from_components(builtin_component_schemas()?)?;
    let scene = if scene.entities.iter().any(|row| row.prefab.is_some()) {
        expand_prefabs(&scene, &schemas, |id| -> GameResult<SceneDocument> {
            let bytes = context.read_dependency_source(id, 64 * 1024 * 1024)?;
            Ok(SceneDocument::parse(std::str::from_utf8(&bytes)?)?)
        })?
        .document
    } else {
        scene
    };
    let cooked = cook_flattened_scene(&scene, &schemas)?;
    let nav = bake_recipe_with_scene_overrides(&recipe, &context, &[(ROOM, &scene)])?;
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(scene_id), cooked.bytes)?;
    files.insert(&asset_id_path(nav_id), nav.encode_cooked())?;
    let kinds = [
        (scene_id, NpakEntryKind::Scene),
        (nav_id, NpakEntryKind::NavMesh),
    ];
    let archive = archive
        .map(|path| {
            RuntimeAssetSource::from_npak(path)
                .map_err(|error| format!("could not open {}: {error}", path.display()))
        })
        .transpose()?;
    Ok(RuntimeAssetSource::new(SnapshotMount {
        project: open_project_assets(project)?,
        archive,
        overlay: RuntimeAssetSource::from_memory_with_kinds(RuntimeAssetMode::Cooked, files, kinds),
        replaced: kinds.map(|(id, _)| AssetProductRef::primary(id)),
    }))
}

fn open_project_assets(project: &Path) -> GameResult<RuntimeAssetSource> {
    let mut importers = ImporterRegistry::new();
    nara_import_baozi::register(&mut importers)?;
    importers.register_limited_path_independent_adapter(
        "nara.image",
        IMAGE_IMPORTER_VERSION,
        16 * 1024 * 1024,
        |bytes, context| {
            let cooked = cook_png(bytes, context.meta()).map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Image,
                cooked,
                Vec::new(),
            ))
        },
    )?;
    importers.register_limited_path_independent_adapter(
        "nara.audio",
        "nara.audio.naud.v1",
        MAX_NPAK_ENTRY_BYTES - NAUD_HEADER_BYTES,
        |bytes, context| {
            let cooked = cook_audio(bytes).map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Audio,
                cooked,
                Vec::new(),
            ))
        },
    )?;
    importers.register_limited_path_independent_adapter(
        "nara.raw",
        "nara.raw.v1",
        MAX_NPAK_ENTRY_BYTES,
        |bytes, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                Vec::new(),
            ))
        },
    )?;
    Ok(RuntimeAssetSource::from_project_dir_with_importers(
        project,
        "assets",
        importers,
        "development",
    )?)
}

struct SnapshotMount {
    project: RuntimeAssetSource,
    archive: Option<RuntimeAssetSource>,
    overlay: RuntimeAssetSource,
    replaced: [AssetProductRef; 2],
}

impl SnapshotMount {
    fn source(&self, reference: AssetProductRef) -> &dyn RuntimeAssetBackend {
        if self.replaced.contains(&reference) {
            return self.overlay.backend();
        }
        let project = self.project.backend();
        match &self.archive {
            Some(archive) if project.meta(reference.source_id()).is_none() => archive.backend(),
            _ => project,
        }
    }
}

impl RuntimeAssetBackend for SnapshotMount {
    fn mode(&self) -> RuntimeAssetMode {
        self.project.backend().mode()
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.source(AssetProductRef::primary(id))
            .read_asset(id, expected)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.source(reference).read_product(reference, expected)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.source(AssetProductRef::primary(id)).kind(id)
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.source(reference).product_kind(reference)
    }

    fn validate_kind(
        &self,
        id: AssetId,
        expected: NpakEntryKind,
    ) -> Result<(), nara::asset::AssetError> {
        self.source(AssetProductRef::primary(id))
            .validate_kind(id, expected)
    }

    fn validate_product_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), nara::asset::AssetError> {
        self.source(reference)
            .validate_product_kind(reference, expected)
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        self.project.backend().resolve_path(path)
    }

    fn meta(&self, id: AssetId) -> Option<AssetMeta> {
        self.project.backend().meta(id)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::select_default_archive;

    #[test]
    fn snapshot_project_discovery_prefers_configured_and_local_sources() -> GameResult<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        let current = root.join("checkout");
        let fallback = current.join("reference-game-3d");
        let archive_root = root.join("archive-project");
        let snapshot_root = root.join("snapshot-project");
        let configured = root.join("configured-project");
        for project in [&fallback, &archive_root, &snapshot_root, &configured] {
            fs::create_dir_all(project.join("assets"))?;
            fs::write(project.join("nara.toml"), [])?;
            fs::write(project.join("assets").join(RECIPE), [])?;
        }
        let archive = archive_root.join(".nara/game.npak");
        let snapshot = snapshot_root.join("drafts/preview.scene.ron");
        let loose = root.join("preview.scene.ron");
        let find = |configured, snapshot, archive| {
            find_project_root(configured, snapshot, Some(&current), archive)
        };
        assert_eq!(
            find(Some(configured.as_path()), &snapshot, Some(&archive)),
            Some(configured.clone())
        );
        fs::remove_file(configured.join("nara.toml"))?;
        assert_eq!(
            find(Some(configured.as_path()), &snapshot, Some(&archive)),
            Some(snapshot_root)
        );
        assert_eq!(find(None, &loose, Some(&archive)), Some(fallback));
        assert_eq!(
            find_project_root(None, &loose, None, Some(&archive)),
            Some(archive_root)
        );

        fs::create_dir(current.join("assets"))?;
        fs::write(current.join("nara.toml"), [])?;
        fs::write(current.join("assets").join(RECIPE), [])?;
        assert_eq!(find(None, &loose, None), Some(current.clone()));
        Ok(())
    }

    #[test]
    fn default_archive_prefers_a_project_cook_and_uses_the_sibling_in_an_export() -> GameResult<()>
    {
        let temporary = tempfile::tempdir()?;
        let checkout = temporary.path().join("checkout");
        let project = checkout.join("reference-game-3d");
        let cooked = project.join(".nara/game.npak");
        fs::create_dir_all(project.join(".nara"))?;
        fs::write(project.join("nara.toml"), [])?;
        fs::write(&cooked, b"project cook")?;

        let export = temporary.path().join("export");
        fs::create_dir(&export)?;
        let sibling = export.join("game.npak");
        fs::write(&sibling, b"packaged archive")?;

        assert_eq!(select_default_archive(&project, sibling.clone()), cooked);
        assert_eq!(select_default_archive(&checkout, sibling.clone()), cooked);
        assert_eq!(select_default_archive(&export, sibling.clone()), sibling);
        Ok(())
    }
}
