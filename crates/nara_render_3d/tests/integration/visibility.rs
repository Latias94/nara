use nara_core::{
    Aabb3d, Affine3A, Vec2, Vec3, camera::rh::proj::directx::perspective_infinite_reverse,
};
use nara_ecs::World;
use nara_render_3d::{
    MeshletCullingSeam, MeshletData3d, PortalLink3d, PortalRoom3d, PortalRoomId,
    PortalVisibilityConfig, RenderLayers, SoftwareOccluder3d, SoftwareOccluderConfig, geometry,
};
use nara_render_data::{MeshletView, VisibilityScene3d, VisibilityScratch3d};
use nara_scene::spatial::{Frustum, GlobalTransform3d, InheritedVisibility, Transform3d};
fn view() -> MeshletView {
    let clip = perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 1., 0.1);
    MeshletView {
        clip,
        eye: Vec3::ZERO,
        frustum: Frustum::from_clip_matrix(clip).unwrap(),
        viewport: [128., 128.],
        min_pixels: 0.,
    }
}
pub(super) fn rooms(world: &mut World) -> nara_ecs::Entity {
    world.insert_resource(PortalVisibilityConfig);
    for i in [0, 1] {
        world.spawn(PortalRoom3d {
            id: PortalRoomId(i),
            bounds: Aabb3d::from_center_half_extents(
                Vec3::NEG_Z * (4. * i as f32),
                Vec3::splat(2.),
            )
            .unwrap(),
        });
    }
    world
        .spawn(PortalLink3d {
            from: PortalRoomId(0),
            to: PortalRoomId(1),
            corners: [(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]
                .map(|(x, y)| Vec3::new(x, y, -2.)),
            open: false,
            two_way: true,
        })
        .id()
}
#[test]
fn extraction_is_opt_in_and_recovers_from_empty_world_and_dynamic_membership() {
    let mut world = World::new();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    let id = world.spawn(PortalRoomId(1)).id();
    let unknown = world.spawn(PortalRoomId(2)).id();
    let bounds = Aabb3d::from_center_half_extents(Vec3::NEG_Z * 4., Vec3::splat(0.2)).unwrap();
    world.insert_resource(PortalVisibilityConfig);
    world.insert_resource(SoftwareOccluderConfig::default());
    scene.capture(&world);
    assert!(scene.prepare(view(), &mut scratch, |_, _| true).is_none());
    let door = rooms(&mut world);
    for open in [false, true, false] {
        world.get_mut::<PortalLink3d>(door).unwrap().open = open;
        scene.capture(&world);
        let cull = scene.prepare(view(), &mut scratch, |_, _| true).unwrap();
        assert_eq!(cull.is_visible(id, &bounds), open);
        assert!(cull.is_visible(unknown, &bounds));
    }
    world.entity_mut(id).remove::<PortalRoomId>();
    scene.capture(&world);
    assert!(
        scene
            .prepare(view(), &mut scratch, |_, _| true)
            .unwrap()
            .is_visible(id, &bounds)
    );
    world.remove_resource::<PortalVisibilityConfig>();
    scene.capture(&world);
    assert!(scene.prepare(view(), &mut scratch, |_, _| true).is_none());
}
#[test]
fn software_visibility_respects_transform_layer_and_disable_without_stale_depth() {
    let mut world = World::new();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    let object = world.spawn_empty().id();
    let bounds = Aabb3d::from_center_half_extents(Vec3::NEG_Z * 4., Vec3::splat(0.2)).unwrap();
    let wall = world
        .spawn((
            SoftwareOccluder3d::quad_occluder(Vec2::ONE),
            GlobalTransform3d::from_transform(Transform3d::from_xyz(0., 0., -2.)),
            RenderLayers::layer(1),
        ))
        .id();
    scene.capture(&world);
    assert!(scene.prepare(view(), &mut scratch, |_, _| true).is_none());
    world.insert_resource(SoftwareOccluderConfig::default());
    scene.capture(&world);
    for layer in [1, 0, 1] {
        let cull = scene
            .prepare(view(), &mut scratch, |id, layers| {
                id == wall && layers.intersects(RenderLayers::layer(layer))
            })
            .unwrap();
        assert_eq!(cull.is_visible(object, &bounds), layer == 0);
    }
    world.entity_mut(wall).insert(InheritedVisibility::HIDDEN);
    scene.capture(&world);
    assert!(scene.prepare(view(), &mut scratch, |_, _| true).is_none());
    world.entity_mut(wall).insert(InheritedVisibility::VISIBLE);
    world.get_mut::<SoftwareOccluder3d>(wall).unwrap().enabled = false;
    scene.capture(&world);
    assert!(scene.prepare(view(), &mut scratch, |_, _| true).is_none());
}
#[test]
fn meshlet_seam_keeps_double_sided_and_replaced_geometry() {
    let mut world = World::new();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let id = world
        .spawn(MeshletData3d::new(mesh.clone(), 1).unwrap())
        .id();
    world.insert_resource(MeshletCullingSeam);
    scene.capture(&world);
    let cull = scene.prepare(view(), &mut scratch, |_, _| true).unwrap();
    let transform = Affine3A::from_translation(Vec3::NEG_Z * 4.)
        * Affine3A::from_rotation_y(std::f32::consts::PI);
    assert!(!cull.mesh_visible(id, &mesh, transform, true));
    assert!(cull.mesh_visible(id, &mesh, transform, false));
    assert!(cull.mesh_visible(id, &geometry::quad(Vec2::ONE).unwrap(), transform, true));
    world.despawn(id);
    scene.capture(&world);
    assert!(scene.prepare(view(), &mut scratch, |_, _| true).is_none());
}
