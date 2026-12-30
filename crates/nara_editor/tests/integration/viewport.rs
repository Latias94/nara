use fret_core::{InputEvent, KeyCode, NodeId, PointerButton, input::PointerId};
use fret_render::UiSurface;
use nara_core::{EntityUuid, Vec2, Vec3, vfs::DirAssetSource};
use nara_editor::{
    viewport::{EditorViewport, ViewportMode, read_layout},
    workspace::Workspace,
};
use nara_editor_core::{EditorSession, ToolMode};
use nara_editor_core::{
    viewport::{PanelSize, WorldPoint, selected_tilemap},
    viewport3d::{ViewportCamera3D, ViewportProjection3D},
};
use nara_editor_viewport_wgpu::{PreviewAssets, PreviewStamp, ViewportLayout};
use nara_scene::{authoring::SceneDocument, spatial::Transform};
#[path = "../support/viewport.rs"]
mod fixtures;
use fixtures::*;

#[test]
fn workspace_preview_updates_lighting_on_create_hide_and_undo() {
    use nara_editor_core::EditorCommand;
    use nara_reflect::Schema as _;
    use nara_render_2d::lighting::capture_lighting_2d;
    use nara_render_data::{DirectionalLight2d, LightInfluence2d};
    use nara_scene::authoring::SceneEntity;

    let (_copy, mut ws) = super::projects::fixture();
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
        capture_lighting_2d(viewport.preview_scene().world()).is_some_and(|capture| {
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
fn initial_async_model_load_frames_real_bounds_once() {
    use nara_asset::{
        AssetProductRef, AssetScanMode, AssetSourcePath, ProjectAssetDatabase,
        model::export_mesh_to_glb,
    };
    use nara_scene::{authoring::SceneEntity, components::ModelScene3dSource};
    let (_copy, mut ws) = super::projects::fixture();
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
        let mesh = nara_geometry_gen::cuboid(Vec3::splat(size)).unwrap();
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
fn incomplete_geometry_keeps_full_and_incremental_spatial_sync_live() {
    use nara_editor_core::{EditorCommand, InspectorModel};
    use nara_reflect::{ComponentFieldPath, ComponentTypeId, ComponentValue};
    use nara_scene::{authoring::SceneEntity, components::Collider3dSource, spatial::Transform};
    let (_copy, mut ws) = super::projects::fixture();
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
            let marker = view.preview_scene().marker(target).unwrap();
            assert_eq!(marker.bounds().half_extents(), Vec3::splat(0.5));
            assert!(marker.collider().is_none());
            assert_eq!(
                view.preview_scene().world_3d(other).unwrap().translation.x,
                x
            );
        }
    }
}

#[test]
fn tile_brush_captures_primary_and_secondary_and_rolls_back_focus_loss() {
    nara_editor::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = super::projects::fixture();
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
        viewport.tile_brush_mut().active_tile = 1;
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
        assert_eq!(viewport.tile_brush().active_tile, 0);
        assert!(!ws.session().gesture_active());
    })
    .unwrap();
}

use fret_core::InputResponse;
use nara_editor_core::viewport::ViewportCamera2D;
fn present(viewport: &mut EditorViewport, ws: &Workspace, origin: Vec2) {
    let layout = ViewportLayout {
        origin,
        size: viewport.camera_3d.panel_size(),
        scale: 1.,
    };
    viewport.present_headless(ws.session(), layout).unwrap();
}
#[test]
fn orientation_triad_clicks_consume_input_without_selecting_behind_the_overlay() {
    nara_editor::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = super::projects::fixture();
        open_spatial_tab(&mut ws);
        let selected = ws.create_3d(Vec3::ZERO).unwrap();
        let before = ws.session().preview_scene().clone();
        let mut pane = SpatialPane::new(&ws, ToolMode::Select);
        for (axis, direction) in [(0, Vec3::X), (0, -Vec3::X), (1, Vec3::Y), (2, Vec3::Z)] {
            let bounds = pane.ui.tree.bounds(pane.node).unwrap();
            let origin = Vec2::new(bounds.x, bounds.y);
            present(&mut pane.viewport, &ws, origin);
            let snapshot = pane.viewport.presented_snapshot().unwrap();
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
            assert!(!pane.viewport.dragging());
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
    nara_editor::blueprints::with_workbench_stack(exercise_interleaved_buttons).unwrap();
}

fn planar_viewport(ws: &Workspace) -> EditorViewport {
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

    viewport
}

fn exercise_interleaved_buttons() {
    let (_copy, mut ws) = super::projects::fixture();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    assert!(ws.save(0).failures.is_empty());
    let mut viewport = planar_viewport(&ws);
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
    viewport.present_headless(ws.session(), layout).unwrap();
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
fn spatial_pointer_capture_rolls_back_on_focus_loss_and_commits_once_on_release() {
    nara_editor::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = super::projects::fixture();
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
            Vec3::from(
                viewport
                    .preview_scene()
                    .world_3d(target)
                    .unwrap()
                    .translation,
            )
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
            Vec3::from(
                viewport
                    .preview_scene()
                    .world_3d(target)
                    .unwrap()
                    .translation
            ),
            Vec3::ZERO
        );
    })
    .unwrap();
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
fn planar_drag_blocks_zoom_and_rolls_back_on_layout_change() {
    nara_editor::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = super::projects::fixture();
        ws.create(Vec2::ZERO, None, None).unwrap();
        let doc = ws.active_tab().id;
        let depth = ws.documents.undo_status(doc).depth;
        let before = ws.session().preview_scene().clone();
        let (ui, mount, node) = scene_pane();
        let layout = read_layout(&ui.tree, node, 1.).unwrap();
        let mut viewport = planar_viewport(&ws);
        viewport.camera_2d =
            ViewportCamera2D::new(layout.size, WorldPoint(Vec2::ZERO), 1.).unwrap();
        viewport.present_headless(ws.session(), layout).unwrap();
        let mut pane = SpatialPane {
            viewport,
            ui,
            _mount: mount,
            node,
            center: layout.origin + layout.size.as_vec2() * 0.5,
        };
        pane.press(&mut ws, PointerButton::Primary, Vec2::ZERO);
        pane.move_by(&mut ws, Vec2::X * 40.);
        assert_ne!(ws.session().preview_scene(), &before);
        let camera = pane.viewport.camera_2d;
        let wheel = InputEvent::Wheel {
            id: PointerId::Mouse,
            point: pane.center.to_array(),
            delta: [0., 120.],
            modifiers: Default::default(),
        };
        assert!(pane.send(&mut ws, wheel).consumed);
        assert_eq!(pane.viewport.camera_2d, camera);
        assert!(
            pane.viewport
                .cancel_if_resized(&mut pane.ui.tree, node, 2., &mut ws)
        );
        assert_eq!(ws.session().preview_scene(), &before);
        assert_eq!(ws.documents.undo_status(doc).depth, depth);
        assert!(!ws.session().gesture_active());
    })
    .unwrap();
}

#[test]
fn spatial_drag_handles_zoom_resize_and_dpi_changes() {
    nara_editor::blueprints::with_workbench_stack(|| {
        for dpi in [false, true] {
            let (_copy, mut ws) = super::projects::fixture();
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
                let mut text = nara_editor::blueprints::editor_text_cache(false);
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
    nara_editor::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = super::projects::fixture();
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
            Vec3::from(
                pane.viewport
                    .preview_scene()
                    .world_3d(entity)
                    .unwrap()
                    .translation
            ),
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
    nara_editor::blueprints::with_workbench_stack(|| {
        use nara_editor_core::EditorCommand;
        use nara_scene::{authoring::SceneEntity, spatial::Transform};
        let (_copy, mut ws) = super::projects::fixture();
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
    nara_editor::blueprints::with_workbench_stack(|| {
        use fret_core::{KeyStroke, Modifiers};
        let (_copy, mut ws) = super::projects::fixture();
        open_spatial_tab(&mut ws);
        ws.create_3d(Vec3::ZERO).unwrap();
        let mut pane = SpatialPane::new(&ws, ToolMode::Move);
        assert!(pane.viewport.toggle_space());
        assert_eq!(
            pane.viewport.gizmo_3d(ws.session()).unwrap().space(),
            nara_editor_core::viewport3d::GizmoSpace::Local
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
    nara_editor::blueprints::with_workbench_stack(|| {
        let (_copy, mut ws) = super::projects::fixture();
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
fn timeline_previews_relay_scale_only_in_the_viewport() {
    use nara_core::vfs::VfsPath;
    use nara_editor::{inspector::InspectorPanel, panels::set_str};
    let (_project, mut ws) = super::projects::fixture();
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
            let affine = viewport.preview_scene().world_affine(id).unwrap();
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
