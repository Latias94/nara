use super::*;
use fret_render::UiSurface;
use nara_core::vfs::DirAssetSource;
use nara_scene::spatial::Transform2d;

#[test]
fn releasing_secondary_keeps_the_primary_gizmo_drag_open() {
    crate::blueprints::with_workbench_stack(exercise_interleaved_buttons).unwrap();
}

fn exercise_interleaved_buttons() {
    use crate::{
        blueprints::{compile_editor_blueprint, editor_text_cache, find_key, mount_pane_surface},
        panels::seed_shared,
    };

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

    let mut store = fret_data::DataStore::new();
    seed_shared(&mut store, "Drag test", true, false);
    crate::app::seed_scene_store(&mut store);
    let mut text = editor_text_cache(false);
    let (mut ui, _mount) = mount_pane_surface(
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
