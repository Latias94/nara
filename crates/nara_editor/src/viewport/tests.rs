use super::*;
use fret_render::UiSurface;
use nara_core::vfs::DirAssetSource;
use nara_scene::spatial::Transform2d;

#[test]
fn releasing_secondary_keeps_the_primary_gizmo_drag_open() {
    crate::blueprints::with_workbench_stack(exercise_interleaved_buttons).unwrap();
}

fn exercise_interleaved_buttons() {
    let (_copy, mut ws) = crate::workspace::fixture();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    assert!(ws.save());
    let mut viewport = EditorViewport::new().unwrap();
    let assets = PreviewAssets::load(
        ws.session().preview_scene(),
        &DirAssetSource::new(ws.project.directory()).unwrap(),
        ws.project.asset_database(),
        ws.preview_assets(),
    )
    .unwrap();
    viewport.sync_scene(
        ws.session().preview_scene(),
        &assets,
        ws.preview_revision(),
        ws.session().selection().entities(),
    );
    assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);

    let (mut ui, _mount, node) = scene_pane();
    let bounds = ui.tree.bounds(node).unwrap();
    viewport.camera_2d = ViewportCamera2D::new(
        PanelSize::new(bounds.width, bounds.height).unwrap(),
        WorldPoint(Vec2::ZERO),
        1.0,
    )
    .unwrap();
    let point = Vec2::new(bounds.x, bounds.y)
        + viewport
            .camera_2d
            .world_to_panel(WorldPoint(Vec2::ZERO))
            .unwrap()
            .0;
    let mut send = |ws: &mut Workspace, event: InputEvent| {
        let mut response = ui.controls.dispatch(
            &mut ui.tree,
            &mut ui.store,
            ui.root,
            event.clone(),
            Default::default(),
        );
        viewport.handle_input(&mut ui.tree, node, &event, &mut response, ws);
    };
    let down = |button, point: Vec2| InputEvent::PointerDown {
        id: PointerId::Mouse,
        button,
        point: point.to_array(),
    };
    let up = |button, point: Vec2| InputEvent::PointerUp {
        id: PointerId::Mouse,
        button,
        point: point.to_array(),
    };
    let move_to = |offset: Vec2| InputEvent::PointerMove {
        id: PointerId::Mouse,
        point: (point + offset).to_array(),
        delta: offset.to_array(),
    };
    let translation = |ws: &Workspace| {
        ws.session()
            .document()
            .scene()
            .entities
            .iter()
            .find(|row| row.id == entity)
            .unwrap()
            .typed::<Transform2d>()
            .unwrap()
            .unwrap()
            .translation
    };

    send(&mut ws, down(PointerButton::Primary, point));
    assert!(ws.session().gesture_active());
    for offset in [Vec2::new(16.0, 0.0), Vec2::new(32.0, 0.0)] {
        send(&mut ws, move_to(offset));
        let current = translation(&ws);
        assert!((current - offset).length() < 0.01);
        send(&mut ws, down(PointerButton::Secondary, point + offset));
        send(&mut ws, up(PointerButton::Secondary, point + offset));
        assert!(ws.session().gesture_active());
        assert_eq!(translation(&ws), current);
        assert!(!ws.session().can_undo());
    }
    let final_offset = Vec2::new(48.0, 0.0);
    send(&mut ws, move_to(final_offset));
    send(&mut ws, up(PointerButton::Primary, point + final_offset));
    assert!(!ws.session().gesture_active());
    assert!((translation(&ws) - final_offset).length() < 0.01);
    assert!(ws.undo());
    assert_eq!(translation(&ws), Vec2::ZERO);
    assert!(!ws.session().is_dirty());
}

#[test]
fn spatial_workspace_camera_pick_transform_snap_and_history_round_trip() {
    use nara_core::Quat;
    use nara_editor_core::{EditorCommand, viewport3d::GizmoHandle3d};
    use nara_scene::{authoring::SceneEntity, spatial::Transform3d};
    let (_copy, mut ws) = crate::workspace::fixture();
    let id = open_spatial_tab(&mut ws);
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    assert_eq!(viewport.mode, ViewportMode::TwoD);
    let target = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut row = SceneEntity::new(target, "Target");
    row.set(&Transform3d::IDENTITY).unwrap();
    assert!(ws.apply(EditorCommand::Create(row)));
    viewport.sync_workspace(&ws);
    assert_eq!(
        viewport.mode,
        ViewportMode::ThreeD,
        "{:?}",
        viewport.last_error
    );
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
    assert_eq!(viewport.pick_3d(center), Some(target));
    let extent = Extent2d::new(800, 520).unwrap();
    viewport
        .scene
        .render_input_3d(viewport.camera_3d, extent)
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
            .typed::<Transform3d>()
            .unwrap()
            .unwrap()
    };
    let mut expected = Transform3d::IDENTITY;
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
        let mut action = viewport.begin_transform(&mut ws, point(from)).unwrap();
        let DragAction::Spatial(drag) = &mut action else {
            panic!("expected spatial gesture")
        };
        assert_eq!(drag.drag.handle(), handle);
        let cursor = ws.session().revision();
        let depth = ws.documents.undo_status(id).depth;
        assert!(!ws.documents.undo_status(id).available);
        assert!(drag.sample(&mut ws, point(from.midpoint(to)), false));
        assert!(drag.sample(&mut ws, point(to), true));
        let changes = ws.session().changes_since(Some(cursor));
        assert_eq!(changes.updated, [target]);
        assert!(!changes.structural_reset);
        viewport.sync_workspace(&ws);
        assert_eq!(
            Vec3::from(viewport.scene.world_3d(target).unwrap().translation),
            expected.translation
        );
        assert!(!viewport.overlay_3d(ws.session()).primitives.is_empty());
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

fn scene_pane() -> (
    fret_host::session::HostedSurface,
    fret_data::patch::MountedBlueprint,
    NodeId,
) {
    use crate::{
        blueprints::{compile_editor_blueprint, editor_text_cache, find_key, mount_pane_surface},
        panels::seed_shared,
    };

    let mut store = fret_data::DataStore::new();
    seed_shared(&mut store, "Drag test", true, false);
    crate::app::seed_scene_store(&mut store);
    let mut text = editor_text_cache(false);
    let (mut ui, mount) = mount_pane_surface(
        compile_editor_blueprint().unwrap(),
        "ScenePane",
        store,
        &mut text,
    )
    .unwrap();
    ui.layout(
        UiSurface::ScreenOverlay {
            width: 800.0,
            height: 600.0,
            scale_factor: 1.0,
        },
        &mut text,
    )
    .unwrap();
    let node = find_key(&ui, "viewport").unwrap();
    (ui, mount, node)
}

#[test]
fn spatial_pointer_capture_rolls_back_on_focus_loss_and_commits_once_on_release() {
    crate::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = crate::workspace::fixture();
        open_spatial_tab(&mut ws);
        let target = ws.create_3d(Vec3::ZERO).unwrap();
        let mut viewport = EditorViewport::new().unwrap();
        viewport.sync_workspace(&ws);
        assert_eq!(viewport.mode, ViewportMode::ThreeD);
        let (mut ui, _mount, node) = scene_pane();
        let bounds = ui.tree.bounds(node).unwrap();
        viewport.camera_3d = ViewportCamera3D::new(
            PanelSize::new(bounds.width, bounds.height).unwrap(),
            Vec3::Z * 8.,
            Vec3::ZERO,
            Default::default(),
        )
        .unwrap();
        let center = viewport.camera_3d.world_to_panel(Vec3::ZERO).unwrap().0.0
            + Vec2::new(bounds.x, bounds.y);
        let moved = center + Vec2::new(38., -23.);
        let mut dispatch = |ws: &mut Workspace, event: InputEvent| {
            let mut response = ui.controls.dispatch(
                &mut ui.tree,
                &mut ui.store,
                ui.root,
                event.clone(),
                Default::default(),
            );
            viewport.handle_input(&mut ui.tree, node, &event, &mut response, ws);
            viewport.sync_workspace(ws);
            Vec3::from(viewport.scene.world_3d(target).unwrap().translation)
        };
        let doc = ws.active_tab().id;
        let depth = ws.documents.undo_status(doc).depth;
        for commit in [false, true] {
            let id = PointerId::Mouse;
            let button = PointerButton::Primary;
            dispatch(
                &mut ws,
                InputEvent::PointerDown {
                    id,
                    button,
                    point: center.to_array(),
                },
            );
            assert!(ws.session().gesture_active());
            let pose = dispatch(
                &mut ws,
                InputEvent::PointerMove {
                    id,
                    point: moved.to_array(),
                    delta: (moved - center).to_array(),
                },
            );
            assert!(pose.x > 0. && pose.y > 0. && pose.z.abs() < 1e-5);
            let release = if commit {
                InputEvent::PointerUp {
                    id,
                    button,
                    point: moved.to_array(),
                }
            } else {
                InputEvent::WindowFocus(false)
            };
            assert_eq!(
                dispatch(&mut ws, release),
                if commit { pose } else { Vec3::ZERO }
            );
            assert!(!ws.session().gesture_active());
            assert_eq!(
                ws.documents.undo_status(doc).depth,
                depth + usize::from(commit)
            );
            if !commit {
                dispatch(&mut ws, InputEvent::WindowFocus(true));
            }
        }
        assert!(ws.undo());
        viewport.sync_workspace(&ws);
        assert_eq!(
            Vec3::from(viewport.scene.world_3d(target).unwrap().translation),
            Vec3::ZERO
        );
    })
    .unwrap();
}

fn open_spatial_tab(ws: &mut Workspace) -> nara_core::DocumentId {
    use nara_core::DocumentId;
    let id = DocumentId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let session = EditorSession::new_untitled(id, ws.session().registry().clone()).unwrap();
    ws.documents.open_scene(session).unwrap();
    ws.active_tab = ws.tabs.len();
    ws.tabs.push(crate::workspace::DocumentTab {
        id,
        title: "Spatial".into(),
        opened_asset: None,
    });
    id
}
