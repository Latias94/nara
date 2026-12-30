#[path = "../../tests/support/viewport.rs"]
mod fixtures;
use super::*;
use crate as nara_editor;
use fixtures::*;
use fret_render::UiSurface;

use nara_core::{AssetId, vfs::DirAssetSource};
use nara_scene::spatial::Transform;

#[test]
fn ai_overlay_publication_respects_visibility_and_scene_changes() {
    let (_copy, mut ws) = crate::workspace::fixture();
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    let snapshot = AiOverlaySnapshot {
        tick: 17,
        ..Default::default()
    };
    viewport.dirty = false;
    viewport.set_ai_overlay(&snapshot);
    assert!(viewport.dirty && !viewport.show_ai_overlay());
    assert_eq!(viewport.preview_scene().ai_overlay(), &snapshot);
    viewport.dirty = false;
    viewport.set_show_ai_overlay(true);
    assert!(viewport.dirty && viewport.show_ai_overlay());
    viewport.dirty = false;
    viewport.clear_ai_overlay();
    assert!(viewport.dirty && viewport.show_ai_overlay());
    assert_eq!(viewport.preview_scene().ai_overlay(), &Default::default());
    viewport.set_ai_overlay(&snapshot);
    open_spatial_tab(&mut ws);
    viewport.sync_workspace(&ws);
    assert!(viewport.show_ai_overlay());
    assert_eq!(viewport.preview_scene().ai_overlay(), &Default::default());
}

#[test]
fn spatial_workspace_camera_pick_transform_snap_and_history_round_trip() {
    use nara_core::Quat;
    use nara_editor_core::EditorCommand;
    use nara_editor_core::viewport3d::GizmoHandle3d;
    use nara_scene::{authoring::SceneEntity, spatial::Transform};
    let (_copy, mut ws) = crate::workspace::fixture();
    let id = open_spatial_tab(&mut ws);
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::TwoD);
    let target = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut row = SceneEntity::new(target, "Target");
    row.set(&Transform::IDENTITY).unwrap();
    assert!(ws.apply(EditorCommand::Create(row)));
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::TwoD);
    viewport.toggle_mode();
    assert_eq!(viewport.mode, ViewportMode::ThreeD);
    viewport.toggle_mode();
    assert!(ws.apply(EditorCommand::Rename {
        entity: target,
        name: "Box".into()
    }));
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::TwoD);
    viewport.toggle_mode();
    assert!(ws.select([target]));
    let camera = &mut viewport.camera_3d;
    let start = camera.position();
    camera.orbit(Vec2::new(55., 12.)).unwrap();
    assert_ne!(camera.position(), start);
    let focus = camera.focus();
    camera.pan(Vec2::new(15., -20.)).unwrap();
    assert_ne!(camera.focus(), focus);
    let distance = camera.position().distance(camera.focus());
    camera.zoom(1.25).unwrap();
    assert!(camera.position().distance(camera.focus()) < distance);
    let center = camera.world_to_panel(Vec3::ZERO).unwrap().0;
    present(&mut viewport, &ws, Vec2::ZERO);
    assert_eq!(viewport.pick_3d(center), Some(target));
    let extent = Extent2d::new(800, 520).unwrap();
    viewport
        .scene
        .render_input_3d(viewport.camera_3d, extent, viewport.shading_3d, &[target])
        .unwrap();
    viewport.camera_3d = ViewportCamera3D::new(
        PanelSize::new(800., 520.).unwrap(),
        Vec3::Z * 8.,
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let camera = viewport.camera_3d;
    let read = |ws: &Workspace| {
        ws.session().preview_scene().entities[0]
            .typed::<Transform>()
            .unwrap()
            .unwrap()
    };
    let mut expected = Transform::IDENTITY;
    for (tool, handle) in [
        (ToolMode::Move, GizmoHandle3d::TranslateX),
        (ToolMode::Move, GizmoHandle3d::TranslateXY),
        (ToolMode::Rotate, GizmoHandle3d::RotateZ),
        (ToolMode::Scale, GizmoHandle3d::ScaleX),
    ] {
        viewport.tool = tool;
        let gizmo = viewport.gizmo_3d(ws.session()).unwrap();
        let radius = gizmo.world_radius(&camera).unwrap();
        let before = expected;
        let (from, to) = match handle {
            GizmoHandle3d::TranslateX => {
                expected.translation.x += 1.;
                (Vec3::X * radius, Vec3::X * (radius + 1.2))
            }
            GizmoHandle3d::TranslateXY => {
                let shape = gizmo
                    .geometry(&camera, None, None)
                    .unwrap()
                    .handles
                    .into_iter()
                    .find(|g| g.handle == handle)
                    .unwrap()
                    .shape;
                let nara_editor_core::viewport3d::GizmoShape3d::Quad { corners } = shape else {
                    panic!("expected planar handle")
                };
                let start = corners[0].midpoint(corners[2]) - gizmo.pivot();
                expected.translation += Vec3::new(1., 1., 0.);
                (start, start + Vec3::new(1.1, 0.8, 0.))
            }
            GizmoHandle3d::RotateZ => {
                expected.rotation = Quat::from_rotation_z(45f32.to_radians());
                // The X endpoint is shared by the Y and Z rings. Start inside the arc.
                let start = Vec3::new(1., 1., 0.).normalize() * radius;
                (start, Quat::from_rotation_z(42f32.to_radians()) * start)
            }
            _ => {
                expected.scale.x = 1.5;
                let axis = expected.rotation * Vec3::X;
                assert!((gizmo.rotation() * Vec3::X).abs_diff_eq(axis, 1e-5));
                (axis * radius, axis * radius * 1.53)
            }
        };
        let point = |offset| camera.world_to_panel(gizmo.pivot() + offset).unwrap().0;
        present(&mut viewport, &ws, Vec2::ZERO);
        let Start::Started(mut action) = viewport.begin_transform(&mut ws, point(from)) else {
            panic!("expected handle");
        };
        let DragAction::Spatial(drag) = &mut action else {
            panic!("expected spatial gesture")
        };
        assert_eq!(drag.tool.preview(), handle);
        let cursor = ws.session().revision();
        let depth = ws.documents.undo_status(id).depth;
        assert!(!ws.documents.undo_status(id).available);
        for (offset, snap) in [(from.midpoint(to), false), (to, true)] {
            assert_eq!(
                drag.tool
                    .update_preview(
                        (&mut ws.documents).into(),
                        (point(offset), viewport.gizmo_snap(snap))
                    )
                    .unwrap(),
                ToolActionOutcome::PreviewChanged
            );
        }
        let changes = ws.session().changes_since(Some(cursor));
        assert_eq!(changes.updated, [target]);
        assert!(!changes.structural_reset);
        viewport.sync_workspace(&ws);
        assert_eq!(
            Vec3::from(viewport.scene.world_3d(target).unwrap().translation),
            expected.translation
        );
        let frame = viewport
            .snapshot(ws.session(), viewport.layout.unwrap())
            .unwrap();
        assert!(!viewport.overlay_3d(&frame).primitives.is_empty());
        assert!(action.finish(&mut ws, true));
        assert_eq!(ws.documents.undo_status(id).depth, depth + 1);
        let after = read(&ws);
        assert_eq!(after.translation, expected.translation);
        assert!(after.rotation.abs_diff_eq(expected.rotation, 1e-5));
        assert!(after.scale.abs_diff_eq(expected.scale, 1e-5));
        assert!(ws.undo());
        viewport.sync_workspace(&ws);
        assert!(read(&ws).rotation.abs_diff_eq(before.rotation, 1e-5));
        assert_eq!(read(&ws).translation, before.translation);
        assert_eq!(read(&ws).scale, before.scale);
        assert!(ws.redo());
        viewport.sync_workspace(&ws);
        assert_eq!(read(&ws), after);
    }
}

fn present(viewport: &mut EditorViewport, ws: &Workspace, origin: Vec2) {
    let layout = ViewportLayout {
        origin,
        size: viewport.camera_3d.panel_size(),
        scale: 1.,
    };
    viewport.layout = Some(layout);
    viewport.pending_frame = false;
    viewport.pending_snapshot = viewport.snapshot(ws.session(), layout).map(Rc::new);
    viewport.presented();
}

#[test]
fn picking_uses_last_successfully_presented_spatial_frame() {
    let (_copy, mut ws) = crate::workspace::fixture();
    open_spatial_tab(&mut ws);
    let target = ws.create_3d(Vec3::ZERO).unwrap();
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    viewport.toggle_mode();
    let center = PanelPoint(viewport.camera_3d.panel_size().as_vec2() * 0.5);
    assert!(viewport.pick_3d(center).is_none());
    present(&mut viewport, &ws, Vec2::ZERO);
    let layout = viewport.layout.unwrap();
    let original = viewport.camera_3d;
    viewport.camera_3d.pan(Vec2::new(160., 0.)).unwrap();
    viewport.targets_busy();
    viewport.presented();
    assert_eq!(viewport.stats().targets_busy, 1);
    assert_eq!(viewport.pick_3d(center), Some(target));
    let Start::Started(action) = viewport.begin_transform(&mut ws, center) else {
        panic!("presented handle should be active")
    };
    assert_eq!(viewport.camera_3d, original);
    action.finish(&mut ws, false);
    assert!(ws.apply(nara_editor_core::EditorCommand::Rename {
        entity: target,
        name: "Changed".into()
    }));
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::ThreeD);
    assert_eq!(viewport.pick_3d(center), Some(target));
    assert!(matches!(
        viewport.begin_transform(&mut ws, center),
        Start::Rejected
    ));
    assert!(!ws.session().gesture_active());
    assert!(ws.delete_selection());
    viewport.sync_workspace(&ws);
    viewport.camera_3d.pan(Vec2::new(160., 0.)).unwrap();
    viewport.pending_snapshot = viewport.snapshot(ws.session(), layout).map(Rc::new);
    assert_eq!(viewport.pick_3d(center), Some(target));
    assert!(matches!(
        viewport.begin_transform(&mut ws, center),
        Start::Rejected
    ));
    assert!(!ws.session().gesture_active());
    assert!(viewport.has_requested_frames());
    viewport.presented();
    assert!(viewport.pick_3d(center).is_none());
}

#[test]
fn first_layout_frames_once_and_manual_mode_survives_same_document_refresh() {
    use nara_editor_core::{EditorCommand, EntityPreset};

    let create_cube = |ws: &mut Workspace, position| {
        let entity = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
        assert!(
            ws.apply(
                EditorCommand::create_preset(
                    entity,
                    "Cube",
                    EntityPreset::Cube,
                    Vec2::ZERO,
                    position
                )
                .unwrap()
            )
        );
    };
    let (_copy, mut ws) = crate::workspace::fixture();
    open_spatial_tab(&mut ws);
    create_cube(&mut ws, Vec3::X * 10.);
    let mut viewport = EditorViewport::new().unwrap();
    let initial = viewport.camera_3d;
    viewport.sync_workspace(&ws);
    assert_eq!(initial, viewport.camera_3d);
    assert!(viewport.pending_frame);
    let mut layout = ViewportLayout {
        origin: Vec2::ZERO,
        size: PanelSize::new(180., 900.).unwrap(),
        scale: 1.,
    };
    viewport.apply_layout(layout);
    assert!(!viewport.pending_frame);
    assert!(viewport.camera_3d.focus().abs_diff_eq(Vec3::X * 10., 1e-4));
    viewport.camera_3d.pan(Vec2::new(42., 5.)).unwrap();
    let focus = viewport.camera_3d.focus();
    layout.size = PanelSize::new(1000., 400.).unwrap();
    viewport.apply_layout(layout);
    assert_eq!(viewport.camera_3d.focus(), focus);
    viewport.toggle_mode();
    viewport.detect_scene_mode(ws.session().preview_scene());
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::TwoD);
    open_spatial_tab(&mut ws);
    create_cube(&mut ws, Vec3::ONE);
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::ThreeD);
}

fn render_shaded_fixture() {
    use CameraShading3d::*;
    use nara_asset::{
        AssetProductRef,
        model::{GlbExportMaterial, GlbExportTexture, export_mesh_to_glb},
    };
    use nara_core::{Quat, vfs::VfsPath};
    use nara_editor_core::EditorCommand;
    use nara_scene::{
        authoring::SceneEntity,
        components::ModelScene3dSource,
        spatial::{Transform, Visibility},
    };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("assets");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        root.path().join("nara.toml"),
        "[project]\nname = 'Shaded'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let size = Vec3::new(2.0, 1.65, 0.8);
    let mesh = nara_geometry_gen::cuboid(size).unwrap();
    let bytes = export_mesh_to_glb(
        &mesh,
        &GlbExportMaterial {
            base_color_texture: Some(GlbExportTexture::Rgba8 {
                width: 1,
                height: 1,
                pixels: &[42, 168, 152, 255],
            }),
            roughness: 0.68,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(dir.join("Panel.glb"), &bytes).unwrap();
    let mut ws = Workspace::open(
        root.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    ws.project.rescan_assets().unwrap();
    let asset = ws
        .project
        .asset_reference(&VfsPath::new("Panel.glb").unwrap())
        .unwrap();
    let model = AssetProductRef::primary(asset.id);
    let front = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let back = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut panel = SceneEntity::new(front, "Imported panel");
    panel
        .set(&Transform::from_xyz(-0.65, 1.62, 1.6).with_rotation(Quat::from_rotation_y(-0.52)))
        .unwrap();
    panel
        .set(&ModelScene3dSource {
            model,
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
    let mut rear = SceneEntity::new(back, "Selected clay block");
    rear.set(&Transform::from_xyz(0.0, 1.0, 0.0).with_scale(Vec3::new(0.56, 1.9, 0.56)))
        .unwrap();
    assert!(ws.apply(EditorCommand::Batch(vec![
        EditorCommand::DeclareAsset(asset),
        EditorCommand::Create(panel),
        EditorCommand::Create(rear)
    ])));
    ws.select([front, back]);
    assert_eq!(ws.session().selection().active(), Some(back));
    let doc = ws.session().preview_scene();
    let directory = DirAssetSource::new(root.path()).unwrap();
    let load = |previous: &PreviewAssets| {
        PreviewAssets::load(doc, &directory, ws.project.asset_database(), previous).unwrap()
    };
    let assets = load(&PreviewAssets::default());
    assert!(
        assets.diagnostics().next().is_none(),
        "{:?}",
        assets.diagnostics().collect::<Vec<_>>()
    );
    assert!(assets.same_content(&load(&assets)));
    assert!(assets.has_model(model));
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_scene(doc, &assets, ws.preview_revision(), &[front, back]);
    assert_eq!(
        viewport.mode,
        ViewportMode::ThreeD,
        "{:?}",
        viewport.last_error
    );
    assert!(
        viewport
            .scene
            .marker(front)
            .unwrap()
            .bounds()
            .size()
            .abs_diff_eq(size, 1e-4)
    );
    let (mut ui, _mount, node) = scene_pane();
    let layout = read_layout(&ui.tree, node, 1.0).unwrap();
    viewport.apply_layout(layout);
    let focus = Vec3::new(-0.60, 1.08, 0.0);
    viewport.camera_3d = ViewportCamera3D::new(
        layout.size,
        focus + Vec3::new(0., 2., 8.),
        focus,
        ViewportProjection3D::Orthographic {
            vertical_size: layout.size.as_vec2().y / 100.,
            near: 0.1,
            far: 100.,
        },
    )
    .unwrap();
    let pivot = viewport
        .camera_3d
        .world_to_panel(Vec3::Y)
        .unwrap()
        .0
        .0
        .round()
        .as_ivec2();
    let (config, instance) = create_shared_gpu().unwrap();
    let mut shared = SharedGpuContext::from_shared(&config).unwrap().unwrap();
    eprintln!("{:?}", shared.adapter.get_info());
    let mut render = |viewport: &mut EditorViewport| {
        let count = viewport.stats().rendered_frames;
        viewport.request_frames(1);
        viewport.render_if_needed(&instance, &mut shared, &mut ui.tree, node, 1., ws.session());
        assert_eq!(
            viewport.stats().rendered_frames,
            count + 1,
            "{:?}",
            viewport.last_error
        );
        viewport.presented();
        viewport.gpu.as_mut().unwrap().read_pixels()
    };
    let lit = render(&mut viewport);
    if let Some(path) = std::env::var_os("NARA_EDITOR_SAVE_3D_SHOT") {
        viewport.save_viewport_png(Path::new(&path)).unwrap();
    }
    for _ in 0..5 {
        render(&mut viewport);
    }
    for _ in 0..3 {
        render(&mut viewport);
        let work = viewport.stats().last_work;
        assert_eq!(work.created_buffer_calls, 0);
        assert_eq!(work.created_texture_calls, 0);
    }
    // An inspector or gizmo edit changes only the root pose. Check the actual
    // model pixels move, and keep the warmed geometry and target allocations.
    let mut moved = doc.clone();
    let row = moved
        .entities
        .iter_mut()
        .find(|row| row.id == front)
        .unwrap();
    let mut transform = row.typed::<Transform>().unwrap().unwrap();
    transform.translation.y += 0.15;
    row.set(&transform).unwrap();
    let changes = nara_editor_core::SceneChangeSet {
        updated: vec![front],
        ..Default::default()
    };
    for (variant, displaced) in [(&moved, true), (doc, false)] {
        viewport
            .scene
            .install_changes(variant, &assets, &changes)
            .unwrap();
        let pixels = render(&mut viewport);
        let changed = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(lit.as_chunks::<4>().0)
            .filter(|(a, b)| a[0].abs_diff(b[0]) > 30)
            .count();
        if displaced {
            assert!(changed > 1000);
        } else {
            assert!(changed < 100);
        }
        let work = viewport.stats().last_work;
        assert_eq!(work.created_buffer_calls, 0);
        assert_eq!(work.created_texture_calls, 0);
    }
    let mut modes = vec![lit];
    for expected in [Unlit, Wireframe, Normals, AmbientOcclusion] {
        assert!(viewport.cycle_shading_3d());
        assert_eq!(viewport.shading_3d, expected);
        let frame = render(&mut viewport);
        for previous in &modes {
            let changed = previous
                .as_chunks::<4>()
                .0
                .iter()
                .zip(frame.as_chunks::<4>().0)
                .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 20))
                .count();
            assert!(
                changed > 3000,
                "{expected:?}: only {changed} changed pixels"
            );
        }
        modes.push(frame);
    }
    assert!(viewport.cycle_shading_3d());
    assert_eq!(viewport.shading_3d, Lit);
    viewport.tool = ToolMode::Select;
    let plain = render(&mut viewport);
    let hide = |viewport: &mut EditorViewport, id| {
        let mut variant = doc.clone();
        variant
            .entities
            .iter_mut()
            .find(|row| row.id == id)
            .unwrap()
            .set(&Visibility::Hidden)
            .unwrap();
        viewport
            .scene
            .install_document(&variant, Some(&assets))
            .unwrap();
    };
    hide(&mut viewport, back);
    let front_only = render(&mut viewport);
    hide(&mut viewport, front);
    let back_only = render(&mut viewport);
    viewport.tool = ToolMode::Move;
    let exposed = render(&mut viewport);
    let width = viewport.last_extent.unwrap().width as i32;
    let pixel = |image: &[u8], x: i32, y: i32| -> [u8; 3] {
        let index = ((width * (pivot.y + y) + pivot.x + x) * 4) as usize;
        image[index..index + 3].try_into().unwrap()
    };
    let orange = plain
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|rgb| rgb[0] > 230 && rgb[1] > 145 && rgb[2] < 130)
        .count();
    assert!(
        orange > 500,
        "missing selection outline: {orange} orange pixels"
    );
    let mut teal = Vec::new();
    for rgb in plain.as_chunks::<4>().0 {
        if rgb[1] > rgb[0].saturating_add(35) && rgb[2] > rgb[0].saturating_add(25) {
            teal.push(rgb[1]);
        }
    }
    assert!(teal.len() > 12000, "shaded pixels: {}", teal.len());
    teal.sort_unstable();
    assert!(teal[teal.len() * 9 / 10] - teal[teal.len() / 10] > 15);
    let center = pixel(&plain, 0, 0);
    assert_eq!(center, pixel(&front_only, 0, 0));
    assert!(center[0].abs_diff(pixel(&back_only, 0, 0)[0]) > 35);
    // Compare the same translate shaft with and without the imported occluder.
    // The rear block ends at x=28 and the front panel ends near x=42.
    let peak = |image: &[u8], x| (-2..=2).map(|y| pixel(image, x, y)[0]).max().unwrap();
    for x in 32..38 {
        let hidden = peak(&modes[0], x);
        let visible = peak(&exposed, x);
        assert!(
            visible > 190
                && visible.abs_diff(peak(&modes[0], 51)) < 6
                && visible.saturating_sub(hidden) > 30
                && hidden.saturating_sub(peak(&plain, x)) > 20,
            "x={x} visible={visible} dimmed={hidden} background={}",
            peak(&plain, x)
        );
    }
}

#[test]
fn viewport_2d_framing_guide_and_3d_clearance_overlays_default_off_and_emit_when_enabled() {
    use nara_core::UVec2;
    use nara_editor_core::spatial_ai::{CapsuleProbe3d, ClearanceBlockKind};
    use nara_editor_gizmo::{DoorwayCalloutOverlay3d, JointOverlay3d};
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        components::Collider3dSource,
        spatial::Transform,
    };

    let (_tmp, mut ws) = crate::workspace::fixture();
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);

    // 2D framing guide is disabled by default so Studio captures stay untouched.
    assert!(!viewport.framing_guide_2d.enabled);
    let baseline_2d = viewport.build_overlay(ws.session()).primitives.len();
    viewport.set_framing_guide_2d(
        CameraFramingGuide2d::pixel_art(UVec2::new(320, 180)).with_safe_inset(Some(0.05)),
    );
    let guided_2d = viewport.build_overlay(ws.session()).primitives.len();
    assert_eq!(guided_2d, baseline_2d + 2);
    assert!(!viewport.toggle_framing_guide_2d());
    assert_eq!(
        viewport.build_overlay(ws.session()).primitives.len(),
        baseline_2d
    );

    // 3D local clearance probe detects a narrow doorway and populates 3D debug overlays cleanly.
    let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839100".parse().unwrap());
    let mut left = SceneEntity::new(
        "91c87da8-b82a-4a5f-90d0-ab6ea3881001".parse().unwrap(),
        "LeftJamb",
    );
    left.set(&Transform::from_translation(Vec3::new(-1.35, 1.5, 0.0)))
        .unwrap();
    left.set(&Collider3dSource {
        shape: "cuboid".into(),
        half_extents: Vec3::new(1.0, 1.5, 0.2),
        ..Collider3dSource::default()
    })
    .unwrap();
    let mut right = SceneEntity::new(
        "91c87da8-b82a-4a5f-90d0-ab6ea3881002".parse().unwrap(),
        "RightJamb",
    );
    right
        .set(&Transform::from_translation(Vec3::new(1.35, 1.5, 0.0)))
        .unwrap();
    right
        .set(&Collider3dSource {
            shape: "cuboid".into(),
            half_extents: Vec3::new(1.0, 1.5, 0.2),
            ..Collider3dSource::default()
        })
        .unwrap();
    doc.entities = vec![left, right];

    let probe = CapsuleProbe3d::standing_at(Vec3::ZERO, 0.5, 0.45);
    let report = viewport.probe_character_clearance_3d(&doc, probe);
    assert!(!report.clear);
    assert_eq!(report.block_kind, Some(ClearanceBlockKind::Radius));

    open_spatial_tab(&mut ws);
    let mut marker = SceneEntity::new(
        "91c87da8-b82a-4a5f-90d0-ab6ea3881003".parse().unwrap(),
        "DoorwayProbeAnchor",
    );
    marker.set(&Transform::IDENTITY).unwrap();
    assert!(ws.apply(nara_editor_core::EditorCommand::Create(marker)));
    viewport.sync_workspace(&ws);
    viewport.toggle_mode();
    assert_eq!(viewport.mode, ViewportMode::ThreeD);
    let layout = ViewportLayout {
        origin: Vec2::ZERO,
        size: viewport.camera_3d.panel_size(),
        scale: 1.0,
    };
    let snapshot = viewport.snapshot(ws.session(), layout).unwrap();
    assert!(viewport.debug_overlays_3d.is_empty());
    let baseline_3d = viewport.overlay_3d(&snapshot).primitives.len();

    viewport.set_debug_overlays_3d(DebugOverlays3d {
        joints: vec![JointOverlay3d {
            anchor_a: Vec3::new(0.0, 1.0, 0.0),
            anchor_b: Vec3::new(0.5, 1.0, 0.0),
            axis: Vec3::Y,
            angular_limits: Some((-0.8, 0.8)),
            scale: 0.5,
            selected: false,
        }],
        clearance_probes: vec![clearance_overlay_from_report(probe, report)],
        doorway_callouts: vec![DoorwayCalloutOverlay3d {
            center: Vec3::ZERO,
            width_axis: Vec3::X,
            opening_width: 0.7,
            opening_height: 2.2,
            required_width: 0.9,
            required_height: 1.9,
            walkable: false,
        }],
    });
    let with_debug_3d = viewport.overlay_3d(&snapshot).primitives.len();
    assert!(with_debug_3d > baseline_3d);
}

#[test]
fn game_camera_blocks_asset_placement_drop_preview_and_picking() {
    use nara_core::vfs::VfsPath;
    use nara_editor_core::EditorCommand;
    use nara_editor_core::{
        viewport::Preview3dViewMode,
        viewport3d::{PlacementPreview3D, PlacementSurface3D},
    };
    use nara_scene::{authoring::SceneEntity, components::CameraSource, spatial::Transform};

    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(
        root.path().join("nara.toml"),
        "[project]\nname = 'GameCamGuard'\nversion = '0.1.0'\n",
    )
    .unwrap();
    std::fs::write(assets.join("Model.glb"), []).unwrap();

    let mut prefab = SceneDocument::new("77777777-7777-4777-8777-777777777778".parse().unwrap());
    let mut prefab_root = SceneEntity::new(
        EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap(),
        "Root",
    );
    prefab_root.set(&Transform::IDENTITY).unwrap();
    prefab.entities.push(prefab_root);
    prefab.write(assets.join("Actor.prefab.ron")).unwrap();

    let mut ws = Workspace::open(
        root.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    ws.project.rescan_assets().unwrap();
    let doc = ws.active_tab().id;

    let camera_id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut camera_row = SceneEntity::new(camera_id, "GameCamera");
    camera_row
        .set(&Transform::from_translation(Vec3::new(0.0, 2.0, 6.0)))
        .unwrap();
    camera_row.set(&CameraSource::pbr_3d()).unwrap();
    assert!(ws.apply(EditorCommand::Create(camera_row)));

    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::ThreeD);
    present(&mut viewport, &ws, Vec2::ZERO);

    let cursor = viewport
        .camera_3d
        .world_to_panel(Vec3::new(1.0, 0.0, 0.0))
        .unwrap()
        .0;
    assert!(
        viewport
            .presented_snapshot
            .as_ref()
            .unwrap()
            .placement(cursor, None)
            .is_some()
    );
    // Seed a Studio drop preview so we prove entering GameCamera clears it immediately.
    viewport.drop_preview = PlacementPreview3D::project(
        viewport.camera_3d,
        cursor,
        Some(PlacementSurface3D {
            point: Vec3::ZERO,
            normal: Vec3::Y,
        }),
        None,
    );
    assert!(viewport.drop_preview.is_some());

    assert!(viewport.set_3d_view_mode(Preview3dViewMode::GameCamera));
    assert!(viewport.is_3d_game_camera());
    assert!(viewport.drop_preview.is_none());

    let before_scene = ws.session().document().scene().clone();
    let before_digest = blake3::hash(before_scene.to_ron().unwrap().as_bytes());
    let before_count = before_scene.entities.len();
    let before_undo = ws.documents.undo_status(doc);
    let before_redo = ws.documents.redo_status(doc);
    let before_selection = ws.session().selection().entities().to_vec();

    // 1. Even while presented_snapshot is still the previous Studio snapshot, GameCamera rejects placement and picking.
    assert!(viewport.pick_3d(cursor).is_none());
    for name in ["Model.glb", "Actor.prefab.ron"] {
        assert!(!viewport.place_asset(&mut ws, VfsPath::new(name).unwrap(), Some(cursor), true,));
    }

    // 2. After presenting a GameCamera snapshot, placement query and asset drops remain blocked.
    present(&mut viewport, &ws, Vec2::ZERO);
    let game_snapshot = viewport.presented_snapshot.as_ref().unwrap();
    assert_eq!(game_snapshot.view_mode_3d, Preview3dViewMode::GameCamera);
    assert!(game_snapshot.placement(cursor, None).is_none());
    assert!(viewport.pick_3d(cursor).is_none());
    for name in ["Model.glb", "Actor.prefab.ron"] {
        assert!(!viewport.place_asset(&mut ws, VfsPath::new(name).unwrap(), Some(cursor), false,));
    }

    let after_scene = ws.session().document().scene();
    assert_eq!(after_scene, &before_scene);
    assert_eq!(
        blake3::hash(after_scene.to_ron().unwrap().as_bytes()),
        before_digest
    );
    assert_eq!(after_scene.entities.len(), before_count);
    assert_eq!(ws.documents.undo_status(doc), before_undo);
    assert_eq!(ws.documents.redo_status(doc), before_redo);
    assert_eq!(ws.session().selection().entities(), before_selection);
    assert!(
        ws.console
            .entries()
            .iter()
            .any(|line| line.message.contains("Studio 3D"))
    );

    // 3. Returning to Studio rejects stale GameCamera snapshot until a Studio frame is presented, then succeeds.
    assert!(viewport.set_3d_view_mode(Preview3dViewMode::Studio));
    assert!(!viewport.place_asset(
        &mut ws,
        VfsPath::new("Model.glb").unwrap(),
        Some(cursor),
        false,
    ));
    assert_eq!(ws.session().document().scene().entities.len(), before_count);
    present(&mut viewport, &ws, Vec2::ZERO);
    assert!(viewport.place_asset(
        &mut ws,
        VfsPath::new("Model.glb").unwrap(),
        Some(cursor),
        false,
    ));
    assert_eq!(
        ws.session().document().scene().entities.len(),
        before_count + 1
    );
    assert_eq!(ws.documents.undo_status(doc).depth, before_undo.depth + 1);
}

#[test]
fn viewport_reuses_cached_2d_pick_entries_and_tile_occupancy_across_camera_redraws() {
    use std::sync::Arc;

    use nara_asset::{AssetScanMode, AssetSourcePath, ProjectAssetDatabase};
    use nara_editor_core::EditorCommand;
    use nara_reflect::PackedU16;
    use nara_scene::{authoring::SceneEntity, components::TilemapSource};

    let (project, mut ws) = crate::workspace::fixture();
    let doc = ws.active_tab().id;
    let map_id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let image_id: AssetId = "0193a200-1111-7000-8000-000000000501".parse().unwrap();
    let tileset_id: AssetId = "0193a200-1111-7000-8000-000000000502".parse().unwrap();
    let assets_dir = project.path().join("assets");
    let png = nara_render_host::encode_rgba8_png(16, 16, &[255; 16 * 16 * 4]).unwrap();
    std::fs::write(assets_dir.join("cached-map.png"), png).unwrap();
    std::fs::write(
        assets_dir.join("cached-map.png.meta"),
        format!(r#"AssetMeta(id:"{image_id}",importer:"nara.image",settings:())"#),
    )
    .unwrap();
    std::fs::write(
        assets_dir.join("cached-map.tileset.ron"),
        format!(r#"TileSet(
    image: "{image_id}",
    layout: (tile_size: (16.0, 16.0), columns: 1, rows: 1),
    sampler: (min_filter: nearest, mag_filter: nearest, mipmap_filter: nearest, address_mode_u: clamp_to_edge, address_mode_v: clamp_to_edge),
    tiles: [()],
)"#),
    ).unwrap();
    std::fs::write(
        assets_dir.join("cached-map.tileset.ron.meta"),
        format!(
            r#"AssetMeta(id:"{tileset_id}",importer:"{}",settings:())"#,
            nara_asset::TILESET_IMPORTER
        ),
    )
    .unwrap();
    let database = ProjectAssetDatabase::scan(
        project.path(),
        &[AssetSourcePath::new("assets").unwrap()],
        AssetScanMode::ReadOnly,
    )
    .unwrap();

    let mut row = SceneEntity::new(map_id, "CachedMap");
    row.set(&Transform::from_xy(0.0, 0.0)).unwrap();
    row.set(&TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(tileset_id),
        tile_size: Vec2::splat(16.0),
        width: 8,
        height: 8,
        origin_x: 0,
        origin_y: 0,
        layer: 100,
        cells: PackedU16(vec![1; 64]),
    })
    .unwrap();
    assert!(ws.apply(EditorCommand::Create(row)));

    let assets = PreviewAssets::load(
        ws.session().preview_scene(),
        &DirAssetSource::new(project.path()).unwrap(),
        &database,
        ws.preview_assets(),
    )
    .unwrap();

    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_scene(
        ws.session().preview_scene(),
        &assets,
        ws.preview_revision(),
        ws.session().selection().entities(),
    );
    assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
    viewport.camera_2d = ViewportCamera2D::new(
        PanelSize::new(400.0, 300.0).unwrap(),
        WorldPoint(Vec2::new(64.0, 64.0)),
        1.0,
    )
    .unwrap();

    // First 2D redraw populates the pick cache.
    assert!(viewport.refresh_pick_entries_2d(ws.session()));
    let first_cells = viewport
        .pick_entries
        .iter()
        .find(|e| e.entity() == map_id)
        .expect("cached tilemap pick entry")
        .tile_grid
        .as_ref()
        .unwrap()
        .cells
        .clone();

    // Pan and zoom the 2D camera: scene revision is unchanged so cached entries are reused in O(1).
    let _ = viewport.camera_2d.pan(Vec2::new(16.0, -12.0));
    let _ = viewport
        .camera_2d
        .zoom_at(PanelPoint(Vec2::new(200.0, 150.0)), 1.5);
    assert!(!viewport.refresh_pick_entries_2d(ws.session()));
    let after_pan_cells = viewport
        .pick_entries
        .iter()
        .find(|e| e.entity() == map_id)
        .unwrap()
        .tile_grid
        .as_ref()
        .unwrap()
        .cells
        .clone();
    assert!(Arc::ptr_eq(&first_cells, &after_pan_cells));
    let hit_point = viewport
        .camera_2d
        .world_to_panel(WorldPoint(Vec2::new(64.0, 64.0)))
        .unwrap();
    assert_eq!(viewport.pick_2d(hit_point), Some(map_id));

    // Toggling lock invalidates the 2D pick cache (filter_revision changed), yet the rebuilt
    // tilemap pick entry STILL shares the exact same cached Arc<[u16]> without copying cells.
    ws.documents.selection_mut(doc).unwrap().toggle_lock(map_id);
    assert!(viewport.refresh_pick_entries_2d(ws.session()));
    let rebuilt_entry = viewport
        .pick_entries
        .iter()
        .find(|e| e.entity() == map_id)
        .unwrap();
    assert!(rebuilt_entry.locked);
    assert!(Arc::ptr_eq(
        &first_cells,
        &rebuilt_entry.tile_grid.as_ref().unwrap().cells
    ));
    assert_ne!(viewport.pick_2d(hit_point), Some(map_id));
}

#[test]
fn stale_planar_gizmo_rejects_selection_document_and_asset_revisions() {
    let (_copy, mut ws) = crate::workspace::fixture();
    ws.create(Vec2::ZERO, None, None).unwrap();
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_scene(
        ws.session().preview_scene(),
        ws.preview_assets(),
        ws.preview_revision(),
        ws.session().selection().entities(),
    );
    present(&mut viewport, &ws, Vec2::ZERO);
    let point = PanelPoint(viewport.camera_2d.panel_size().as_vec2() * 0.5);
    for stale in 0..4 {
        viewport.last_revision = Some(ws.preview_revision());
        let mut frame = viewport
            .snapshot(ws.session(), viewport.layout.unwrap())
            .unwrap();
        assert!(!frame.selection.is_empty());
        match stale {
            0 => viewport.last_revision = None,
            1 => frame.selection.clear(),
            2 => frame.stamp.assets = nara_editor_viewport_wgpu::AssetRevision::new(999),
            _ => {
                ws.create(Vec2::X, None, None).unwrap();
            }
        }
        viewport.presented_snapshot = Some(Rc::new(frame));
        viewport.dirty = false;
        assert!(matches!(
            viewport.begin_transform(&mut ws, point),
            Start::Rejected
        ));
        assert!(viewport.dirty && !ws.session().gesture_active());
    }
}

mod gpu {
    use super::*;
    #[test]
    #[ignore = "requires a native WGPU adapter for offscreen rendering"]
    fn spatial_viewport_renders_shaded_models_and_occludes_gizmos() {
        crate::blueprints::with_workbench_stack(render_shaded_fixture).unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter for offscreen rendering"]
    fn same_gpu_3d_2d_3d_switch_and_device_recovery() {
        crate::blueprints::with_workbench_stack(|| {
            let (_copy, mut ws) = crate::workspace::fixture();
            open_spatial_tab(&mut ws);
            ws.create_3d(Vec3::ZERO).unwrap();
            let mut viewport = EditorViewport::new().unwrap();
            viewport.sync_workspace(&ws);
            viewport.toggle_mode();
            let (mut ui, _mount, node) = scene_pane();
            let (config, instance) = create_shared_gpu().unwrap();
            let mut shared = SharedGpuContext::from_shared(&config).unwrap().unwrap();
            let mut render = |viewport: &mut EditorViewport,
                              shared: &mut SharedGpuContext,
                              instance: &wgpu::Instance| {
                let before = viewport.stats().rendered_frames;
                viewport.render_if_needed(instance, shared, &mut ui.tree, node, 1., ws.session());
                assert_eq!(
                    viewport.stats().rendered_frames,
                    before + 1,
                    "{:?}",
                    viewport.last_error
                );
                viewport.presented();
                let gpu = viewport.gpu.as_mut().unwrap();
                assert_eq!(
                    gpu.renderer.spatial_overlay_active(),
                    viewport.mode == ViewportMode::ThreeD
                );
                gpu.read_pixels()
            };
            let first = render(&mut viewport, &mut shared, &instance);
            let camera = viewport.camera_3d;
            viewport.toggle_mode();
            assert!(
                !viewport
                    .gpu
                    .as_ref()
                    .unwrap()
                    .renderer
                    .spatial_overlay_active()
            );
            let flat = render(&mut viewport, &mut shared, &instance);
            assert!(flat != first);
            viewport.toggle_mode();
            assert!(render(&mut viewport, &mut shared, &instance) == first);
            viewport.purge_gpu_resources();
            drop(shared);
            let (new_config, new_instance) = create_shared_gpu().unwrap();
            let mut recovered = SharedGpuContext::from_shared(&new_config).unwrap().unwrap();
            viewport.on_gpu_recovered();
            assert!(render(&mut viewport, &mut recovered, &new_instance) == first);
            assert_eq!(viewport.camera_3d, camera);
            assert_eq!(viewport.stats().gpu_recoveries, 1);
        })
        .unwrap();
    }
}
