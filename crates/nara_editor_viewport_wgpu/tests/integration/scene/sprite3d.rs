use super::*;
mod ai;
use nara_editor_core::viewport3d::GizmoSpace;
use nara_editor_core::{EditorDocument, EditorRegistry, EditorSession, ToolMode};
use nara_editor_viewport_wgpu::{
    AssetRevision, OverlaySettings3d, ViewportGpu, ViewportLayout, ViewportMode,
    ViewportSnapshotRequest,
};
use nara_render_core::gpu::GpuContext;
use nara_scene::components::{Sprite3dFacingModeSource, Sprite3dSource, SpriteAnimatorSource};
use nara_sprite_anim::{
    Clip, Frame, PlaybackMode, SpriteAnimationSet, SpriteAnimator, SpriteFrameState, TextureRegion,
};

const BOOK: &str = "assets/walk.flipbook.ron";
fn clip(order: [usize; 2]) -> Clip {
    Clip::new(
        PlaybackMode::Loop,
        order.map(|index| {
            let region = TextureRegion::new(Vec2::new(index as f32 * 0.5, 0.), Vec2::new(0.5, 1.));
            Frame::new(region, Duration::from_millis(100)).unwrap()
        }),
    )
    .unwrap()
}

fn fixture(root: &std::path::Path) -> (SceneDocument, PreviewAssets, PreviewScene) {
    // Red and green frames. Only the first frame has transparent corners.
    let mut pixels = Vec::new();
    for y in 0..8 {
        for x in 0..16 {
            let rgba = if x >= 8 {
                [0, 255, 0, 255]
            } else if (2..6).contains(&x) || (2..6).contains(&y) {
                [255, 0, 0, 255]
            } else {
                [0; 4]
            };
            pixels.extend(rgba);
        }
    }
    write_image(
        root,
        "assets/atlas.png",
        asset_id(1),
        &nara_render_host::encode_rgba8_png(16, 8, &pixels).unwrap(),
    );
    let set =
        SpriteAnimationSet::new([("walk".into(), clip([0, 1])), ("back".into(), clip([1, 0]))])
            .unwrap();
    fs::write(root.join(BOOK), set.to_ron().unwrap()).unwrap();
    write_sidecar(
        root,
        BOOK,
        asset_id(2),
        nara_asset::SPRITE_ANIMATION_IMPORTER,
    );
    let mut row = SceneEntity::new(entity_id(1), "Actor");
    row.set(&Sprite3dSource {
        image: Some(AssetProductRef::primary(asset_id(1))),
        flipbook: Some(asset_id(2)),
        flipbook_clip: Some("walk".into()),
        pivot: Vec2::ZERO,
        size: Vec2::splat(2.),
        facing_mode: Sprite3dFacingModeSource::Spherical,
        ..Default::default()
    })
    .unwrap();
    let doc = document(vec![row]);
    let assets = PreviewAssets::load(
        &doc,
        &DirAssetSource::new(root).unwrap(),
        &scan(root),
        &PreviewAssets::default(),
    )
    .unwrap();
    assert_eq!(assets.diagnostics().count(), 0);
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert!(scene.has_3d());
    assert!(scene.parity_3d().proxies.is_empty());
    (doc, assets, scene)
}

fn camera() -> ViewportCamera3D {
    ViewportCamera3D::new(
        PanelSize::new(384., 384.).unwrap(),
        Vec3::X * 4.,
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap()
}
fn render_input(scene: &mut PreviewScene, selected: bool) -> nara_render_core::gpu::RenderInput {
    let selection = [entity_id(1)];
    scene
        .render_input_3d(
            camera(),
            Extent2d::new(384, 384).unwrap(),
            CameraShading3d::Lit,
            if selected { &selection } else { &[] },
        )
        .unwrap()
}
fn snapshot(
    doc: &SceneDocument,
    scene: &PreviewScene,
) -> nara_editor_viewport_wgpu::ViewportSnapshot {
    let session = EditorSession::new(
        EditorDocument::new(doc.clone()).unwrap(),
        EditorRegistry::default(),
    );
    scene.snapshot(ViewportSnapshotRequest {
        document: doc,
        selection: session.selection(),
        stamp: PreviewStamp {
            document: session.stamp(),
            assets: AssetRevision::default(),
        },
        camera: camera(),
        layout: ViewportLayout {
            origin: Vec2::ZERO,
            size: camera().panel_size(),
            scale: 1.,
        },
        mode: ViewportMode::ThreeD,
        tool: ToolMode::Move,
        space: GizmoSpace::World,
        active_handle: None,
    })
}
fn border(doc: &SceneDocument, scene: &PreviewScene) -> nara_editor_gizmo::OverlayFrame3d {
    let (overlay, _) = scene.overlay_3d(
        &snapshot(doc, scene),
        OverlaySettings3d {
            show_grid: false,
            show_colliders: false,
            drop_preview: None,
            debug: &Default::default(),
        },
    );
    overlay
}

#[test]
fn sprite3d_playback_picking_scrubbing_and_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, assets, mut scene) = fixture(dir.path());
    let id = entity_id(1);
    let entity = scene.entity(id).unwrap();
    let index = |scene: &PreviewScene| {
        scene
            .world()
            .get::<SpriteFrameState>(entity)
            .unwrap()
            .frame_index
    };
    render_input(&mut scene, true);
    assert_eq!(index(&scene), 0);
    let overlay = border(&doc, &scene);
    let mut edges = 0;
    for primitive in &overlay.primitives {
        if let nara_editor_gizmo::OverlayPrimitive3d::Line { from, to, .. } = primitive {
            assert!(from.x.abs() < 1e-5 && to.x.abs() < 1e-5);
            assert!((from.distance(*to) - 2.).abs() < 1e-5);
            edges += 1;
        }
    }
    assert_eq!(edges, 4);
    assert!(scene.has_active_3d_flipbooks());
    let pick = |scene: &PreviewScene, point| {
        let (cursor, _) = camera().world_to_panel(point).unwrap();
        snapshot(&doc, scene).select(cursor, cursor, false)
    };
    let corner = Vec3::new(0., 0.8, 0.8);
    assert_eq!(pick(&scene, Vec3::ZERO), [id]);
    let (min, _) = camera().world_to_panel(Vec3::new(0., -1.1, 1.1)).unwrap();
    let (max, _) = camera().world_to_panel(Vec3::new(0., 1.1, -1.1)).unwrap();
    assert_eq!(snapshot(&doc, &scene).select(min, max, false), [id]);
    assert!(pick(&scene, corner).is_empty());
    assert!(!scene.tick_3d_flipbooks(Duration::from_millis(60)).unwrap());
    assert!(scene.tick_3d_flipbooks(Duration::from_millis(50)).unwrap());
    assert_eq!(pick(&scene, corner), [id]);
    doc.entities[0].name = "Renamed".into();
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_eq!(
        scene
            .world()
            .get::<SpriteAnimator>(entity)
            .unwrap()
            .elapsed(),
        Duration::from_millis(110)
    );
    assert_eq!(index(&scene), 1);
    let unsaved = clip([1, 0]);
    assert!(
        scene
            .preview_flipbook(Some((id, &unsaved, Duration::from_millis(120))))
            .unwrap()
    );
    render_input(&mut scene, true);
    assert_eq!(index(&scene), 1);
    assert_eq!(
        scene
            .world()
            .get::<SpriteFrameState>(entity)
            .unwrap()
            .region
            .unwrap()
            .min,
        Vec2::ZERO
    );
    assert!(!scene.has_active_3d_flipbooks());
    assert!(scene.preview_flipbook(None).unwrap());
    assert_eq!(
        scene
            .world()
            .get::<SpriteFrameState>(entity)
            .unwrap()
            .region
            .unwrap()
            .min
            .x,
        0.5
    );
    scene.sync_hidden(&[id].into_iter().collect()).unwrap();
    assert!(!scene.has_active_3d_flipbooks());
    assert!(!scene.tick_3d_flipbooks(Duration::from_millis(100)).unwrap());
}

#[test]
fn sprite3d_inactive_layers_and_single_frames_do_not_wake_the_viewport() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut doc, assets, mut scene) = fixture(root);
    doc.entities[0]
        .set(&RenderLayers::from_layers(&[3]))
        .unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    render_input(&mut scene, false);
    assert!(!scene.has_active_3d_flipbooks());
    assert!(snapshot(&doc, &scene).candidates.is_empty());
    doc.entities[0].set(&RenderLayers::DEFAULT).unwrap();
    let single = Clip::new(PlaybackMode::Loop, [clip([0, 1]).frames()[0].clone()]).unwrap();
    let set = SpriteAnimationSet::new([("walk".into(), single)]).unwrap();
    fs::write(root.join(BOOK), set.to_ron().unwrap()).unwrap();
    let updated = PreviewAssets::load(
        &doc,
        &DirAssetSource::new(root).unwrap(),
        &scan(root),
        &assets,
    )
    .unwrap();
    assert!(!updated.same_content(&assets));
    scene.install_document(&doc, Some(&updated)).unwrap();
    assert!(!scene.has_active_3d_flipbooks());
    assert!(!scene.tick_3d_flipbooks(Duration::from_millis(100)).unwrap());
}

#[test]
fn sprite3d_sibling_binding_and_stale_flipbook_retention() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut doc, assets, mut scene) = fixture(root);
    let row = &mut doc.entities[0];
    let mut source = row.typed::<Sprite3dSource>().unwrap().unwrap();
    source.flipbook = None;
    source.flipbook_clip = None;
    row.set(&source).unwrap();
    row.set(&SpriteAnimatorSource {
        set: asset_id(2),
        clip: "back".into(),
    })
    .unwrap();
    let load = || {
        PreviewAssets::load(
            &doc,
            &DirAssetSource::new(root).unwrap(),
            &scan(root),
            &assets,
        )
        .unwrap()
    };
    assert!(load().same_content(&assets));
    fs::write(root.join(BOOK), "(").unwrap();
    let stale = load();
    assert_eq!(stale.diagnostics().count(), 1);
    scene.install_document(&doc, Some(&stale)).unwrap();
    assert_eq!(
        scene
            .world()
            .get::<SpriteAnimator>(scene.entity(entity_id(1)).unwrap())
            .unwrap()
            .clip(),
        "back"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn sprite3d_vulkan_frames_and_selection_border() {
    let dir = tempfile::tempdir().unwrap();
    let (doc, _, mut scene) = fixture(dir.path());
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::VULKAN;
    let context = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    assert_eq!(context.adapter().get_info().backend, wgpu::Backend::Vulkan);
    let mut gpu = ViewportGpu::new(context).unwrap();
    let mut draw = |scene: &mut PreviewScene, selected, name: &str| {
        let input = render_input(scene, selected);
        let overlay = border(&doc, scene);
        let lines = overlay
            .primitives
            .iter()
            .filter(|primitive| {
                matches!(
                    primitive,
                    nara_editor_gizmo::OverlayPrimitive3d::Line { .. }
                )
            })
            .count();
        assert_eq!(lines, if selected { 4 } else { 0 });
        gpu.update_spatial_overlay(Some(overlay));
        let frame = gpu.render(scene.world(), &input).unwrap();
        if let Some(path) = std::env::var_os("NARA_SPRITE3D_PREVIEW_CAPTURE") {
            gpu.save_viewport_png(&frame.output, &std::path::PathBuf::from(path).join(name))
                .unwrap();
        }
        gpu.read_pixels(&frame.output).unwrap()
    };
    let first = draw(&mut scene, false, "red.png");
    let center = (192 * 384 + 192) * 4;
    assert!(first[center] > first[center + 1].saturating_add(30));
    assert!(scene.tick_3d_flipbooks(Duration::from_millis(110)).unwrap());
    let second = draw(&mut scene, false, "green.png");
    assert!(second[center + 1] > second[center].saturating_add(30));
    let selected = draw(&mut scene, true, "selected.png");
    let orange = selected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(second.as_chunks::<4>().0)
        .filter(|(a, b)| a[0] > 180 && a[1] > 80 && a[0] > a[2] && a[0] > b[0].saturating_add(30))
        .count();
    assert!(orange > 100, "only {orange} selection pixels");
    ai::capture(&mut gpu, &doc);
}

#[test]
fn removed_or_reidentified_flipbooks_unpublish_the_last_good_set() {
    for replace in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (doc, assets, mut scene) = fixture(root);
        let old = scan(root);
        let handle = scene
            .world()
            .get::<SpriteAnimator>(scene.entity(entity_id(1)).unwrap())
            .unwrap()
            .set();
        if replace {
            write_sidecar(
                root,
                BOOK,
                asset_id(9),
                nara_asset::SPRITE_ANIMATION_IMPORTER,
            );
        } else {
            fs::remove_file(root.join(BOOK)).unwrap();
        }
        let db = if replace { scan(root) } else { old };
        let updated =
            PreviewAssets::load(&doc, &DirAssetSource::new(root).unwrap(), &db, &assets).unwrap();
        scene.install_document(&doc, Some(&updated)).unwrap();
        let entity = scene.entity(entity_id(1)).unwrap();
        assert!(
            scene
                .world()
                .resource::<Assets<SpriteAnimationSet>>()
                .get(handle)
                .is_none()
        );
        assert!(scene.world().get::<SpriteAnimator>(entity).is_none());
        assert!(scene.world().get::<SpriteFrameState>(entity).is_none());
        assert!(!scene.has_active_3d_flipbooks());
    }
}

#[test]
fn aseprite_sibling_overrides_inline_binding_and_animates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut doc, assets, mut scene) = fixture(root);
    let path = "assets/hero.aseprite.json";
    fs::write(
        root.join(path),
        r#"{"frames":{
        "a":{"frame":{"x":0,"y":0,"w":8,"h":8},"duration":25},
        "b":{"frame":{"x":8,"y":0,"w":8,"h":8},"duration":50}},
        "meta":{"size":{"w":16,"h":8}}}"#,
    )
    .unwrap();
    write_sidecar(root, path, asset_id(3), nara_asset::ASEPRITE_IMPORTER);
    doc.entities[0]
        .set(&SpriteAnimatorSource {
            set: asset_id(3),
            clip: "default".into(),
        })
        .unwrap();
    fs::write(root.join(BOOK), "(").unwrap();
    let updated = PreviewAssets::load(
        &doc,
        &DirAssetSource::new(root).unwrap(),
        &scan(root),
        &assets,
    )
    .unwrap();
    assert_eq!(updated.diagnostics().count(), 0);
    scene.install_document(&doc, Some(&updated)).unwrap();
    assert!(scene.tick_3d_flipbooks(Duration::from_millis(26)).unwrap());
    assert_eq!(
        scene
            .world()
            .get::<SpriteFrameState>(scene.entity(entity_id(1)).unwrap())
            .unwrap()
            .frame_index,
        1
    );
}

#[test]
fn completed_once_resumes_on_repeating_reload_and_keeps_time_on_frame_edits() {
    for mode in [PlaybackMode::Loop, PlaybackMode::PingPong] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (doc, assets, mut scene) = fixture(root);
        let reload = |scene: &mut PreviewScene, mode, order| {
            let animation = Clip::new(mode, clip(order).frames().iter().cloned()).unwrap();
            let set = SpriteAnimationSet::new([("walk".into(), animation)]).unwrap();
            fs::write(root.join(BOOK), set.to_ron().unwrap()).unwrap();
            let updated = PreviewAssets::load(
                &doc,
                &DirAssetSource::new(root).unwrap(),
                &scan(root),
                &assets,
            )
            .unwrap();
            scene.install_document(&doc, Some(&updated)).unwrap();
        };
        reload(&mut scene, PlaybackMode::Once, [0, 1]);
        scene.tick_3d_flipbooks(Duration::from_millis(250)).unwrap();
        assert!(!scene.has_active_3d_flipbooks());
        reload(&mut scene, mode, [0, 1]);
        assert!(scene.has_active_3d_flipbooks());
        scene.tick_3d_flipbooks(Duration::from_millis(60)).unwrap();
        reload(&mut scene, mode, [1, 0]);
        assert_eq!(
            scene
                .world()
                .get::<SpriteAnimator>(scene.entity(entity_id(1)).unwrap())
                .unwrap()
                .elapsed(),
            Duration::from_millis(60)
        );
    }
}

#[test]
fn equal_depth_uses_draw_order_and_transparent_cards_do_not_request_ticks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, assets, mut scene) = fixture(dir.path());
    let mut second = doc.entities[0].clone();
    second.id = entity_id(2);
    let mut sprite = second.typed::<Sprite3dSource>().unwrap().unwrap();
    sprite.sort_order = 10.0;
    second.set(&sprite).unwrap();
    doc.entities.push(second);
    scene.install_document(&doc, Some(&assets)).unwrap();
    render_input(&mut scene, false);
    let (cursor, _) = camera().world_to_panel(Vec3::ZERO).unwrap();
    assert_eq!(
        snapshot(&doc, &scene).select(cursor, cursor, false),
        [entity_id(2)]
    );
    doc.entities.pop();
    sprite.tint.a = 0.;
    doc.entities[0].set(&sprite).unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert!(!scene.has_active_3d_flipbooks());
}

#[test]
fn transparent_sprite_corner_still_picks_the_colocated_model() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut doc, assets, mut scene) = fixture(root);
    let path = "assets/cube.glb";
    let mesh = nara_geometry_gen::cuboid(Vec3::splat(2.)).unwrap();
    fs::write(
        root.join(path),
        nara_asset::model::export_mesh_to_glb(&mesh, &Default::default()).unwrap(),
    )
    .unwrap();
    write_sidecar(root, path, asset_id(3), nara_asset::MODEL_IMPORTER);
    doc.entities[0]
        .set(&ModelScene3dSource {
            model: AssetProductRef::primary(asset_id(3)),
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
    let mixed = PreviewAssets::load(
        &doc,
        &DirAssetSource::new(root).unwrap(),
        &scan(root),
        &assets,
    )
    .unwrap();
    scene.install_document(&doc, Some(&mixed)).unwrap();
    render_input(&mut scene, false);
    let picks = snapshot(&doc, &scene);
    assert_eq!(picks.candidates.len(), 2);
    let (corner, _) = camera().world_to_panel(Vec3::new(0., 0.8, 0.8)).unwrap();
    assert_eq!(picks.select(corner, corner, false), [entity_id(1)]);
}
