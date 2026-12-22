use super::*;
use fret_render::UiSurface;
use nara_core::{AssetId, vfs::DirAssetSource};
use nara_scene::spatial::Transform;

#[test]
fn workspace_preview_updates_lighting_on_create_hide_and_undo() {
    use nara_editor_core::EditorCommand;
    use nara_reflect::Schema as _;
    use nara_render_2d::lighting::capture_lighting_2d;
    use nara_render_data::{DirectionalLight2d, LightInfluence2d};
    use nara_scene::authoring::SceneEntity;

    let (_copy, mut ws) = crate::workspace::fixture();
    open_spatial_tab(&mut ws);
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
    let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut sun = SceneEntity::new(id, "Preview sun");
    let radiance = Vec3::new(4.0, 2.0, 1.0);
    let light = DirectionalLight2d::default()
        .with_color(nara_core::Color::rgb(1.0, 0.5, 0.25))
        .with_intensity(4.0);
    sun.set(&Transform::IDENTITY).unwrap();
    sun.set(&light).unwrap();
    sun.set(&LightInfluence2d {
        order: -5,
        ..Default::default()
    })
    .unwrap();
    let has_sun = |viewport: &EditorViewport| {
        capture_lighting_2d(viewport.scene.world()).is_some_and(|capture| {
            capture
                .directional_lights()
                .iter()
                .any(|light| light.radiance == radiance)
        })
    };

    assert!(ws.apply(EditorCommand::Create(sun)));
    viewport.sync_workspace(&ws);
    assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
    assert!(has_sun(&viewport));
    assert!(
        viewport
            .preview_2d_support()
            .supported_components
            .iter()
            .any(|id| { id == LightInfluence2d::COMPONENT_ID })
    );
    ws.active_selection_mut().unwrap().toggle_visibility(id);
    viewport.sync_workspace(&ws);
    assert!(!has_sun(&viewport));
    ws.active_selection_mut().unwrap().toggle_visibility(id);
    viewport.sync_workspace(&ws);
    assert!(has_sun(&viewport));
    assert!(ws.undo());
    viewport.sync_workspace(&ws);
    assert!(!has_sun(&viewport));
}

#[test]
fn orientation_axis_snap_preserves_focus_distance_and_flips_on_repeat() {
    let mut viewport = EditorViewport::new().unwrap();
    viewport.mode = ViewportMode::ThreeD;
    let focus = Vec3::new(3., -2., 7.);
    viewport.camera_3d = ViewportCamera3D::new(
        viewport.camera_3d.panel_size(),
        focus + Vec3::new(5., 3., 8.),
        focus,
        ViewportProjection3D::Orthographic {
            near: 0.01,
            far: 1000.,
            vertical_size: 10.,
        },
    )
    .unwrap();
    let projection = viewport.camera_3d.projection();
    let distance = viewport.camera_3d.position().distance(focus);
    assert!(viewport.set_standard_view(0));
    assert!(viewport.camera_3d.position().x > focus.x);
    assert!((viewport.camera_3d.position().distance(focus) - distance).abs() < 1.0e-4);
    assert!(viewport.snap_orientation_axis(0));
    assert!(viewport.camera_3d.position().x < focus.x);
    for (axis, direction) in [(1, Vec3::Y), (2, Vec3::Z)] {
        assert!(viewport.set_standard_view(axis));
        assert!(
            (viewport.camera_3d.position() - focus)
                .normalize()
                .abs_diff_eq(direction, 1.0e-5)
        );
        assert_eq!(viewport.camera_3d.focus(), focus);
        assert_eq!(viewport.camera_3d.projection(), projection);
        assert!((viewport.camera_3d.position().distance(focus) - distance).abs() < 1.0e-4);
    }
    assert!(!viewport.snap_orientation_axis(3));
    viewport.mode = ViewportMode::TwoD;
    assert!(!viewport.snap_orientation_axis(0));
}

#[test]
fn orientation_triad_clicks_consume_input_without_selecting_behind_the_overlay() {
    crate::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = crate::workspace::fixture();
        open_spatial_tab(&mut ws);
        let selected = ws.create_3d(Vec3::ZERO).unwrap();
        let before = ws.session().preview_scene().clone();
        let mut pane = SpatialPane::new(&ws, ToolMode::Select);
        for (axis, direction) in [(0, Vec3::X), (0, -Vec3::X), (1, Vec3::Y), (2, Vec3::Z)] {
            let bounds = pane.ui.tree.bounds(pane.node).unwrap();
            let origin = Vec2::new(bounds.x, bounds.y);
            present(&mut pane.viewport, &ws, origin);
            let snapshot = pane.viewport.presented_snapshot.as_ref().unwrap();
            let layout = nara_editor_gizmo::orientation_triad_layout(
                snapshot.layout.size.as_vec2(),
                1.,
                snapshot.camera.right(),
                snapshot.camera.up(),
            )
            .unwrap();
            let point = origin + layout.endpoints[axis];
            assert_eq!(snapshot.orientation_axis_at(point.to_array()), Some(axis));
            assert_eq!(
                snapshot.orientation_axis_at((origin + Vec2::splat(20.)).to_array()),
                None
            );
            assert!(
                pane.send(
                    &mut ws,
                    InputEvent::PointerDown {
                        id: PointerId::Mouse,
                        button: PointerButton::Primary,
                        point: point.to_array()
                    }
                )
                .consumed
            );
            assert!(pane.viewport.drag.is_none());
            pane.send(
                &mut ws,
                InputEvent::PointerMove {
                    id: PointerId::Mouse,
                    point: pane.center.to_array(),
                    delta: (pane.center - point).to_array(),
                },
            );
            pane.send(
                &mut ws,
                InputEvent::PointerUp {
                    id: PointerId::Mouse,
                    button: PointerButton::Primary,
                    point: pane.center.to_array(),
                },
            );
            assert_eq!(ws.session().selection().entities(), &[selected]);
            assert_eq!(ws.session().preview_scene(), &before);
            let camera = pane.viewport.camera_3d;
            assert!(
                (camera.position() - camera.focus())
                    .normalize()
                    .abs_diff_eq(direction, 1.0e-5)
            );
        }
    })
    .unwrap();
}

#[test]
fn secondary_release_keeps_drag_open_and_primary_release_samples_final_position() {
    crate::blueprints::with_workbench_stack(exercise_interleaved_buttons).unwrap();
}

fn exercise_interleaved_buttons() {
    let (_copy, mut ws) = crate::workspace::fixture();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    assert!(ws.save(0).failures.is_empty());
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
    let layout = ViewportLayout {
        origin: Vec2::new(bounds.x, bounds.y),
        size: viewport.camera_2d.panel_size(),
        scale: 1.,
    };
    viewport.layout = Some(layout);
    viewport.pending_snapshot = viewport.snapshot(ws.session(), layout).map(Rc::new);
    viewport.presented();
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
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .xy()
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
    // No move event between the last sample at 32 and release at 48.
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
    use nara_editor_core::EditorCommand;
    use nara_editor_viewport::viewport3d::GizmoHandle3d;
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
                let nara_editor_viewport::viewport3d::GizmoShape3d::Quad { corners } = shape else {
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
        assert_eq!(drag.drag.handle(), handle);
        let cursor = ws.session().revision();
        let depth = ws.documents.undo_status(id).depth;
        assert!(!ws.documents.undo_status(id).available);
        assert!(drag.sample(
            &mut ws,
            point(from.midpoint(to)),
            viewport.gizmo_snap(false)
        ));
        assert!(drag.sample(&mut ws, point(to), viewport.gizmo_snap(true)));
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
        viewport.toggle_mode();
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
            present(&mut viewport, ws, Vec2::new(bounds.x, bounds.y));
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

struct SpatialPane {
    viewport: EditorViewport,
    ui: fret_host::session::HostedSurface,
    _mount: fret_data::patch::MountedBlueprint,
    node: NodeId,
    center: Vec2,
}
impl SpatialPane {
    fn new(ws: &Workspace, tool: ToolMode) -> Self {
        let (ui, mount, node) = scene_pane();
        let b = ui.tree.bounds(node).unwrap();
        let size = PanelSize::new(b.width, b.height).unwrap();
        let mut viewport = EditorViewport::new().unwrap();
        viewport.tool = tool;
        viewport.sync_workspace(ws);
        if viewport.mode != ViewportMode::ThreeD {
            viewport.toggle_mode();
        }
        viewport.camera_3d =
            ViewportCamera3D::new(size, Vec3::Z * 8., Vec3::ZERO, Default::default()).unwrap();
        let origin = Vec2::new(b.x, b.y);
        present(&mut viewport, ws, origin);
        Self {
            viewport,
            ui,
            _mount: mount,
            node,
            center: origin + size.as_vec2() * 0.5,
        }
    }
    fn send(&mut self, ws: &mut Workspace, event: InputEvent) -> InputResponse {
        let ui = &mut self.ui;
        let mut response = ui.controls.dispatch(
            &mut ui.tree,
            &mut ui.store,
            ui.root,
            event.clone(),
            Default::default(),
        );
        let (_, next) =
            self.viewport
                .handle_input(&mut ui.tree, self.node, &event, &mut response, ws);
        if let Some(selection) = next {
            ws.select(selection);
        }
        self.viewport.sync_workspace(ws);
        response
    }
    fn press(&mut self, ws: &mut Workspace, button: PointerButton, offset: Vec2) -> InputResponse {
        self.send(
            ws,
            InputEvent::PointerDown {
                id: PointerId::Mouse,
                button,
                point: (self.center + offset).to_array(),
            },
        )
    }
    fn release(&mut self, ws: &mut Workspace, button: PointerButton, offset: Vec2) {
        self.send(
            ws,
            InputEvent::PointerUp {
                id: PointerId::Mouse,
                button,
                point: (self.center + offset).to_array(),
            },
        );
    }
    fn move_by(&mut self, ws: &mut Workspace, offset: Vec2) {
        self.send(
            ws,
            InputEvent::PointerMove {
                id: PointerId::Mouse,
                point: (self.center + offset).to_array(),
                delta: offset.to_array(),
            },
        );
    }
}

#[test]
fn spatial_drag_handles_zoom_resize_and_dpi_changes() {
    crate::blueprints::with_workbench_stack(|| {
        for dpi in [false, true] {
            let (_copy, mut ws) = crate::workspace::fixture();
            let doc = open_spatial_tab(&mut ws);
            ws.create_3d(Vec3::ZERO).unwrap();
            let before = ws.session().preview_scene().clone();
            let depth = ws.documents.undo_status(doc).depth;
            let mut pane = SpatialPane::new(&ws, ToolMode::Move);
            pane.press(&mut ws, PointerButton::Primary, Vec2::ZERO);
            pane.move_by(&mut ws, Vec2::X * 40.);
            assert_ne!(ws.session().preview_scene(), &before);
            let camera = pane.viewport.camera_3d;
            let wheel = InputEvent::Wheel {
                id: PointerId::Mouse,
                point: pane.center.to_array(),
                delta: [0., 120.],
                modifiers: Default::default(),
            };
            assert!(pane.send(&mut ws, wheel).consumed);
            assert_eq!(camera, pane.viewport.camera_3d);
            if !dpi {
                let mut text = crate::blueprints::editor_text_cache(false);
                pane.ui
                    .layout(
                        UiSurface::ScreenOverlay {
                            width: 650.,
                            height: 600.,
                            scale_factor: 1.,
                        },
                        &mut text,
                    )
                    .unwrap();
            }
            assert!(pane.viewport.cancel_if_resized(
                &mut pane.ui.tree,
                pane.node,
                if dpi { 2. } else { 1. },
                &mut ws
            ));
            assert_eq!(ws.session().preview_scene(), &before);
            assert_eq!(ws.documents.undo_status(doc).depth, depth);
            assert!(!ws.session().gesture_active());
        }
    })
    .unwrap();
}

#[test]
fn spatial_drag_release_samples_final_pointer_and_shift() {
    crate::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = crate::workspace::fixture();
        let doc = open_spatial_tab(&mut ws);
        let entity = ws.create_3d(Vec3::ZERO).unwrap();
        let depth = ws.documents.undo_status(doc).depth;
        let mut pane = SpatialPane::new(&ws, ToolMode::Move);
        pane.press(&mut ws, PointerButton::Primary, Vec2::ZERO);
        pane.move_by(&mut ws, Vec2::X * 8.);
        let camera = pane.viewport.camera_3d;
        let offset = camera.world_to_panel(Vec3::X * 1.22).unwrap().0.0
            - camera.panel_size().as_vec2() * 0.5;
        pane.ui.tree.set_input_modifiers(fret_core::Modifiers {
            shift: true,
            ..Default::default()
        });
        pane.release(&mut ws, PointerButton::Primary, offset);
        assert_eq!(
            Vec3::from(pane.viewport.scene.world_3d(entity).unwrap().translation),
            Vec3::X
        );
        assert_eq!(ws.documents.undo_status(doc).depth, depth + 1);
        assert!(ws.undo());
        assert_eq!(
            ws.session().preview_scene().entities[0]
                .typed::<nara_scene::spatial::Transform>()
                .unwrap()
                .unwrap()
                .translation,
            Vec3::ZERO
        );
    })
    .unwrap();
}

#[test]
fn rejected_spatial_gizmo_consumes_press_without_clobbering_selection() {
    crate::blueprints::with_workbench_stack(|| {
        use nara_editor_core::EditorCommand;
        use nara_scene::{authoring::SceneEntity, spatial::Transform};
        let (_copy, mut ws) = crate::workspace::fixture();
        open_spatial_tab(&mut ws);
        let parent = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
        let child = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
        let mut root = SceneEntity::new(parent, "Collapsed");
        root.set(&Transform {
            scale: Vec3::new(0., 1., 1.),
            ..Default::default()
        })
        .unwrap();
        let mut row = SceneEntity::new(child, "Child");
        row.parent = Some(parent);
        row.set(&Transform::IDENTITY).unwrap();
        assert!(ws.apply(EditorCommand::Batch(vec![
            EditorCommand::Create(root),
            EditorCommand::Create(row)
        ])));
        ws.select([child]);
        let mut pane = SpatialPane::new(&ws, ToolMode::Move);
        assert!(
            pane.press(&mut ws, PointerButton::Primary, Vec2::ZERO)
                .consumed
        );
        assert_eq!(ws.session().selection().entities(), [child]);
        assert!(!pane.viewport.dragging());
        assert!(!ws.session().gesture_active());
    })
    .unwrap();
}

#[test]
fn orbit_fly_and_projection_and_gizmo_space_respect_capture() {
    crate::blueprints::with_workbench_stack(|| {
        use fret_core::{KeyStroke, Modifiers};
        let (_copy, mut ws) = crate::workspace::fixture();
        open_spatial_tab(&mut ws);
        ws.create_3d(Vec3::ZERO).unwrap();
        let mut pane = SpatialPane::new(&ws, ToolMode::Move);
        assert!(pane.viewport.toggle_space());
        assert_eq!(
            pane.viewport.gizmo_3d(ws.session()).unwrap().space(),
            nara_editor_viewport::viewport3d::GizmoSpace::Local
        );
        assert!(pane.viewport.toggle_projection());
        assert!(matches!(
            pane.viewport.camera_3d.projection(),
            ViewportProjection3D::Orthographic { .. }
        ));
        assert!(pane.viewport.toggle_projection());
        let origin = pane.viewport.camera_3d.position();
        pane.ui.tree.set_input_modifiers(Modifiers {
            alt: true,
            ..Default::default()
        });
        pane.press(&mut ws, PointerButton::Primary, Vec2::ZERO);
        assert!(!ws.session().gesture_active());
        assert!(!pane.viewport.toggle_projection());
        pane.move_by(&mut ws, Vec2::new(31., 8.));
        pane.release(&mut ws, PointerButton::Primary, Vec2::new(31., 8.));
        let orbited = pane.viewport.camera_3d.position();
        assert_ne!(origin, orbited);
        assert!(pane.viewport.camera_3d.focus().length() < 1e-5);
        pane.ui.tree.set_input_modifiers(Modifiers::default());
        pane.press(&mut ws, PointerButton::Secondary, Vec2::ZERO);
        pane.move_by(&mut ws, Vec2::new(17., 8.));
        assert_eq!(pane.viewport.camera_3d.position(), orbited);
        assert!(pane.viewport.camera_3d.focus().length() > 0.1);
        let stroke = KeyStroke::logical(KeyCode::Character("w".into()), Modifiers::default());
        let down = InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        };
        let mut text = InputResponse::default();
        text.accepts_text = true;
        pane.viewport
            .handle_input(&mut pane.ui.tree, pane.node, &down, &mut text, &mut ws);
        assert!(!pane.viewport.flying());
        assert!(pane.send(&mut ws, down).consumed);
        assert!(pane.viewport.flying());
        let forward = pane.viewport.camera_3d.forward();
        pane.viewport.tick_fly(0.1);
        assert!((pane.viewport.camera_3d.position() - orbited).abs_diff_eq(forward * 0.6, 1e-5));
        pane.send(&mut ws, InputEvent::KeyUp { stroke });
        assert!(!pane.viewport.flying());
        pane.release(&mut ws, PointerButton::Secondary, Vec2::ZERO);
        assert!(pane.viewport.toggle_space());
    })
    .unwrap();
}

#[test]
fn spatial_select_marquee_uses_the_presented_camera_and_reverse_range() {
    crate::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = crate::workspace::fixture();
        open_spatial_tab(&mut ws);
        let a = ws.create_3d(Vec3::X).unwrap();
        let b = ws.create_3d(-Vec3::X).unwrap();
        ws.create_3d(Vec3::X * 5.).unwrap();
        let mut pane = SpatialPane::new(&ws, ToolMode::Select);
        pane.press(&mut ws, PointerButton::Primary, Vec2::splat(105.));
        pane.move_by(&mut ws, Vec2::splat(-105.));
        pane.release(&mut ws, PointerButton::Primary, Vec2::splat(-105.));
        let mut expected = [a, b];
        expected.sort();
        assert_eq!(ws.session().selection().entities(), expected);
        assert!(!pane.viewport.dragging());
    })
    .unwrap();
}

#[test]
fn spatial_placement_rejects_images_and_batches_model_and_prefab() {
    use nara_core::vfs::VfsPath;
    use nara_scene::{authoring::SceneEntity, components::ModelScene3dSource, spatial::Transform};
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(
        root.path().join("nara.toml"),
        "[project]\nname = 'Test'\nversion = '0.1.0'\n",
    )
    .unwrap();
    for name in ["Model.glb", "Sprite.png"] {
        std::fs::write(assets.join(name), []).unwrap();
    }
    let mut prefab = SceneDocument::new("77777777-7777-4777-8777-777777777777".parse().unwrap());
    let mut row = SceneEntity::new(
        EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap(),
        "Root",
    );
    row.set(&Transform::IDENTITY).unwrap();
    prefab.entities.push(row);
    prefab.write(assets.join("Actor.prefab.ron")).unwrap();
    let mut ws = Workspace::open(
        root.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    ws.project.rescan_assets().unwrap();
    let doc = ws.active_tab().id;
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    viewport.toggle_mode();
    present(&mut viewport, &ws, Vec2::ZERO);
    assert!(!viewport.place_asset(&mut ws, VfsPath::new("Sprite.png").unwrap(), None, false));
    assert!(ws.session().preview_scene().entities.is_empty());
    for name in ["Model.glb", "Actor.prefab.ron"] {
        viewport.sync_workspace(&ws);
        present(&mut viewport, &ws, Vec2::ZERO);
        let before = ws.session().document().scene().clone();
        let depth = ws.documents.undo_status(doc).depth;
        let cursor = viewport
            .camera_3d
            .world_to_panel(Vec3::new(
                if name == "Model.glb" { 1.2 } else { 1.45 },
                0.,
                0.,
            ))
            .unwrap()
            .0;
        assert!(
            viewport.place_asset(&mut ws, VfsPath::new(name).unwrap(), Some(cursor), true),
            "{name}"
        );
        assert_eq!(ws.documents.undo_status(doc).depth, depth + 1);
        let entity = ws.session().selection().active().unwrap();
        let placed = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|r| r.id == entity)
            .unwrap();
        let transform = placed.typed::<Transform>().unwrap().unwrap();
        if name == "Model.glb" {
            assert_eq!(transform.translation, Vec3::X);
        } else {
            // The second drop hits the +X face of the first model's unit proxy.
            assert_eq!(transform.translation, Vec3::X * 1.5);
            assert!((transform.orientation() * Vec3::Y).abs_diff_eq(Vec3::X, 1e-5));
        }
        assert_eq!(
            placed.typed::<ModelScene3dSource>().unwrap().is_some(),
            name == "Model.glb"
        );
        let after = ws.session().document().scene().clone();
        assert!(ws.undo());
        assert_eq!(ws.session().document().scene(), &before);
        assert!(ws.redo());
        assert_eq!(ws.session().document().scene(), &after);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter for offscreen rendering"]
fn spatial_viewport_renders_shaded_models_and_occludes_gizmos() {
    crate::blueprints::with_workbench_stack(render_shaded_fixture).unwrap();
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
    let mesh = nara_render_data::geometry::cuboid(size).unwrap();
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
fn initial_async_model_load_frames_real_bounds_once() {
    use nara_asset::{
        AssetProductRef, AssetScanMode, AssetSourcePath, ProjectAssetDatabase,
        model::export_mesh_to_glb,
    };
    use nara_scene::{authoring::SceneEntity, components::ModelScene3dSource};
    let (_copy, mut ws) = crate::workspace::fixture();
    let id = open_spatial_tab(&mut ws);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("assets");
    std::fs::create_dir(&dir).unwrap();
    let model = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    std::fs::write(
        dir.join("large.glb.meta"),
        format!(
            r#"AssetMeta(id:"{}",importer:"nara.baozi",settings:())"#,
            model.source_id()
        ),
    )
    .unwrap();
    let mut doc = SceneDocument::new(id);
    let mut row = SceneEntity::new(
        EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap(),
        "Large",
    );
    row.set(&ModelScene3dSource {
        model,
        material: None,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: "none".into(),
    })
    .unwrap();
    doc.entities.push(row);
    let source = DirAssetSource::new(root.path()).unwrap();
    let load = |size| {
        let mesh = nara_render_data::geometry::cuboid(Vec3::splat(size)).unwrap();
        std::fs::write(
            dir.join("large.glb"),
            export_mesh_to_glb(&mesh, &Default::default()).unwrap(),
        )
        .unwrap();
        let database = ProjectAssetDatabase::scan(
            root.path(),
            &[AssetSourcePath::new("assets").unwrap()],
            AssetScanMode::ReadOnly,
        )
        .unwrap();
        PreviewAssets::load(&doc, &source, &database, &PreviewAssets::default()).unwrap()
    };
    let large = load(20.);
    let larger = load(40.);
    let revision = || PreviewStamp {
        document: EditorSession::new_untitled(id, ws.session().registry().clone())
            .unwrap()
            .stamp(),
        ..ws.preview_revision()
    };
    let layout = ViewportLayout {
        origin: Vec2::ZERO,
        size: PanelSize::new(800., 520.).unwrap(),
        scale: 1.,
    };
    for action in 0..5 {
        let mut viewport = EditorViewport::new().unwrap();
        viewport.sync_scene(&doc, &PreviewAssets::default(), revision(), &[]);
        viewport.apply_layout(layout);
        match action {
            1 => viewport.camera_3d.pan(Vec2::X * 15.).unwrap(),
            2 => viewport.camera_3d.orbit(Vec2::Y * 12.).unwrap(),
            3 => viewport.camera_3d.fly_move(Vec3::Z, 0.1).unwrap(),
            4 => viewport.frame_selection(&[]),
            _ => {}
        }
        let camera = viewport.camera_3d;
        viewport.sync_scene(&doc, &large, revision(), &[]);
        viewport.apply_layout(layout);
        if action == 0 {
            assert!(viewport.camera_3d.position().length() > camera.position().length() * 10.);
        } else {
            assert_eq!(viewport.camera_3d, camera);
        }
        let after = viewport.camera_3d;
        viewport.sync_scene(&doc, &larger, revision(), &[]);
        viewport.apply_layout(layout);
        assert_eq!(viewport.camera_3d, after);
    }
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

#[test]
fn incomplete_geometry_keeps_full_and_incremental_spatial_sync_live() {
    use nara_editor_core::{EditorCommand, InspectorModel};
    use nara_reflect::{ComponentFieldPath, ComponentTypeId, ComponentValue};
    use nara_scene::{authoring::SceneEntity, components::Collider3dSource, spatial::Transform};
    let (_copy, mut ws) = crate::workspace::fixture();
    open_spatial_tab(&mut ws);
    let [target, other] = [0, 1].map(|_| EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap());
    for id in [target, other] {
        let mut row = SceneEntity::new(id, "Target");
        row.set(&Transform::IDENTITY).unwrap();
        if id == target {
            row.set(&Collider3dSource::default()).unwrap();
        }
        assert!(ws.apply(EditorCommand::Create(row)));
    }
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    for (i, shape) in ["convex_hull", "trimesh", "heightfield"]
        .into_iter()
        .enumerate()
    {
        assert!(ws.apply(EditorCommand::SetField {
            entities: vec![target],
            component: ComponentTypeId::new("nara.Collider3dSource"),
            path: ComponentFieldPath::from_fields(["shape"]),
            value: ComponentValue::String(shape.into())
        }));
        assert_eq!(
            InspectorModel::for_session_targets(ws.session(), &[target])
                .cook_diagnostics
                .len(),
            1
        );
        viewport.sync_workspace(&ws);
        let x = (i + 1) as f32;
        assert!(ws.apply(EditorCommand::SetField {
            entities: vec![other],
            component: ComponentTypeId::new("nara.Transform"),
            path: ComponentFieldPath::from_fields(["translation", "x"]),
            value: ComponentValue::f64(x.into()).unwrap()
        }));
        for view in [&mut viewport, &mut EditorViewport::new().unwrap()] {
            view.sync_workspace(&ws);
            assert!(view.last_error.is_none(), "{:?}", view.last_error);
            let marker = view.scene.marker(target).unwrap();
            assert_eq!(marker.bounds().half_extents(), Vec3::splat(0.5));
            assert!(marker.collider().is_none());
            assert_eq!(view.scene.world_3d(other).unwrap().translation.x, x);
        }
    }
}

#[test]
fn tile_brush_captures_primary_and_secondary_and_rolls_back_focus_loss() {
    crate::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = crate::workspace::fixture();
        assert!(ws.open_asset(&nara_core::vfs::VfsPath::new("sector-2.scene.ron").unwrap()));
        let row = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.name == "Arena deck")
            .unwrap();
        let entity = row.id;
        let tileset = row
            .typed::<nara_scene::components::TilemapSource>()
            .unwrap()
            .unwrap()
            .tileset;
        ws.select([entity]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ws.preview_assets().tileset(tileset).is_none() {
            ws.poll_background(false);
            assert!(
                std::time::Instant::now() < deadline,
                "{:?}",
                ws.console.entries()
            );
            std::thread::yield_now();
        }
        let mut viewport = EditorViewport::new().unwrap();
        viewport.sync_workspace(&ws);
        assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
        viewport.tool = ToolMode::TileBrush;
        viewport.brush.active_tile = 1;
        let (mut ui, _mount, node) = scene_pane();
        let bounds = ui.tree.bounds(node).unwrap();
        viewport.apply_layout(read_layout(&ui.tree, node, 1.).unwrap());
        let center = viewport
            .camera_2d
            .world_to_panel(WorldPoint(Vec2::ZERO))
            .unwrap()
            .0
            + Vec2::new(bounds.x, bounds.y);
        let end = center + Vec2::X * viewport.camera_2d.zoom() * 96.;
        let id = PointerId::Mouse;
        let mut modifiers = fret_core::Modifiers::default();
        let mut dispatch = |ws: &mut Workspace, event: InputEvent, mods| {
            ui.tree.set_input_modifiers(mods);
            let mut response = ui.controls.dispatch(
                &mut ui.tree,
                &mut ui.store,
                ui.root,
                event.clone(),
                Default::default(),
            );
            viewport.handle_input(&mut ui.tree, node, &event, &mut response, ws);
            viewport.sync_workspace(ws);
        };
        let values =
            |ws: &Workspace| selected_tilemap(ws.session()).unwrap().1.cells.0[115..119].to_vec();
        let doc = ws.active_tab().id;
        let depth = ws.documents.undo_status(doc).depth;
        for (button, expected) in [(PointerButton::Primary, 2), (PointerButton::Secondary, 0)] {
            dispatch(
                &mut ws,
                InputEvent::PointerDown {
                    id,
                    button,
                    point: center.to_array(),
                },
                modifiers,
            );
            assert_eq!(values(&ws)[0], expected, "{:?}", ws.console.entries());
            let cancel = if button == PointerButton::Primary {
                InputEvent::WindowFocus(false)
            } else {
                InputEvent::KeyDown {
                    stroke: fret_core::KeyStroke::logical(KeyCode::Escape, modifiers),
                    repeat: false,
                }
            };
            dispatch(&mut ws, cancel, modifiers);
            assert_eq!(values(&ws), [1; 4]);
            assert_eq!(ws.documents.undo_status(doc).depth, depth);
            dispatch(&mut ws, InputEvent::WindowFocus(true), modifiers);
            dispatch(
                &mut ws,
                InputEvent::PointerDown {
                    id,
                    button,
                    point: center.to_array(),
                },
                modifiers,
            );
            dispatch(
                &mut ws,
                InputEvent::PointerUp {
                    id,
                    button,
                    point: end.to_array(),
                },
                modifiers,
            );
            assert_eq!(values(&ws), [expected; 4]);
            assert_eq!(ws.documents.undo_status(doc).depth, depth + 1);
            assert!(ws.undo());
            assert_eq!(values(&ws), [1; 4]);
        }
        let button = PointerButton::Primary;
        modifiers.alt = true;
        dispatch(
            &mut ws,
            InputEvent::PointerDown {
                id,
                button,
                point: center.to_array(),
            },
            modifiers,
        );
        dispatch(
            &mut ws,
            InputEvent::PointerUp {
                id,
                button,
                point: center.to_array(),
            },
            modifiers,
        );
        assert_eq!(values(&ws), [0, 1, 1, 1]);
        modifiers.alt = false;
        modifiers.shift = true;
        dispatch(
            &mut ws,
            InputEvent::PointerDown {
                id,
                button,
                point: end.to_array(),
            },
            modifiers,
        );
        assert_eq!(viewport.brush.active_tile, 0);
        assert!(!ws.session().gesture_active());
    })
    .unwrap();
}

#[test]
fn timeline_previews_relay_scale_only_in_the_viewport() {
    use crate::{inspector::InspectorPanel, panels::set_str};
    use nara_core::vfs::VfsPath;
    let (_project, mut ws) = crate::workspace::fixture();
    let original = ws.session().preview_scene().clone();
    let id = original
        .entities
        .iter()
        .find(|row| row.name == "Power cell B")
        .unwrap()
        .id;
    ws.select([id]);
    ws.selected_asset = Some(VfsPath::new("cell-breathe.anim.ron").unwrap());
    let mut viewport = EditorViewport::new().unwrap();
    let assets = PreviewAssets::load(
        &original,
        &DirAssetSource::new(ws.project.directory()).unwrap(),
        ws.project.asset_database(),
        ws.preview_assets(),
    )
    .unwrap();
    viewport.sync_scene(&original, &assets, ws.preview_revision(), &[id]);
    let mut panel = InspectorPanel::default();
    let mut store = fret_data::DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    let check =
        |viewport: &mut EditorViewport, panel: &InspectorPanel, ws: &Workspace, expected: Vec2| {
            viewport.sync_animation(ws, panel);
            assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
            let affine = viewport.scene.world_affine(id).unwrap();
            let scale = Vec2::new(
                affine.matrix2.x_axis.length(),
                affine.matrix2.y_axis.length(),
            );
            assert!(
                scale.abs_diff_eq(expected, 1e-5),
                "{scale:?} != {expected:?}"
            );
            assert_eq!(ws.session().preview_scene(), &original);
            assert!(!ws.session().is_dirty());
        };
    set_str(&mut store, "nara.anim.time_input", "800");
    panel.timeline_command("scrub", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0., true);
    check(&mut viewport, &panel, &ws, Vec2::splat(1.11));
    panel.timeline_command("add", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0., true);
    set_str(&mut store, "nara.anim.value_input", "1.30");
    panel.timeline_command("value", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0., true);
    check(&mut viewport, &panel, &ws, Vec2::new(1.30, 1.11));
    panel.timeline_command("undo", &mut store, &mut ws);
    assert!(!panel.animation_pending());
    check(&mut viewport, &panel, &ws, Vec2::splat(1.11));
    panel.timeline_command("redo", &mut store, &mut ws);
    panel.timeline_command("save", &mut store, &mut ws);
    check(&mut viewport, &panel, &ws, Vec2::new(1.30, 1.11));
    panel.timeline_command("play", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0.8, false);
    panel.timeline_command("play", &mut store, &mut ws);
    check(&mut viewport, &panel, &ws, Vec2::splat(1.22));
    let key = nara_editor_core::animation_timeline::tick(std::time::Duration::from_millis(800));
    panel.move_timeline_key(key.as_i64() as u64 + 1, 168., &mut ws);
    panel.sync_timeline(&mut store, &ws, 0., true);
    assert_eq!(
        panel.animation_preview(&ws).unwrap().2,
        std::time::Duration::from_millis(400)
    );
    let unchanged_y = 1.0 + 0.22 * (1.0 - std::f32::consts::FRAC_PI_4.cos()) * 0.5;
    check(&mut viewport, &panel, &ws, Vec2::new(1.30, unchanged_y));
    panel.timeline_command("undo", &mut store, &mut ws);
    panel.timeline_command("cancel", &mut store, &mut ws);
    check(&mut viewport, &panel, &ws, Vec2::ONE);
    ws.selected_asset = None;
    panel.sync_timeline(&mut store, &ws, 0., true);
    check(&mut viewport, &panel, &ws, Vec2::ONE);
}

#[test]
fn viewport_2d_framing_guide_and_3d_clearance_overlays_default_off_and_emit_when_enabled() {
    use nara_core::UVec2;
    use nara_editor_gizmo::{DoorwayCalloutOverlay3d, JointOverlay3d};
    use nara_editor_ipc::spatial_ai::{CapsuleProbe3d, ClearanceBlockKind};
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
    use nara_editor_viewport::{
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
        tileset: tileset_id,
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
