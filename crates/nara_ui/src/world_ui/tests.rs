use std::time::Duration;

use nara_asset::AssetPlugin;
use nara_input::InputPlugin;
use nara_render_core::{ExtractedView, RenderViewId, ViewMapping3d, ViewportRect};
use nara_scene::spatial::{ChildOf, Spatial3dPlugin, Transform3d, Visibility};

use super::*;
use crate::{UiDocument, UiPlugin, parse_blueprint};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, Spatial3dPlugin, UiPlugin))
        .unwrap();
    app
}

fn mount(app: &mut App) -> (UiId, (WorldUi3d, WorldUiMount)) {
    let document = UiDocument::new(
        parse_blueprint("template Panel { button width=40 height=40; }").unwrap(),
        "Panel",
    )
    .unwrap();
    let id = app.world_mut().unwrap().non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    (
        id,
        WorldUiMount::from_ui_id(id, Vec2::new(1.0, 0.5), Extent2d::new(100, 50).unwrap()),
    )
}

#[test]
fn ecs_mount_follows_hierarchy_visibility_and_component_lifetime() {
    let mut app = app();
    let (id, panel) = mount(&mut app);
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((Transform3d::from_translation(Vec3::X), Visibility::Visible))
        .id();
    let entity = world.spawn((panel, ChildOf(parent))).id();
    assert!(world.get::<Transform3d>(entity).is_some());
    world.get_mut::<Transform3d>(entity).unwrap().translation = Vec3::Y;

    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert_eq!(ui.world_ui_id(entity), Some(id));
    assert_eq!(
        ui.surface_mode(id),
        Some(UiSurfaceMode::WorldSpace3d {
            transform: Mat4::from_translation(Vec3::X + Vec3::Y),
            size_meters: Vec2::new(1.0, 0.5),
            resolution: Extent2d::new(100, 50).unwrap(),
            double_sided: false,
            depth_test: true,
        })
    );

    *app.world_mut()
        .unwrap()
        .get_mut::<Visibility>(parent)
        .unwrap() = Visibility::Hidden;
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<InheritedVisibility>(entity),
        Some(&InheritedVisibility::HIDDEN)
    );
    assert!(!world.non_send::<Ui>().surfaces.borrow()[&id].world.visible);

    let world = app.world_mut().unwrap();
    *world.get_mut::<Visibility>(parent).unwrap() = Visibility::Visible;
    world.get_mut::<WorldUi3d>(entity).unwrap().visible = false;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        !app.world().non_send::<Ui>().surfaces.borrow()[&id]
            .world
            .visible
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<WorldUi3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().non_send::<Ui>().document(id).is_none());

    let (id, panel) = mount(&mut app);
    app.world_mut().unwrap().entity_mut(entity).insert(panel);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    app.world_mut().unwrap().despawn(entity);
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.world_ui_id(entity).is_none());
    assert!(ui.document(id).is_none());
}

#[test]
fn discarded_code_first_panels_release_mounts_even_before_the_first_extract() {
    let mut app = app();
    let (discarded, short_lived) = mount(&mut app);
    let (replaced, original) = mount(&mut app);
    let (kept, replacement) = mount(&mut app);
    let world = app.world_mut().unwrap();
    let short_lived = world.spawn(short_lived).id();
    world.despawn(short_lived);
    let current = world.spawn(original).insert(replacement.clone()).id();
    let duplicate = world.spawn(replacement).id();
    world.despawn(duplicate);

    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(discarded).is_none());
    assert!(ui.document(replaced).is_none());
    assert_eq!(ui.world_ui_id(current), Some(kept));
    assert!(ui.document(kept).is_some());
}

#[test]
fn billboards_follow_the_current_primary_camera_and_keep_position_and_scale() {
    let mut app = app();
    let (sphere, mut spherical) = mount(&mut app);
    let (cylinder, mut cylindrical) = mount(&mut app);
    spherical.0.billboard = WorldUiBillboard::Spherical;
    cylindrical.0.billboard = WorldUiBillboard::CylindricalY;
    let transform = Transform3d {
        translation: Vec3::X,
        scale: Vec3::new(2.0, 3.0, 1.0),
        ..Transform3d::IDENTITY
    };
    let world = app.world_mut().unwrap();
    world.spawn((spherical, transform));
    world.spawn((cylindrical, transform));
    let eye = Vec3::new(4.0, 4.0, 3.0);
    let camera = world.spawn(Transform3d::from_translation(eye)).id();
    let other = world.spawn(Transform3d::from_translation(Vec3::NEG_X)).id();
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::PrimaryWindow,
        ViewportRect::new(0, 0, 100, 100).unwrap(),
        ViewMapping3d::new(projection).unwrap(),
        1,
        None,
    );
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: other,
        target: RenderTarget::Window(WindowId::new(2)),
        order: 0,
        ..view
    });
    views.push(view);
    world.insert_resource(views);
    let matrix = |app: &App, ui| {
        let Some(UiSurfaceMode::WorldSpace3d { transform, .. }) =
            app.world().non_send::<Ui>().surface_mode(ui)
        else {
            panic!("missing panel")
        };
        transform
    };

    app.update_with_delta(Duration::ZERO).unwrap();
    let spherical = matrix(&app, sphere);
    let cylindrical = matrix(&app, cylinder);
    assert!(
        spherical
            .z_axis
            .truncate()
            .abs_diff_eq(Vec3::new(3.0, 4.0, 3.0).normalize(), 1e-5)
    );
    assert!(
        cylindrical
            .z_axis
            .truncate()
            .abs_diff_eq(Vec3::new(3.0, 0.0, 3.0).normalize(), 1e-5)
    );
    assert!(
        cylindrical
            .y_axis
            .truncate()
            .abs_diff_eq(Vec3::Y * 3.0, 1e-5)
    );
    for matrix in [spherical, cylindrical] {
        assert_eq!(matrix.w_axis.truncate(), transform.translation);
        assert!((matrix.x_axis.length() - 2.0).abs() < 1e-5);
    }

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(camera)
        .unwrap()
        .translation = Vec3::NEG_Z + Vec3::X;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(matrix(&app, sphere).z_axis.truncate(), Vec3::NEG_Z);
    assert_eq!(matrix(&app, cylinder).z_axis.truncate(), Vec3::NEG_Z);
}

#[test]
fn temporarily_disabling_world_ui_entity_preserves_mounted_document() {
    use nara_ecs::bevy_ecs::entity_disabling::Disabled;

    let mut app = app();
    let (id, panel) = mount(&mut app);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform3d::IDENTITY, panel))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    assert!(app.world().non_send::<Ui>().document(id).is_some());

    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world().non_send::<Ui>().document(id).is_some(),
        "disabling an entity must not unmount its WorldUi3d document"
    );

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    assert!(app.world().non_send::<Ui>().document(id).is_some());
}
