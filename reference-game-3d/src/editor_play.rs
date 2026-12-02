use std::path::{Path, PathBuf};

use nara::{
    asset::{
        AssetLoadError, AssetPathScope, AssetProductRef, AssetScanMode, AssetSourcePath,
        ImportContext, NpakEntryKind, ProjectAssetDatabase, RuntimeAssetBackend, RuntimeAssetMode,
        RuntimeAssetPayload, RuntimeAssetSource,
        source::{MemoryAssetSource, ProjectAssetSource, asset_id_path},
    },
    core::{AssetId, vfs::DirAssetSource},
    nav::bake::{MAX_NAV_RECIPE_SOURCE_BYTES, bake_recipe_with_scene_overrides},
    reflect::ComponentSchemaCatalog,
    scene::{
        authoring::{SceneDocument, builtin_component_schemas, prefab::expand_prefabs},
        cook::cook_flattened_scene,
    },
};

use crate::{GameResult, drone::VAULT_NAV, simulation::VAULT_SCENE};

mod control;

pub(super) use control::run;

const RECIPE: &str = "vault.nav.ron";
const ROOM: &str = "vault-lighting.scene.ron";

pub(super) fn project_root(archive: &Path, snapshot: &Path) -> GameResult<PathBuf> {
    let configured = std::env::var_os("NARA_PROJECT_ROOT").map(PathBuf::from);
    let current = std::env::current_dir().ok();
    find_project_root(configured.as_deref(), archive, snapshot, current.as_deref()).ok_or_else(|| {
        "could not find a Relay Vault project with nara.toml and assets/vault.nav.ron; set NARA_PROJECT_ROOT"
            .into()
    })
}

fn find_project_root(
    configured: Option<&Path>,
    archive: &Path,
    snapshot: &Path,
    current: Option<&Path>,
) -> Option<PathBuf> {
    let checkout = current.map(|directory| directory.join("reference-game-3d"));
    configured
        .into_iter()
        .chain(archive.ancestors().skip(1))
        .chain(snapshot.ancestors().skip(1))
        .chain(current)
        .chain(checkout.as_deref())
        .filter(|root| !root.as_os_str().is_empty())
        .find(|root| root.join("nara.toml").is_file() && root.join("assets").join(RECIPE).is_file())
        .map(Path::to_path_buf)
}

pub(super) fn mount_snapshot(
    project: &Path,
    snapshot: &Path,
    base: RuntimeAssetSource,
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
    Ok(RuntimeAssetSource::new(SnapshotMount {
        base,
        overlay: RuntimeAssetSource::from_memory_with_kinds(RuntimeAssetMode::Cooked, files, kinds),
        replaced: kinds.map(|(id, _)| AssetProductRef::primary(id)),
    }))
}

struct SnapshotMount {
    base: RuntimeAssetSource,
    overlay: RuntimeAssetSource,
    replaced: [AssetProductRef; 2],
}

impl SnapshotMount {
    fn source(&self, reference: AssetProductRef) -> &dyn RuntimeAssetBackend {
        if self.replaced.contains(&reference) {
            self.overlay.backend()
        } else {
            self.base.backend()
        }
    }
}

impl RuntimeAssetBackend for SnapshotMount {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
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
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn explicit_project_locations_win_over_the_checkout() -> GameResult<()> {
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
        let exported = root.join("export/game.npak");
        let loose = root.join("preview.scene.ron");
        let find = |configured, archive, snapshot| {
            find_project_root(configured, archive, snapshot, Some(&current))
        };
        assert_eq!(
            find(Some(configured.as_path()), &archive, &snapshot),
            Some(configured.clone())
        );
        fs::remove_file(configured.join("nara.toml"))?;
        assert_eq!(
            find(Some(configured.as_path()), &archive, &snapshot),
            Some(archive_root)
        );
        assert_eq!(find(None, &exported, &snapshot), Some(snapshot_root));
        assert_eq!(find(None, &exported, &loose), Some(fallback));

        fs::create_dir(current.join("assets"))?;
        fs::write(current.join("nara.toml"), [])?;
        fs::write(current.join("assets").join(RECIPE), [])?;
        assert_eq!(find(None, &exported, &loose), Some(current.clone()));
        Ok(())
    }
}
