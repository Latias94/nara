use std::{collections::BTreeMap, fs, io, path::Path};

use nara::{
    asset::{
        AssetPath, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
        cooked::{NpakCompression, NpakInput, encode_npak},
        image::ImageAsset,
        model::{Material3dAsset, MeshAsset, ModelAsset},
    },
    audio::AudioStreamFormat,
    core::{EntityUuid, vfs::VfsPath},
    input::ButtonTransitionPhase,
    prelude::*,
    reflect::{ComponentTypeId, Schema},
    scene::{
        SceneAsset, SceneManager,
        authoring::{
            SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity, builtin_component_schemas,
        },
        components::{Collider3dSource, ModelScene3dSource, RigidBody3d},
    },
};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_editor_core::{
    EditorCommand, EditorProject, EditorRegistry, EditorSession, play::flatten_snapshot,
};
use nara_manifest::EditorPlayMode;

use crate::{
    GameResult, drone, editor_play, install_game,
    presentation::OutlineGeometry,
    simulation::{self, AMBER_CELL, Phase, Run, STATION, VAULT_SCENE},
};

const ROOM: &str = "vault-lighting.scene.ron";
const MOVED_STATION: Vec3 = Vec3::new(0.435, 0.32, 5.50);
const MOVED_CELL: Vec3 = Vec3::new(-1.50, 0.85, 4.50);

#[test]
fn relay_vault_mounts_cooked_ui_and_both_music_streams_from_boot() -> GameResult<()> {
    use std::{
        future::Future,
        io::Read,
        path::PathBuf,
        sync::{Arc, Mutex},
        task::{Context, Poll, Waker},
    };

    use nara::asset::{
        SegmentBudgetConfig, SegmentCancellation, SegmentError, SegmentGet, SegmentHttpResponse,
        SegmentSink, SegmentTransport, SegmentedAssetBackend,
        cooked::{ASSET_BUILD_MANIFEST, AssetBuildManifest, SegmentId},
        fret::FretDocumentAsset,
    };

    struct PackFiles {
        root: PathBuf,
        requests: Arc<Mutex<Vec<SegmentId>>>,
    }

    impl SegmentTransport for PackFiles {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            let transport_error = |error: io::Error| SegmentError::Transport(error.to_string());
            self.requests.lock().unwrap().push(request.segment);
            let mut file =
                fs::File::open(self.root.join(request.relative_url)).map_err(transport_error)?;
            sink.response(SegmentHttpResponse::Full)?;
            let mut chunk = vec![0; request.max_chunk_bytes.min(97)];
            loop {
                let count = file.read(&mut chunk).map_err(transport_error)?;
                if count == 0 {
                    break;
                }
                sink.push(&chunk[..count])?;
            }
            sink.complete(Ok(()));
            Ok(Box::new(()))
        }
    }

    fn ready<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("file fixture did not synchronously deliver its chunks"),
        }
    }

    let project = copy_project()?;
    let report = cook_project(project.path(), ProjectTrust::Untrusted, || false, |_| {})?;
    let state = report.archive.parent().unwrap();
    let segmented = report
        .segmented
        .as_ref()
        .expect("Cook publishes both asset entry points");
    assert_eq!(report.archive, state.join("game.npak"));
    assert_eq!(report.bytes, fs::metadata(&report.archive)?.len());
    assert_eq!(segmented.manifest, state.join(ASSET_BUILD_MANIFEST));
    assert_eq!(segmented.packs, state.join("packs"));
    let manifest = AssetBuildManifest::decode(&fs::read(&segmented.manifest)?)?;
    let hud = AssetProductRef::primary(crate::presentation::hud::VAULT_UI.parse()?);
    let room = AssetProductRef::primary(VAULT_SCENE.parse()?);
    assert_eq!(manifest.index()[&hud].segment, SegmentId::BOOT);
    assert_eq!(manifest.index()[&room].segment, SegmentId::BOOT);
    let tracks = [
        (
            "0193f300-657f-7000-8000-000000000002",
            AudioStreamFormat::Vorbis,
        ),
        (
            "0193f300-657f-7000-8000-000000000003",
            AudioStreamFormat::Opus,
        ),
    ];
    for (id, _) in tracks {
        let product = AssetProductRef::primary(id.parse()?);
        assert_eq!(manifest.index()[&product].segment, SegmentId::BOOT);
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let backend = SegmentedAssetBackend::new(
        manifest,
        PackFiles {
            root: state.into(),
            requests: requests.clone(),
        },
        SegmentBudgetConfig::default(),
    );
    let source = RuntimeAssetSource::new(backend.clone());
    let cancel = SegmentCancellation::default();
    ready(backend.request_segment(SegmentId::BOOT, &cancel))?;
    let bytes = source
        .backend()
        .read_resident(hud, Some(NpakEntryKind::FretBundle))?
        .bytes;
    assert!(bytes.starts_with(b"NUID"));
    nara::ui::load_fret_bundle(&FretDocumentAsset::from_cooked(&bytes)?)?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?
        .set_asset_source(source.clone())?;
    for (template, surface) in [
        (
            "VaultHud",
            nara::ui::UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
        ),
        ("GateTerminal", crate::presentation::hud::terminal_surface()),
    ] {
        let id = nara::ui::mount_ui_asset(app.world_mut()?, hud, template, surface)?;
        assert!(
            app.world()
                .non_send::<nara::ui::Ui>()
                .document(id)
                .is_some()
        );
    }
    for (id, format) in tracks {
        let bytes = source
            .backend()
            .read_resident(
                AssetProductRef::primary(id.parse()?),
                Some(NpakEntryKind::Audio),
            )?
            .bytes;
        assert_eq!(AudioStream::from_cooked(bytes)?.format(), format);
    }
    assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT]);
    Ok(())
}

#[test]
fn snapshot_mount_imports_project_products_without_an_archive() -> GameResult<()> {
    let temporary = copy_project()?;
    let root = temporary.path();
    let snapshot = root.join("assets").join(ROOM);
    let source = editor_play::mount_snapshot(root, &snapshot, None)?;
    let backend = source.backend();
    let id = |path| -> GameResult<AssetId> {
        let path = AssetPath::new(path)?;
        backend
            .resolve_path(&path)
            .ok_or_else(|| format!("missing asset {path}").into())
    };

    let scene = product(&source, VAULT_SCENE, NpakEntryKind::Scene)?;
    assert!(scene.starts_with(b"NSCN"));
    let nav = product(&source, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?;
    assert!(!NavMesh3dAsset::from_cooked(&nav)?.triangles().is_empty());
    assert!(!root.join(".nara").exists());
    let app = room_app(&source)?;
    assert_eq!(patrol_leg(&app).len(), 2);
    assert_imported_model(&source, AssetProductRef::primary(id("relay-robot.glb")?))?;

    for file in ["relay-cue.wav", "pilot-footstep.wav"] {
        let audio = backend.read_product(
            AssetProductRef::primary(id(file)?),
            Some(NpakEntryKind::Audio),
        )?;
        assert_eq!(audio.mode, RuntimeAssetMode::Cooked);
        assert!(!AudioClip::from_cooked(&audio.bytes)?.duration().is_zero());
    }
    for (file, format) in [
        ("music-idle.ogg", AudioStreamFormat::Vorbis),
        ("music-charged.opus", AudioStreamFormat::Opus),
    ] {
        let track = backend.read_asset(id(file)?, Some(NpakEntryKind::Audio))?;
        assert_eq!(AudioStream::from_cooked(track)?.format(), format);
    }
    assert!(!root.join("game.npak").exists());
    assert_only_import_cache(root)?;
    Ok(())
}

#[test]
fn snapshot_mount_loads_a_3d_wesl_material_without_a_cooked_archive() -> GameResult<()> {
    use nara::render3d::{Material3dShaderAsset, Material3dShaderLoader};

    let temporary = copy_project()?;
    let root = temporary.path();
    let assets = root.join("assets");
    let shader = "0193f300-657f-7000-8000-000000000098";
    fs::write(
        assets.join("glow.3d.wesl"),
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.base_color; }",
    )?;
    fs::write(
        assets.join("glow.3d.wesl.meta"),
        format!(r#"AssetMeta(id: "{shader}", importer: "nara.shader-3d", settings: ())"#),
    )?;
    let source = editor_play::mount_snapshot(root, &assets.join(ROOM), None)?;
    let product = nara::asset::prepare_asset(&source, shader.parse()?, &Material3dShaderLoader)?;
    let material: &Material3dShaderAsset = product.value();
    assert!(material.compiled().hooks().lighting_custom);
    assert!(!root.join(".nara/game.npak").exists());
    Ok(())
}

#[test]
fn snapshot_mount_cooks_render_layers_from_the_scene_and_its_prefab() -> GameResult<()> {
    use nara::{
        render_data::{RenderLayers, builtin_render_data_schemas},
        scene::cooked::{CookedRegistry, CookedScene},
    };

    let project = copy_project()?;
    let root = project.path();
    let assets = root.join("assets");
    let schemas = builtin_render_data_schemas()?;
    for (file, layer) in [(ROOM, 2), ("work-light.prefab.ron", 5)] {
        let path = assets.join(file);
        let mut document = SceneDocument::read_with(&path, &schemas)?;
        document.entities[0].components.insert(
            schemas[0].id().clone(),
            SceneComponent::known(
                schemas[0].version(),
                RenderLayers::layer(layer).encode_component()?,
            ),
        );
        document.write_with(&path, &schemas)?;
    }
    let source = editor_play::mount_snapshot(root, &assets.join(ROOM), None)?;
    let scene = product(&source, VAULT_SCENE, NpakEntryKind::Scene)?;
    let mut registry = CookedRegistry::new();
    registry.register_builtins()?.register::<RenderLayers>()?;
    let mut world = World::new();
    CookedScene::parse(&scene)?.instantiate(&mut world, &registry)?;
    let mut masks: Vec<_> = world
        .query::<&RenderLayers>()
        .iter(&world)
        .map(|layers| layers.0.bits())
        .collect();
    masks.sort_unstable();
    assert_eq!(masks, [4, 32]);
    Ok(())
}

#[test]
fn snapshot_resolves_a_new_glb_and_its_auxiliary_products_without_cook() -> GameResult<()> {
    let temporary = copy_project()?;
    let root = temporary.path();
    let assets = root.join("assets");
    let file = "preview-robot.glb";
    let id: AssetId = "0193f300-657f-7000-8000-000000000201".parse()?;
    let reference = AssetProductRef::primary(id);
    fs::copy(assets.join("relay-robot.glb"), assets.join(file))?;
    fs::write(
        assets.join("preview-robot.glb.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "nara.baozi", settings: ())"#),
    )?;
    let mut document = SceneDocument::read(assets.join(ROOM))?;
    document.assets.insert(
        "preview_robot".into(),
        SceneAssetRecord {
            id,
            hint: VfsPath::new(file)?,
        },
    );
    let mut robot = SceneEntity::new(
        "0193f300-657f-7000-8000-000000000202".parse()?,
        "Preview robot",
    );
    robot.set(&Transform3d::from_translation(Vec3::X))?;
    robot.set(&ModelScene3dSource {
        model: reference,
        material: None,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: "none".into(),
    })?;
    document.entities.push(robot);
    let snapshot = root.join("preview.scene.ron");
    document.write(&snapshot)?;

    let source = editor_play::mount_snapshot(root, &snapshot, None)?;
    let scene = SceneAsset::from_cooked(product(&source, VAULT_SCENE, NpakEntryKind::Scene)?)?;
    assert!(scene.asset_dependencies().contains(&reference));
    assert_imported_model(&source, reference)?;
    let _app = room_app(&source)?;
    assert_only_import_cache(root)?;
    Ok(())
}

#[test]
fn snapshot_resolves_a_new_png_image_without_cook() -> GameResult<()> {
    let temporary = copy_project()?;
    let root = temporary.path();
    let assets = root.join("assets");
    let id: AssetId = "0193f300-657f-7000-8000-000000000209".parse()?;
    // Minimal valid 1x1 opaque white RGBA PNG.
    const ONE_BY_ONE_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xFF, 0xFF, 0xFF, 0x7F, 0x00, 0x09, 0xFB, 0x03, 0xFD, 0x2A, 0x86, 0xE3, 0x8A, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    fs::write(assets.join("preview-swatch.png"), ONE_BY_ONE_PNG)?;
    fs::write(
        assets.join("preview-swatch.png.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "nara.image", settings: ())"#),
    )?;
    let snapshot = assets.join(ROOM);
    let source = editor_play::mount_snapshot(root, &snapshot, None)?;
    let payload = source
        .backend()
        .read_product(AssetProductRef::primary(id), Some(NpakEntryKind::Image))?;
    assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
    let image = ImageAsset::from_cooked(&payload.bytes)?;
    assert_eq!((image.extent().width, image.extent().height), (1, 1));
    assert_only_import_cache(root)?;
    Ok(())
}

fn assert_only_import_cache(root: &Path) -> GameResult<()> {
    let mut state = fs::read_dir(root.join(".nara"))?;
    assert_eq!(state.next().transpose()?.unwrap().file_name(), "cache");
    assert!(state.next().is_none());
    let names: Vec<_> = fs::read_dir(root.join(".nara/cache"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert!(
        names
            .iter()
            .any(|name| name.to_string_lossy().starts_with("bundle-"))
    );
    Ok(())
}

#[test]
fn explicit_archive_only_supplies_products_without_project_sources() -> GameResult<()> {
    let temporary = copy_project()?;
    let root = temporary.path();
    let snapshot = root.join("assets").join(ROOM);
    let archive = root.join("explicit.npak");
    let archive_only = "0193f300-657f-7000-8000-000000000203";
    let idle_track = "0193f300-657f-7000-8000-000000000002";
    let entries = [
        (VAULT_SCENE, NpakEntryKind::Scene, &b"stale scene"[..]),
        (idle_track, NpakEntryKind::Raw, &b"stale music"[..]),
        (archive_only, NpakEntryKind::Raw, &b"archive only"[..]),
    ]
    .map(|(id, kind, bytes)| {
        NpakInput::new(id.parse().unwrap(), kind, bytes, NpakCompression::None)
    });
    fs::write(&archive, encode_npak(&entries)?)?;

    let source = editor_play::mount_snapshot(root, &snapshot, Some(&archive))?;
    assert!(product(&source, VAULT_SCENE, NpakEntryKind::Scene)?.starts_with(b"NSCN"));
    assert_eq!(
        AudioStream::from_cooked(product(&source, idle_track, NpakEntryKind::Audio)?)?.format(),
        AudioStreamFormat::Vorbis
    );
    assert_eq!(
        product(&source, archive_only, NpakEntryKind::Raw)?,
        b"archive only"
    );
    Ok(())
}

fn assert_imported_model(
    source: &RuntimeAssetSource,
    reference: AssetProductRef,
) -> GameResult<()> {
    let backend = source.backend();
    let payload = backend.read_product(reference, Some(NpakEntryKind::Model))?;
    assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
    assert!(payload.bytes.starts_with(b"NMDL"));
    let model = ModelAsset::from_cooked(&payload.bytes)?;
    let (mesh, material) = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .find_map(|primitive| Some((primitive.mesh, primitive.material?)))
        .expect("the robot must have a textured primitive");
    for product in [mesh, material] {
        assert_eq!(product.source_id(), reference.source_id());
        assert!(!product.is_primary());
    }
    MeshAsset::from_cooked(&backend.read_product(mesh, Some(NpakEntryKind::Mesh))?.bytes)?;
    Material3dAsset::from_cooked(
        &backend
            .read_product(material, Some(NpakEntryKind::Material3d))?
            .bytes,
    )?;
    Ok(())
}

#[test]
fn unsaved_room_edits_drive_snapshot_play_and_match_the_shipping_archive() -> GameResult<()> {
    let temporary = copy_project()?;
    let root = temporary.path();
    let project = EditorProject::open(root)?;
    assert_eq!(project.manifest().editor.play, EditorPlayMode::Snapshot);
    let document = project.open_document(&VfsPath::new(ROOM)?)?;
    let scene_path = document
        .path()
        .expect("an opened scene has a path")
        .to_owned();
    let saved_source = fs::read(&scene_path)?;
    let registry = EditorRegistry::new(builtin_component_schemas()?, Default::default())?;
    let prefabs = project.load_prefabs(document.scene(), registry.catalog().components())?;
    let mut session = EditorSession::new(document, registry);
    session.set_prefabs(prefabs.clone())?;
    let (station, cell) = (STATION.parse()?, AMBER_CELL.parse()?);
    let old_station = position(&session, station);
    let old_cell = position(&session, cell);
    assert!(!session.is_dirty());

    let (straight, base_nav) = {
        let base = cook_archive(root)?;
        assert!(
            SceneDocument::read(&scene_path)?
                .entities
                .iter()
                .any(|row| row.prefab.is_some())
        );
        let unflattened = editor_play::mount_snapshot(root, &scene_path, None)?;
        for (id, kind) in [
            (VAULT_SCENE, NpakEntryKind::Scene),
            (drone::VAULT_NAV, NpakEntryKind::NavMesh3d),
        ] {
            assert_eq!(product(&unflattened, id, kind)?, product(&base, id, kind)?);
        }
        let mut baseline = room_app(&base)?;
        assert_station(&baseline, old_station, MOVED_STATION)?;
        assert_cell(&baseline, old_cell);
        let straight = patrol_leg(&baseline);
        assert_eq!(
            straight.len(),
            2,
            "original patrol leg is not straight: {straight:?}"
        );
        assert!(segment_hit(&baseline, straight[0], straight[1])?.is_none());
        walk_to_original_cell(&mut baseline, old_cell)?;
        assert_eq!(phase(&baseline), Phase::ChargeGate);
        (
            straight,
            product(&base, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?,
        )
    };

    let snapshot_path = root.join("preview.scene.ron");
    translate(&mut session, station, MOVED_STATION)?;
    let (detour, moved_nav) = {
        let preview = mount(&session, &prefabs, root, &snapshot_path)?;
        let app = room_app(&preview)?;
        assert_station(&app, MOVED_STATION, old_station)?;
        assert_cell(&app, old_cell);
        let detour = patrol_leg(&app);
        assert_detour(&app, &straight, &detour)?;
        (
            detour,
            product(&preview, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?,
        )
    };
    assert_ne!(base_nav, moved_nav);

    translate(&mut session, cell, MOVED_CELL)?;
    assert!(session.is_dirty());
    let (preview_scene, preview_pickup) = {
        let preview = mount(&session, &prefabs, root, &snapshot_path)?;
        assert_eq!(fs::read(&scene_path)?, saved_source);
        assert_eq!(
            product(&preview, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?,
            moved_nav
        );
        (
            product(&preview, VAULT_SCENE, NpakEntryKind::Scene)?,
            verify_moved_room(&preview, old_station, old_cell, &detour)?,
        )
    };

    assert!(session.undo()?);
    assert_eq!(position(&session, cell), old_cell);
    assert_eq!(position(&session, station), MOVED_STATION);
    assert!(session.undo()?);
    assert_eq!(position(&session, station), old_station);
    assert_eq!(position(&session, cell), old_cell);
    assert!(!session.is_dirty());

    assert!(session.redo()?);
    assert!(session.redo()?);
    session.save()?;
    assert!(!session.is_dirty());
    assert_ne!(fs::read(&scene_path)?, saved_source);
    let shipping = cook_archive(root)?;
    assert_eq!(
        product(&shipping, VAULT_SCENE, NpakEntryKind::Scene)?,
        preview_scene
    );
    assert_eq!(
        product(&shipping, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?,
        moved_nav
    );
    let shipping_pickup = verify_moved_room(&shipping, old_station, old_cell, &detour)?;
    assert_eq!(shipping_pickup, preview_pickup);
    Ok(())
}

#[test]
fn resized_actors_keep_their_geometry_on_restart_and_the_pedestal_stays_visible() -> GameResult<()>
{
    let temporary = copy_project()?;
    let root = temporary.path();
    let mut document = SceneDocument::read(root.join("assets").join(ROOM))?;
    let half_extents = Vec3::new(0.56, 0.44, 0.48);
    let station_center = Vec3::new(1.98, half_extents.y, 4.35);
    let station = authored_row(&mut document, STATION.parse()?);
    station.set(&Transform3d::from_translation(station_center))?;
    station.set(&Collider3dSource {
        half_extents,
        ..Default::default()
    })?;

    let radius = 0.45;
    let cell_center = MOVED_CELL.with_y(1.125);
    let parent_center = Vec3::new(-0.5, 0.5, 2.0);
    let mut parent = SceneEntity::new(
        "0193f300-657f-7000-8000-000000000117".parse()?,
        "Cell mount",
    );
    parent.set(&Transform3d::from_translation(parent_center))?;
    let cell = authored_row(&mut document, AMBER_CELL.parse()?);
    cell.parent = Some(parent.id);
    cell.set(&Transform3d::from_translation(cell_center - parent_center))?;
    cell.set(&Collider3dSource {
        shape: "sphere".into(),
        radius,
        ..Default::default()
    })?;
    document.entities.push(parent);
    let snapshot = root.join("resized.scene.ron");
    document.write(&snapshot)?;

    let preview = editor_play::mount_snapshot(root, &snapshot, None)?;
    let mut app = room_app(&preview)?;
    let actors = app.world().resource::<Run>().actors;
    let assert_sizes = |app: &App| {
        let world = app.world();
        let physics = world.resource::<PhysicsWorld3d>();
        for (entity, center, extents, shape) in [
            (
                actors.station,
                station_center,
                half_extents,
                Collider3d::Cuboid { half_extents },
            ),
            (
                actors.cell,
                cell_center,
                Vec3::splat(radius),
                Collider3d::Sphere { radius },
            ),
        ] {
            assert_visual(world, entity, center);
            let slot = &world.get::<Mesh3d>(entity).unwrap().0;
            let mesh = nara::asset::AssetResolver::resolve(world, Some(slot))
                .value
                .unwrap();
            assert!(mesh.bounds().half_extents().abs_diff_eq(extents, 1e-4));
            let collider = physics
                .colliders()
                .find(|collider| collider.entity == entity)
                .unwrap();
            assert_eq!(collider.shape, &shape);
            assert_eq!(collider.pose.translation, center);
        }
    };
    assert_sizes(&app);
    let caps: Vec<_> = app
        .world()
        .get::<Children>(actors.cell)
        .unwrap()
        .iter()
        .copied()
        .collect();
    assert_eq!(caps.len(), 2);
    for &cap in &caps {
        let transform = app.world().get::<Transform3d>(cap).unwrap();
        let scale = radius / 0.30;
        assert!((transform.translation.y.abs() - 0.28 * scale).abs() < 1e-4);
        assert!(
            transform
                .scale
                .abs_diff_eq(Vec3::new(0.31, 0.087, 0.31) * scale, 1e-4)
        );
    }

    pick_up_cell_to_left(&mut app)?;
    step(&mut app, 1)?;
    let world = app.world_mut()?;
    assert_eq!(
        world.get::<Visibility>(actors.cell),
        Some(&Visibility::Hidden)
    );
    assert!(world.get::<Collider3d>(actors.cell).is_none());
    for cap in caps {
        assert!(!world.get::<InheritedVisibility>(cap).unwrap().get());
    }
    let structure = world
        .query::<(Entity, &Name)>()
        .iter(world)
        .find_map(|(entity, name)| (name.as_str() == "Vault structure").then_some(entity))
        .unwrap();
    let slabs = world.get::<Children>(structure).unwrap();
    for (height, size) in [
        (0.045, Vec3::new(0.99, 0.09, 0.92)),
        (0.11, Vec3::new(0.72, 0.04, 0.66)),
    ] {
        let slab = slabs
            .iter()
            .copied()
            .find(|&entity| {
                world
                    .get::<Transform3d>(entity)
                    .is_some_and(|transform| transform.scale == size)
            })
            .expect("the pedestal slab must be parented to Vault structure");
        assert_eq!(world.get::<Visibility>(slab), Some(&Visibility::Inherited));
        assert_visual(world, slab, cell_center.with_y(height));
    }

    restart(&mut app)?;
    assert_eq!(app.world().resource::<Run>().actors.cell, actors.cell);
    assert_sizes(&app);
    Ok(())
}

#[test]
fn malformed_snapshots_report_room_contract_violations() -> GameResult<()> {
    let temporary = copy_project()?;
    let root = temporary.path();
    let document = SceneDocument::read(root.join("assets").join(ROOM))?;
    let snapshot = root.join("invalid.scene.ron");

    let mut wrong_id = document.clone();
    wrong_id.id = "0193f300-657f-7000-8000-000000000118".parse()?;
    wrong_id.write(&snapshot)?;
    let (mounted, identity) = editor_play::mount_snapshot_with_identity(root, &snapshot, None)?;
    assert_eq!(identity, wrong_id.id);
    assert_ne!(identity.to_string(), VAULT_SCENE);
    room_app(&mounted)?;

    let reject_room = |invalid: &SceneDocument, expected: &str| -> GameResult<()> {
        invalid.write(&snapshot)?;
        let mounted = editor_play::mount_snapshot(root, &snapshot, None)?;
        let error = room_app(&mounted).err().expect("invalid room started");
        assert!(error.to_string().contains(expected), "{error}");
        Ok(())
    };
    for (id, name, size) in [
        (STATION.parse()?, "maintenance station", "half_extents"),
        (AMBER_CELL.parse()?, "amber power cell", "radius"),
    ] {
        let mut scaled = document.clone();
        let row = authored_row(&mut scaled, id);
        let mut transform = row.typed::<Transform3d>()?.unwrap();
        transform.scale = Vec3::splat(1.25);
        row.set(&transform)?;
        reject_room(&scaled, &format!("resize via Collider3dSource.{size}"))?;

        let mut dynamic = document.clone();
        authored_row(&mut dynamic, id).set(&RigidBody3d::Dynamic)?;
        reject_room(&dynamic, &format!("{name} must use a static RigidBody3d"))?;

        let mut missing = document.clone();
        missing.entities.retain(|row| row.id != id);
        reject_room(&missing, &format!("missing the {name}"))?;
    }

    let mut scaled_parent = document;
    let mut parent = SceneEntity::new(
        "0193f300-657f-7000-8000-000000000117".parse()?,
        "Cell mount",
    );
    parent.set(&Transform3d {
        scale: Vec3::ZERO,
        ..Default::default()
    })?;
    authored_row(&mut scaled_parent, AMBER_CELL.parse()?).parent = Some(parent.id);
    scaled_parent.entities.push(parent);
    reject_room(&scaled_parent, "and its ancestors must use unit scale")?;
    Ok(())
}

#[test]
fn cooked_vault_navmesh_severs_closed_doorway_and_interlocks_courier_crossing() -> GameResult<()> {
    use crate::{
        level_geometry::{GATE_CENTER, SECURITY_DOOR_LINK_TAG, VAULT_GEOMETRY},
        security_door::{
            COURIER_SNAP_DISTANCE, COURIER_STAGING, CourierMission, DOOR_DRAIN_THRESHOLD,
            FAR_OBJECTIVE, SecurityDoorInterlock, VaultCourierDrone, capture_snapshot,
            restore_snapshot, step_digest,
        },
    };

    let project = copy_project()?;
    let source = cook_archive(project.path())?;
    let mut live = room_app(&source)?;
    let gate = live
        .world()
        .resource::<SecurityDoorInterlock>()
        .gate_entity();

    let cast_doorway = |app: &App| -> GameResult<Option<Entity>> {
        let world = app.world();
        let hit = world.resource::<PhysicsWorld3d>().cast_ray(
            Vec3::new(0.0, 0.85, -1.20),
            Vec3::NEG_Z,
            2.0,
            PhysicsQueryFilter3d {
                exclude: Some(world.resource::<Run>().actors.player),
                ..Default::default()
            },
        )?;
        Ok(hit.map(|hit| hit.entity))
    };

    // 1. Cooked Recast navmesh must have NO continuous walkable surface bridging the closed door,
    //    must register the doorway off-mesh link, and must refuse cross-door paths while closed.
    {
        let world = live.world();
        let nav = world.resource::<NavMesh3dQuery>();
        let mesh = nav.mesh().expect("cooked vault navmesh must be installed");
        assert!(
            mesh.off_mesh_links()
                .any(|link| link.tag == SECURITY_DOOR_LINK_TAG),
            "cooked vault navmesh is missing the security doorway off-mesh link"
        );
        assert!(
            matches!(
                nav.raycast_outcome(
                    VAULT_GEOMETRY.security_door_link.start,
                    VAULT_GEOMETRY.security_door_link.end,
                ),
                NavRaycastOutcome3d::Hit(hit) if hit.point.z > GATE_CENTER.z
            ),
            "cooked vault navmesh still has a continuous walkable polygon across the doorway"
        );
        let door = world.resource::<SecurityDoorInterlock>();
        assert_eq!(door.policy(), OffMeshLinkPolicy::Closed);
        assert_eq!(door.openness(), 0.0);
        assert_eq!(door.occupancy(), 0);
        assert!(
            nav.find_path(COURIER_STAGING, FAR_OBJECTIVE, COURIER_SNAP_DISTANCE)
                .is_none(),
            "closed doorway must refuse cross-door routes"
        );
        let courier_pose = world.get::<Transform3d>(door.courier_entity()).unwrap();
        assert!(courier_pose.translation.z > GATE_CENTER.z);
    }
    assert_eq!(cast_doorway(&live)?, Some(gate));

    // 2. Opening the interlocked door triggers automatic replan and lets the courier enter the
    //    doorway off-mesh link.
    live.world_mut()?
        .resource_mut::<SecurityDoorInterlock>()
        .request_open();
    let mut entered_mid_crossing = false;
    for _ in 0..240 {
        step(&mut live, 1)?;
        let world = live.world();
        let door = world.resource::<SecurityDoorInterlock>();
        let agent = world.get::<NavAgent3d>(door.courier_entity()).unwrap();
        if let Some(active) = agent.active_off_mesh_link()
            && active.progress >= 0.25
            && active.progress <= 0.70
        {
            entered_mid_crossing = true;
            break;
        }
    }
    assert!(
        entered_mid_crossing,
        "courier never entered the cooked doorway off-mesh link after door opened"
    );
    assert_eq!(cast_doorway(&live)?, None);

    // 3. Requesting door close mid-crossing enters DrainOnly, holds clearance while occupied,
    //    and refuses new cross-door queries.
    live.world_mut()?
        .resource_mut::<SecurityDoorInterlock>()
        .request_close();
    step(&mut live, 3)?;
    {
        let world = live.world();
        let door = world.resource::<SecurityDoorInterlock>();
        assert_eq!(door.policy(), OffMeshLinkPolicy::DrainOnly);
        assert_eq!(door.occupancy(), 1);
        assert!(
            door.progress() > 0.0 && door.progress() <= DOOR_DRAIN_THRESHOLD + 1e-6,
            "door closed past drain clearance while occupied: {}",
            door.progress()
        );
        assert!(
            world
                .resource::<NavMesh3dQuery>()
                .find_path(COURIER_STAGING, FAR_OBJECTIVE, COURIER_SNAP_DISTANCE)
                .is_none(),
            "DrainOnly door must refuse new cross-door routes"
        );
    }
    assert_eq!(cast_doorway(&live)?, None);

    // 4. Snapshot mid-crossing (door mid-transition in DrainOnly + active crosser), restore into
    //    a fresh room_app, and verify bit-identical door pose, occupancy, route, and digest.
    let snapshot = capture_snapshot(live.world())?;
    let mut restored = room_app(&source)?;
    assert_ne!(
        live.world().resource::<SecurityDoorInterlock>().link_id(),
        restored
            .world()
            .resource::<SecurityDoorInterlock>()
            .link_id(),
        "fresh world must allocate a distinct query-local OffMeshLinkId"
    );
    restore_snapshot(restored.world_mut()?, &snapshot)?;
    assert_eq!(step_digest(live.world())?, step_digest(restored.world())?);

    let mut landed_tick = None;
    for tick in 1..=220 {
        step(&mut live, 1)?;
        step(&mut restored, 1)?;

        assert_eq!(
            step_digest(live.world())?,
            step_digest(restored.world())?,
            "cooked mid-crossing replay digest diverged at tick {tick}"
        );

        let live_world = live.world();
        let restored_world = restored.world();
        let live_door = live_world.resource::<SecurityDoorInterlock>();
        let restored_door = restored_world.resource::<SecurityDoorInterlock>();
        assert_eq!(live_door.hinge_angle(), restored_door.hinge_angle());
        assert_eq!(live_door.occupancy(), restored_door.occupancy());
        assert_eq!(live_door.policy(), restored_door.policy());
        if live_door.occupancy() > 0 {
            assert_eq!(live_door.policy(), OffMeshLinkPolicy::DrainOnly);
            assert!(live_door.progress() <= DOOR_DRAIN_THRESHOLD + 1e-6);
        }

        let live_agent = live_world
            .get::<NavAgent3d>(live_door.courier_entity())
            .unwrap();
        let restored_agent = restored_world
            .get::<NavAgent3d>(restored_door.courier_entity())
            .unwrap();
        let live_pose = live_world
            .get::<Transform3d>(live_door.courier_entity())
            .unwrap();
        let restored_pose = restored_world
            .get::<Transform3d>(restored_door.courier_entity())
            .unwrap();
        assert_eq!(live_pose, restored_pose);

        if landed_tick.is_none() && live_agent.active_off_mesh_link().is_none() {
            landed_tick = Some(tick);
        }
        if landed_tick.is_some_and(|landing| tick > landing) {
            assert_eq!(live_agent.remaining(), restored_agent.remaining());
            assert_eq!(
                live_agent.remaining_distance(live_pose.translation),
                restored_agent.remaining_distance(restored_pose.translation)
            );
        }
    }

    assert!(
        landed_tick.is_some(),
        "courier never landed on the far chamber"
    );
    for app in [&live, &restored] {
        let world = app.world();
        let door = world.resource::<SecurityDoorInterlock>();
        assert_eq!(door.policy(), OffMeshLinkPolicy::Closed);
        assert_eq!(door.progress(), 1.0);
        assert_eq!(door.occupancy(), 0);
        assert_eq!(
            world
                .get::<VaultCourierDrone>(door.courier_entity())
                .unwrap()
                .mission,
            CourierMission::Delivered
        );
        assert_eq!(cast_doorway(app)?, Some(door.gate_entity()));
    }
    Ok(())
}

#[test]
fn single_source_wall_drag_and_undo_keeps_raycast_nav_bake_and_reopen_in_sync() -> GameResult<()> {
    use crate::level_geometry::VAULT_GEOMETRY;

    // Part A: single-source static geometry matches committed vault.nav3d.ron, rendered structure,
    // runtime physics, and updates/reverts deterministically when a static wall moves.
    let generated_recipe = VAULT_GEOMETRY.to_nav_recipe_ron(&[ROOM]);
    let committed_recipe = include_str!("../assets/vault.nav3d.ron").replace("\r\n", "\n");
    assert_eq!(generated_recipe, committed_recipe);

    let temporary = copy_project()?;
    let root = temporary.path();
    let recipe_path = root.join("assets/vault.nav3d.ron");
    let scene_path = root.join("assets").join(ROOM);

    let baseline_source = editor_play::mount_snapshot(root, &scene_path, None)?;
    let baseline_nav = product(&baseline_source, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?;
    let mut baseline_app = room_app(&baseline_source)?;
    {
        let world = baseline_app.world_mut()?;
        let mut names = world.query::<(Entity, &Name)>();
        let structure = names
            .iter(world)
            .find_map(|(entity, name)| (name.as_str() == "Vault structure").then_some(entity))
            .expect("Vault structure root");
        let children = world.get::<Children>(structure).unwrap();
        for wall in VAULT_GEOMETRY.walls {
            assert!(
                children.iter().any(|child| {
                    world.get::<Transform3d>(*child).is_some_and(|pose| {
                        pose.translation == wall.center && pose.scale == wall.half_extents * 2.0
                    })
                }),
                "rendered Vault structure missing wall '{}'",
                wall.name
            );
        }
    }

    let moved_geometry = VAULT_GEOMETRY.with_moved_wall(
        4,
        Vec3::new(
            -1.80,
            VAULT_GEOMETRY.walls[4].center.y,
            VAULT_GEOMETRY.walls[4].center.z,
        ),
    );
    fs::write(&recipe_path, moved_geometry.to_nav_recipe_ron(&[ROOM]))?;
    let moved_recipe_source = editor_play::mount_snapshot(root, &scene_path, None)?;
    let moved_recipe_nav = product(
        &moved_recipe_source,
        drone::VAULT_NAV,
        NpakEntryKind::NavMesh3d,
    )?;
    assert_ne!(
        moved_recipe_nav, baseline_nav,
        "moving a static vault wall in VaultLevelGeometry must invalidate the baked navmesh"
    );
    fs::write(&recipe_path, &generated_recipe)?;
    let reverted_recipe_source = editor_play::mount_snapshot(root, &scene_path, None)?;
    assert_eq!(
        product(
            &reverted_recipe_source,
            drone::VAULT_NAV,
            NpakEntryKind::NavMesh3d
        )?,
        baseline_nav
    );

    // Part B: dragging an authored interior wall in EditorSession updates raycast, nav path, and
    // cooked nav bake dependency; undoing and reopening restores bit-identical results.
    const BAFFLE_WALL: &str = "0193f300-657f-7000-8000-000000000199";
    const WALL_CLEAR: Vec3 = Vec3::new(-2.10, 0.76, -0.95);
    const WALL_BLOCKING: Vec3 = Vec3::new(0.0, 0.76, 0.40);
    const WALL_HALF: Vec3 = Vec3::new(0.14, 0.76, 0.48);
    const LANE_START: Vec3 = Vec3::new(-1.80, 0.0, 0.40);
    const LANE_END: Vec3 = Vec3::new(1.80, 0.0, 0.40);

    let wall_id: EntityUuid = BAFFLE_WALL.parse()?;
    let mut authored = SceneDocument::read(&scene_path)?;
    let mut wall_row = SceneEntity::new(wall_id, "Interior baffle wall");
    wall_row.set(&Transform3d::from_translation(WALL_CLEAR))?;
    wall_row.set(&Collider3dSource {
        shape: "cuboid".into(),
        half_extents: WALL_HALF,
        ..Default::default()
    })?;
    authored.entities.push(wall_row);
    authored.write(&scene_path)?;

    let project = EditorProject::open(root)?;
    let document = project.open_document(&VfsPath::new(ROOM)?)?;
    let registry = EditorRegistry::new(builtin_component_schemas()?, Default::default())?;
    let prefabs = project.load_prefabs(document.scene(), registry.catalog().components())?;
    let mut session = EditorSession::new(document, registry);
    session.set_prefabs(prefabs.clone())?;
    let snapshot_path = root.join("wall-drag-preview.scene.ron");

    let lane_raycast = |app: &App, from: Vec3, to: Vec3| -> GameResult<Option<Entity>> {
        let start = from.with_y(0.50);
        let direction = to.with_y(0.50) - start;
        let world = app.world();
        let hit = world.resource::<PhysicsWorld3d>().cast_ray(
            start,
            direction,
            direction.length(),
            PhysicsQueryFilter3d {
                exclude: Some(world.resource::<Run>().actors.player),
                ..Default::default()
            },
        )?;
        Ok(hit.map(|hit| hit.entity))
    };

    let lane_path = |app: &App| -> Vec<Vec3> {
        app.world()
            .resource::<NavMesh3dQuery>()
            .find_path(LANE_START, LANE_END, 0.5)
            .expect("mid-chamber lane must remain navigable")
            .points()
            .to_vec()
    };

    let base_source = cook_archive(root)?;
    let base_nav = product(&base_source, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?;
    let base_scene = product(&base_source, VAULT_SCENE, NpakEntryKind::Scene)?;
    let base_app = room_app(&base_source)?;
    let straight = lane_path(&base_app);
    assert_eq!(
        straight.len(),
        2,
        "unobstructed mid-chamber lane must be straight: {straight:?}"
    );
    assert!(lane_raycast(&base_app, LANE_START, LANE_END)?.is_none());

    // Drag wall across the mid-chamber lane.
    translate(&mut session, wall_id, WALL_BLOCKING)?;
    assert_eq!(position(&session, wall_id), WALL_BLOCKING);
    let dragged_source = mount(&session, &prefabs, root, &snapshot_path)?;
    let dragged_nav = product(&dragged_source, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?;
    assert_ne!(
        dragged_nav, base_nav,
        "dragging a static wall must invalidate and rebake the navmesh"
    );
    let dragged_app = room_app(&dragged_source)?;
    let wall_entity = {
        let scenes = dragged_app.world().resource::<SceneManager>();
        scenes.entities(scenes.main_instance().unwrap()).unwrap()[&wall_id]
    };
    assert_eq!(
        lane_raycast(&dragged_app, LANE_START, LANE_END)?,
        Some(wall_entity),
        "raycast must hit the dragged wall at its new location"
    );
    let detour = lane_path(&dragged_app);
    assert!(
        detour.len() > 2,
        "navmesh path must detour around the dragged wall: {detour:?}"
    );
    for segment in detour.windows(2) {
        assert!(
            lane_raycast(&dragged_app, segment[0], segment[1])?.is_none(),
            "detour segment crosses solid geometry: {segment:?}"
        );
    }

    // Undo the wall drag and verify raycast, path, and baked navmesh match baseline identically.
    assert!(session.undo()?);
    assert_eq!(position(&session, wall_id), WALL_CLEAR);
    assert!(!session.is_dirty());
    let undone_source = mount(&session, &prefabs, root, &snapshot_path)?;
    assert_eq!(
        product(&undone_source, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?,
        base_nav
    );
    let undone_app = room_app(&undone_source)?;
    assert!(lane_raycast(&undone_app, LANE_START, LANE_END)?.is_none());
    assert_eq!(lane_path(&undone_app), straight);

    // Save, reopen the project, and verify reopened state + shipping cook match identically.
    session.save()?;
    let reopened_project = EditorProject::open(root)?;
    let reopened_doc = reopened_project.open_document(&VfsPath::new(ROOM)?)?;
    let reopened_pos = reopened_doc
        .scene()
        .entities
        .iter()
        .find(|row| row.id == wall_id)
        .unwrap()
        .typed::<Transform3d>()?
        .unwrap()
        .translation;
    assert_eq!(reopened_pos, WALL_CLEAR);

    let recooked = cook_archive(root)?;
    assert_eq!(
        product(&recooked, VAULT_SCENE, NpakEntryKind::Scene)?,
        base_scene
    );
    assert_eq!(
        product(&recooked, drone::VAULT_NAV, NpakEntryKind::NavMesh3d)?,
        base_nav
    );
    let recooked_app = room_app(&recooked)?;
    assert!(lane_raycast(&recooked_app, LANE_START, LANE_END)?.is_none());
    assert_eq!(lane_path(&recooked_app), straight);
    Ok(())
}

fn authored_row(document: &mut SceneDocument, entity: EntityUuid) -> &mut SceneEntity {
    document
        .entities
        .iter_mut()
        .find(|row| row.id == entity)
        .unwrap()
}

fn copy_project() -> GameResult<tempfile::TempDir> {
    let temporary = tempfile::tempdir()?;
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::copy(source.join("nara.toml"), temporary.path().join("nara.toml"))?;
    copy_assets(&source.join("assets"), &temporary.path().join("assets"))?;
    Ok(temporary)
}

fn copy_assets(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_assets(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn cook_archive(root: &Path) -> GameResult<RuntimeAssetSource> {
    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
        .map_err(|error| format!("cooking {} failed with {error}", root.display()))?;
    Ok(RuntimeAssetSource::from_npak(report.archive)?)
}

fn translate(session: &mut EditorSession, entity: EntityUuid, translation: Vec3) -> GameResult<()> {
    let transform = Transform3d::from_translation(translation).encode_component()?;
    assert!(session.apply(EditorCommand::SetField {
        entities: vec![entity],
        component: ComponentTypeId::new(Transform3d::COMPONENT_ID),
        path: "translation".parse()?,
        value: transform.field("translation")?.clone(),
    })?);
    Ok(())
}

fn position(session: &EditorSession, entity: EntityUuid) -> Vec3 {
    session
        .document()
        .scene()
        .entities
        .iter()
        .find(|row| row.id == entity)
        .unwrap()
        .typed::<Transform3d>()
        .unwrap()
        .unwrap()
        .translation
}

fn mount(
    session: &EditorSession,
    prefabs: &BTreeMap<AssetId, SceneDocument>,
    root: &Path,
    snapshot: &Path,
) -> GameResult<RuntimeAssetSource> {
    flatten_snapshot(
        session.document().scene(),
        prefabs,
        session.registry().catalog(),
    )?
    .ok_or("Relay Vault's prefabs did not flatten for Play")?
    .write(snapshot)?;
    editor_play::mount_snapshot(root, snapshot, None)
}

fn product(source: &RuntimeAssetSource, id: &str, kind: NpakEntryKind) -> GameResult<Vec<u8>> {
    Ok(source.backend().read_asset(id.parse()?, Some(kind))?)
}

fn room_app(source: &RuntimeAssetSource) -> GameResult<App> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?
        .add_plugins(RenderPlugin::default())?;
    install_game(&mut app, RenderTarget::PrimaryWindow, source, false)?;
    step(&mut app, 12)?;
    let world = app.world();
    let scenes = world.resource::<SceneManager>();
    let entities = scenes.entities(scenes.main_instance().unwrap()).unwrap();
    let actors = world.resource::<Run>().actors;
    assert_eq!(actors.station, entities[&STATION.parse::<EntityUuid>()?]);
    assert_eq!(actors.cell, entities[&AMBER_CELL.parse::<EntityUuid>()?]);
    Ok(app)
}

fn assert_visual(world: &World, entity: Entity, center: Vec3) {
    assert_eq!(
        world
            .get::<GlobalTransform3d>(entity)
            .unwrap()
            .translation(),
        center
    );
    assert!(world.get::<Mesh3d>(entity).is_some());
    assert!(world.get::<StandardMaterial>(entity).is_some());
    assert!(world.get::<InheritedVisibility>(entity).unwrap().get());
}

fn assert_station(app: &App, center: Vec3, empty: Vec3) -> GameResult<()> {
    let world = app.world();
    let station = world.resource::<Run>().actors.station;
    assert_visual(world, station, center);
    assert!(matches!(
        world.get::<OutlineGeometry>(station),
        Some(OutlineGeometry::Occluder)
    ));
    let physics = world.resource::<PhysicsWorld3d>();
    let down = |point| {
        physics.cast_ray(
            point + Vec3::Y,
            Vec3::NEG_Y,
            1.0,
            PhysicsQueryFilter3d::default(),
        )
    };
    let hit = down(center)?.expect("station must be solid at its authored position");
    assert_eq!(hit.entity, station);
    assert!(hit.point.abs_diff_eq(center + Vec3::Y * 0.32, 1e-4));
    assert!(down(empty)?.is_none(), "solid collider left at {empty:?}");
    Ok(())
}

fn assert_cell(app: &App, center: Vec3) {
    let world = app.world();
    let cell = world.resource::<Run>().actors.cell;
    assert_visual(world, cell, center);
    let physics = world.resource::<PhysicsWorld3d>();
    assert!(physics.colliders().any(|collider| {
        collider.entity == cell && collider.sensor && collider.pose.translation == center
    }));
}

fn patrol_leg(app: &App) -> Vec<Vec3> {
    app.world()
        .resource::<NavMesh3dQuery>()
        .find_path(drone::STOPS[1], drone::STOPS[2], 0.26)
        .expect("the maintenance drone must still reach both stops")
        .points()
        .to_vec()
}

fn segment_hit(app: &App, start: Vec3, end: Vec3) -> GameResult<Option<Entity>> {
    let start = start.with_y(MOVED_STATION.y);
    let direction = end.with_y(MOVED_STATION.y) - start;
    let world = app.world();
    let hit = world.resource::<PhysicsWorld3d>().cast_ray(
        start,
        direction,
        direction.length(),
        PhysicsQueryFilter3d {
            exclude: Some(world.resource::<Run>().actors.player),
            ..Default::default()
        },
    )?;
    Ok(hit.map(|hit| hit.entity))
}

fn assert_detour(app: &App, straight: &[Vec3], detour: &[Vec3]) -> GameResult<()> {
    let station = app.world().resource::<Run>().actors.station;
    assert_eq!(segment_hit(app, straight[0], straight[1])?, Some(station));
    assert!(
        detour.len() > 2,
        "blocked patrol leg did not detour: {detour:?}"
    );
    assert!(detour[0].abs_diff_eq(straight[0], 1e-4));
    assert!(detour[detour.len() - 1].abs_diff_eq(straight[1], 1e-4));
    for segment in detour.windows(2) {
        assert!(
            segment_hit(app, segment[0], segment[1])?.is_none(),
            "detour crosses solid geometry: {segment:?}"
        );
    }
    Ok(())
}

fn step(app: &mut App, ticks: usize) -> GameResult<()> {
    for _ in 0..ticks {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
    }
    Ok(())
}

fn key(app: &mut App, key: KeyCode, phase: ButtonTransitionPhase) -> GameResult<()> {
    app.world_mut()?
        .write_message(simulation::key_edge(key, phase))
        .ok_or("Relay Vault input queue is unavailable")?;
    Ok(())
}

fn phase(app: &App) -> Phase {
    app.world().resource::<Run>().phase
}

fn player_position(app: &App) -> Vec3 {
    let world = app.world();
    world
        .get::<Transform3d>(world.resource::<Run>().actors.player)
        .unwrap()
        .translation
}

fn walk_to_original_cell(app: &mut App, original: Vec3) -> GameResult<()> {
    use ButtonTransitionPhase::{Pressed, Released};
    key(app, KeyCode::KeyW, Pressed)?;
    step(app, 38)?;
    key(app, KeyCode::Space, Pressed)?;
    step(app, 1)?;
    key(app, KeyCode::Space, Released)?;
    for _ in 0..60 {
        if player_position(app).z <= original.z {
            break;
        }
        step(app, 1)?;
    }
    key(app, KeyCode::KeyW, Released)?;
    step(app, 25)?;
    assert!(
        player_position(app).abs_diff_eq(original, 0.08),
        "player never reached the original cell at {original:?}"
    );
    Ok(())
}

fn restart(app: &mut App) -> GameResult<()> {
    key(app, KeyCode::KeyR, ButtonTransitionPhase::Pressed)?;
    step(app, 1)?;
    key(app, KeyCode::KeyR, ButtonTransitionPhase::Released)?;
    assert_eq!(phase(app), Phase::FindCell);
    assert_eq!(player_position(app), simulation::START);
    Ok(())
}

fn pick_up_cell_to_left(app: &mut App) -> GameResult<()> {
    use ButtonTransitionPhase::{Pressed, Released};
    key(app, KeyCode::KeyA, Pressed)?;
    for _ in 0..36 {
        step(app, 1)?;
        if phase(app) == Phase::ChargeGate {
            break;
        }
    }
    key(app, KeyCode::KeyA, Released)?;
    assert_eq!(
        phase(app),
        Phase::ChargeGate,
        "moving to the edited cell did not collect it"
    );
    Ok(())
}

fn verify_moved_room(
    source: &RuntimeAssetSource,
    old_station: Vec3,
    old_cell: Vec3,
    detour: &[Vec3],
) -> GameResult<(u64, Vec3)> {
    let mut app = room_app(source)?;
    assert_station(&app, MOVED_STATION, old_station)?;
    assert_cell(&app, MOVED_CELL);
    assert_eq!(patrol_leg(&app), detour);

    walk_to_original_cell(&mut app, old_cell)?;
    assert_eq!(
        phase(&app),
        Phase::FindCell,
        "picked up a cell at its old position"
    );
    restart(&mut app)?;
    pick_up_cell_to_left(&mut app)?;
    let pickup = (
        app.world().resource::<FixedTime>().tick(),
        player_position(&app),
    );
    assert!(
        pickup.1.distance(MOVED_CELL) < 0.61,
        "picked up the cell from {:?}",
        pickup.1
    );
    let cell = app.world().resource::<Run>().actors.cell;
    assert_eq!(
        app.world().get::<Visibility>(cell),
        Some(&Visibility::Hidden)
    );
    assert!(app.world().get::<Collider3d>(cell).is_none());
    restart(&mut app)?;
    assert_eq!(app.world().resource::<Run>().actors.cell, cell);
    assert_cell(&app, MOVED_CELL);
    Ok(pickup)
}
