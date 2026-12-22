use std::{collections::BTreeMap, error::Error, fs, path::Path, sync::Arc};

use nara::{
    DefaultPlugins,
    asset::{
        AssetAppExt, AssetPathScope, AssetSourcePath, ImportContext, NpakEntryKind,
        RuntimeAssetSource,
        cooked::{NpakCompression, NpakInput, encode_npak},
        source::ProjectAssetSource,
    },
    core::{
        AssetId, EntityUuid, Vec3,
        vfs::{DirAssetSource, VfsPath},
    },
    nav::{NavMesh3dAsset, NavMesh3dQuery, bake::bake_recipe_with_scene_overrides},
    physics3d::{PhysicsQueryFilter3d, PhysicsWorld3d},
    prelude::{App, FixedTime},
    reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema},
    scene::{
        SceneManager,
        authoring::{SceneDocument, SceneEntity},
        components::{Collider3dSource, PointLight},
        cook::cook_flattened_scene,
        spatial::Transform,
        switch_scene_sync,
    },
};
use nara_test_support::nara_cook::{
    delivery::cook_project, process::ProjectTrust, schema::scene_schemas,
};
use nara_test_support::nara_editor_core::{
    EditorCommand, EditorProject, EditorRegistry, EditorSession,
};
use nara_test_support::nara_editor_play::play::flatten_snapshot;
use nara_test_support::nara_manifest::EditorPlayMode;

type TestResult<T> = Result<T, Box<dyn Error>>;

const ROOM: &str = "vault-lighting.scene.ron";
const SCENE_ASSET: &str = "0193f300-657f-7000-8000-000000000101";
const NAV_ASSET: &str = "0193f300-657f-7000-8000-000000000006";
const WORK_LIGHT: &str = "0193f300-657f-7000-8000-000000000113";
const BAFFLE_WALL: &str = "0193f300-657f-7000-8000-000000000199";
const WALL_CLEAR: Vec3 = Vec3::new(-2.10, 0.76, -0.95);
const WALL_BLOCKING: Vec3 = Vec3::new(0.0, 0.76, 0.40);
const LANE_START: Vec3 = Vec3::new(-1.80, 0.0, 0.40);
const LANE_END: Vec3 = Vec3::new(1.80, 0.0, 0.40);

#[test]
fn vault_editor_snapshot_cooks_prefab_edits_and_wall_motion_through_undo_and_reopen()
-> TestResult<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("reference-game-3d");
    fs::copy(fixture.join("nara.toml"), root.join("nara.toml"))?;
    copy_assets(&fixture.join("assets"), &root.join("assets"))?;

    let wall = BAFFLE_WALL.parse()?;
    let light = WORK_LIGHT.parse()?;
    let scene_path = root.join("assets").join(ROOM);
    let mut scene = SceneDocument::read(&scene_path)?;
    let mut baffle = SceneEntity::new(wall, "Interior baffle wall");
    baffle.set(&Transform::from_translation(WALL_CLEAR))?;
    baffle.set(&Collider3dSource {
        shape: "cuboid".into(),
        half_extents: Vec3::new(0.14, 0.76, 0.48),
        ..Default::default()
    })?;
    scene.entities.push(baffle);
    scene.write(&scene_path)?;
    let saved_before = fs::read(&scene_path)?;

    let project = EditorProject::open(root)?;
    assert_eq!(project.manifest().editor.play, EditorPlayMode::Snapshot);
    let (mut session, prefabs) = open_room(&project)?;
    let baseline = Products::cook(root)?;
    let straight = baseline.verify_lane(false, 26.0)?;

    let transform = Transform::from_translation(WALL_BLOCKING).encode_component()?;
    assert!(session.apply(EditorCommand::SetField {
        entities: vec![wall],
        component: ComponentTypeId::new(Transform::COMPONENT_ID),
        path: "translation".parse()?,
        value: transform.field("translation")?.clone(),
    })?);
    let new_intensity = PointLight {
        intensity: 51.0,
        ..Default::default()
    }
    .encode_component()?;
    assert!(session.apply(EditorCommand::SetField {
        entities: vec![light],
        component: ComponentTypeId::new(PointLight::COMPONENT_ID),
        path: "intensity".parse()?,
        value: new_intensity.field("intensity")?.clone(),
    })?);
    assert!(session.is_dirty());
    assert!(row(session.document().scene(), light).prefab.is_some());

    let snapshot_path = root.join("preview.scene.ron");
    let edited = Products::snapshot(&project, &session, &prefabs, &snapshot_path)?;
    assert_eq!(fs::read(&scene_path)?, saved_before);
    assert_ne!(edited.nav, baseline.nav);
    let detour = edited.verify_lane(true, 51.0)?;

    assert!(session.undo()?);
    assert_eq!(
        row(session.preview_scene(), light)
            .typed::<PointLight>()?
            .unwrap()
            .intensity,
        26.0
    );
    assert_eq!(
        row(session.preview_scene(), wall)
            .typed::<Transform>()?
            .unwrap()
            .translation,
        WALL_BLOCKING
    );
    assert!(session.undo()?);
    assert!(!session.is_dirty());
    let undone = Products::snapshot(&project, &session, &prefabs, &snapshot_path)?;
    assert_eq!(undone, baseline);
    assert_eq!(undone.verify_lane(false, 26.0)?, straight);

    assert!(session.redo()?);
    assert!(session.redo()?);
    session.save()?;
    assert!(!session.is_dirty());
    let reopened_project = EditorProject::open(root)?;
    let (reopened, reopened_prefabs) = open_room(&reopened_project)?;
    assert!(row(reopened.document().scene(), light).prefab.is_some());
    assert_eq!(
        Products::snapshot(
            &reopened_project,
            &reopened,
            &reopened_prefabs,
            &snapshot_path
        )?,
        edited
    );
    let shipping = Products::cook(root)?;
    assert_eq!(shipping, edited);
    assert_eq!(shipping.verify_lane(true, 51.0)?, detour);
    Ok(())
}

fn copy_assets(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_assets(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn open_room(
    project: &EditorProject,
) -> TestResult<(EditorSession, BTreeMap<AssetId, SceneDocument>)> {
    let registry = EditorRegistry::new(
        scene_schemas(&ComponentSchemaCatalog::default())?,
        Default::default(),
    )?;
    let schemas = registry.catalog().components();
    let document = project.open_document_with(&VfsPath::new(ROOM)?, schemas)?;
    let prefabs = project.load_prefabs(document.scene(), schemas)?;
    let mut session = EditorSession::new(document, registry);
    session.set_prefabs(prefabs.clone())?;
    Ok((session, prefabs))
}

fn row(scene: &SceneDocument, id: EntityUuid) -> &SceneEntity {
    scene
        .entities
        .iter()
        .find(|entity| entity.id == id)
        .expect("vault fixture entity")
}

#[derive(Debug, PartialEq, Eq)]
struct Products {
    scene: Vec<u8>,
    nav: Vec<u8>,
}

impl Products {
    fn cook(root: &Path) -> TestResult<Self> {
        let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})?;
        let archive = RuntimeAssetSource::from_npak(report.archive)?;
        Ok(Self {
            scene: archive
                .backend()
                .read_asset(SCENE_ASSET.parse()?, Some(NpakEntryKind::Scene))?,
            nav: archive
                .backend()
                .read_asset(NAV_ASSET.parse()?, Some(NpakEntryKind::NavMesh3d))?,
        })
    }

    fn snapshot(
        project: &EditorProject,
        session: &EditorSession,
        prefabs: &BTreeMap<AssetId, SceneDocument>,
        path: &Path,
    ) -> TestResult<Self> {
        let catalog = session.registry().catalog();
        let snapshot = flatten_snapshot(session.document().scene(), prefabs, catalog)?
            .expect("Relay Vault's prefab can be flattened");
        snapshot.write_with(path, catalog.components())?;
        let snapshot = SceneDocument::read_with(path, catalog.components())?;
        assert!(snapshot.entities.iter().all(|row| row.prefab.is_none()));
        let scene = cook_flattened_scene(&snapshot, catalog)?.bytes;

        let directory = DirAssetSource::new(project.directory())?;
        let database = project.asset_database();
        let meta = database
            .record_for_stable_id(NAV_ASSET.parse()?)
            .and_then(|record| record.meta())
            .expect("Vault navigation recipe sidecar");
        let sources = ProjectAssetSource::new(&directory, database);
        let asset_root = AssetSourcePath::new(project.manifest().paths.assets.as_str())?;
        let context = ImportContext::new(meta, "snapshot")
            .with_project_source(&sources, AssetPathScope::under(asset_root));
        let recipe = fs::read(project.asset_directory().join("vault.nav3d.ron"))?;
        let nav = bake_recipe_with_scene_overrides(&recipe, &context, &[(ROOM, &snapshot)])?
            .encode_cooked();
        Ok(Self { scene, nav })
    }

    fn verify_lane(&self, blocked: bool, light_intensity: f32) -> TestResult<Vec<Vec3>> {
        let scene = SCENE_ASSET.parse()?;
        let source = RuntimeAssetSource::from_npak_bytes(encode_npak(&[NpakInput::new(
            scene,
            NpakEntryKind::Scene,
            &self.scene,
            NpakCompression::None,
        )])?)?;
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless())?;
        app.set_asset_source(source)?;
        let instance = switch_scene_sync(app.world_mut()?, scene)?;
        for _ in 0..12 {
            app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        }

        let world = app.world();
        let entities = world.resource::<SceneManager>().entities(instance).unwrap();
        let light = entities[&WORK_LIGHT.parse()?];
        assert_eq!(
            world.get::<PointLight>(light).unwrap().intensity,
            light_intensity
        );
        let wall = entities[&BAFFLE_WALL.parse()?];
        let physics = world.resource::<PhysicsWorld3d>();
        let raycast = |from: Vec3, to: Vec3| {
            let start = from.with_y(0.50);
            let direction = to.with_y(0.50) - start;
            physics.cast_ray(
                start,
                direction,
                direction.length(),
                PhysicsQueryFilter3d::default(),
            )
        };
        assert_eq!(
            raycast(LANE_START, LANE_END)?.map(|hit| hit.entity),
            blocked.then_some(wall)
        );

        let query = NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::from_cooked(&self.nav)?))?;
        let path = query
            .find_path(LANE_START, LANE_END, 0.5)
            .expect("the mid-chamber lane stays navigable");
        let points = path.points();
        if blocked {
            assert!(
                points.len() > 2,
                "the moved wall must produce a detour: {points:?}"
            );
        } else {
            assert_eq!(
                points.len(),
                2,
                "the clear lane must be straight: {points:?}"
            );
        }
        for segment in points.windows(2) {
            assert!(
                raycast(segment[0], segment[1])?.is_none(),
                "path crosses a collider: {segment:?}"
            );
        }
        Ok(points.to_vec())
    }
}
