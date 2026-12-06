use nara_asset::allocate_anonymous_handle;
use nara_core::Color;
use nara_render_core::{RenderImage2d, RenderTarget};
use nara_scene::spatial::{ChildOf, Transform3d, Visibility, register_spatial_3d};

use super::*;

#[test]
fn extraction_uses_propagated_transforms_and_hysteresis_at_each_boundary() {
    let mut app = fixture();
    let world = app.world_mut().unwrap();
    let camera_parent = world.spawn(Transform3d::IDENTITY).id();
    let camera = world
        .spawn((Camera3d::default(), ChildOf(camera_parent)))
        .id();
    let image = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let fallback = world
        .spawn((
            Camera3d::default().with_target(image).with_order(-1),
            Transform3d::from_translation(Vec3::X * 40.0),
        ))
        .id();
    let near = insert_mesh(world, 1.0);
    let far = insert_mesh(world, 2.0);
    let group = world
        .spawn((
            LodGroup3dHandles(vec![
                LodLevel3dHandles {
                    max_distance: 20.0,
                    mesh: far,
                    material: None,
                },
                LodLevel3dHandles {
                    max_distance: 10.0,
                    mesh: near,
                    material: None,
                },
            ]),
            LodGroup3d {
                hysteresis: 1.0,
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::X * 40.0),
            Visibility::Inherited,
        ))
        .id();

    for (distance, size, culled) in [
        (9.0, 1.0, false),
        (10.5, 1.0, false),
        (11.5, 2.0, false),
        (9.5, 2.0, false),
        (8.5, 1.0, false),
        (20.5, 2.0, false),
        (21.0, 2.0, false),
        (21.5, 2.0, true),
        (19.5, 2.0, true),
        (19.0, 2.0, false),
    ] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(camera_parent)
            .unwrap()
            .translation
            .x = 40.0 - distance;
        app.update().unwrap();
        let world = app.world();
        assert_eq!(mesh_size(world, group), size, "distance {distance}");
        assert_eq!(world.get::<LodCulled3d>(group).is_some(), culled);
        assert_eq!(world.get::<Visibility>(group), Some(&Visibility::Inherited));
        assert!(world.get::<InheritedVisibility>(group).unwrap().get());
    }

    app.world_mut()
        .unwrap()
        .get_mut::<Camera3d>(camera)
        .unwrap()
        .enabled = false;
    app.update().unwrap();
    assert_eq!(mesh_size(app.world(), group), 1.0);
    assert!(app.world_mut().unwrap().despawn(fallback));
    app.update().unwrap();
    assert!(app.world().get::<Mesh3d>(group).is_none());
    assert!(app.world().get::<LodCulled3d>(group).is_none());
}

#[test]
fn unavailable_lods_keep_the_current_draw_and_resident_replacements_are_reversible() {
    let mut app = fixture();
    let world = app.world_mut().unwrap();
    let camera = world.spawn(Camera3d::default()).id();
    let near = allocate_anonymous_handle().unwrap();
    let far = insert_mesh(world, 2.0);
    let material_handle = allocate_anonymous_handle().unwrap();
    let authored = StandardMaterial::default();
    let override_material = authored.clone().with_base_color(Color::BLACK).unwrap();
    let entity = world
        .spawn((
            LodGroup3dHandles(vec![
                LodLevel3dHandles {
                    max_distance: 10.0,
                    mesh: near,
                    material: Some(material_handle),
                },
                LodLevel3dHandles {
                    max_distance: 20.0,
                    mesh: far,
                    material: None,
                },
            ]),
            LodGroup3d {
                ..Default::default()
            },
            Mesh3d(Arc::new(mesh(0.5))),
            authored.clone(),
            Visibility::Hidden,
        ))
        .id();
    app.update().unwrap();
    assert_eq!(mesh_size(app.world(), entity), 0.5);

    move_camera(&mut app, camera, 15.0);
    assert_eq!(mesh_size(app.world(), entity), 2.0);
    move_camera(&mut app, camera, 25.0);
    assert!(app.world().get::<LodCulled3d>(entity).is_some());
    move_camera(&mut app, camera, 1.0);
    assert!(app.world().get::<LodCulled3d>(entity).is_none());
    assert_eq!(mesh_size(app.world(), entity), 2.0);
    assert!(Arc::ptr_eq(
        &app.world().get::<StandardMaterial>(entity).unwrap().0,
        &authored.0
    ));

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<MeshAsset>>()
        .insert(near, mesh(1.0));
    app.update().unwrap();
    assert_eq!(mesh_size(app.world(), entity), 2.0);
    assert!(Arc::ptr_eq(
        &app.world().get::<StandardMaterial>(entity).unwrap().0,
        &authored.0
    ));
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<StandardMaterial>>()
        .insert(material_handle, override_material.clone());
    app.update().unwrap();
    assert_eq!(mesh_size(app.world(), entity), 1.0);
    assert!(Arc::ptr_eq(
        &app.world().get::<StandardMaterial>(entity).unwrap().0,
        &override_material.0,
    ));

    let world = app.world_mut().unwrap();
    let edited = authored.with_base_color(Color::rgb(0.1, 0.2, 0.3)).unwrap();
    world.entity_mut(entity).insert(edited.clone());
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(near, mesh(3.0));
    app.update().unwrap();
    assert_eq!(mesh_size(app.world(), entity), 3.0);

    move_camera(&mut app, camera, 15.0);
    assert_eq!(mesh_size(app.world(), entity), 2.0);
    assert!(Arc::ptr_eq(
        &app.world().get::<StandardMaterial>(entity).unwrap().0,
        &edited.0,
    ));
    move_camera(&mut app, camera, 25.0);
    assert!(app.world().get::<LodCulled3d>(entity).is_some());

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<LodGroup3d>();
    app.update().unwrap();
    assert_eq!(mesh_size(app.world(), entity), 0.5);
    assert!(app.world().get::<LodCulled3d>(entity).is_none());
    assert_eq!(
        app.world().get::<Visibility>(entity),
        Some(&Visibility::Hidden)
    );
}

fn fixture() -> App {
    let mut app = App::new();
    register_spatial_3d(app.world_mut().unwrap());
    app.init_resource::<Assets<MeshAsset>>().unwrap();
    crate::camera::install(&mut app).unwrap();
    install(&mut app).unwrap();
    app
}

fn insert_mesh(world: &mut World, size: f32) -> Handle<MeshAsset> {
    let handle = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(handle, mesh(size));
    handle
}

fn mesh(size: f32) -> MeshAsset {
    MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X * size, Vec3::Y * size],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap()
}

fn mesh_size(world: &World, entity: Entity) -> f32 {
    world.get::<Mesh3d>(entity).unwrap().0.positions()[1].x
}

fn move_camera(app: &mut App, camera: Entity, x: f32) {
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(camera)
        .unwrap()
        .translation
        .x = x;
    app.update().unwrap();
}
