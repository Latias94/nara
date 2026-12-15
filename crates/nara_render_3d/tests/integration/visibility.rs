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

#[test]
fn straddling_bounds_and_auxiliary_views_bypass_closed_room_rejection() {
    let mut world = World::new();
    rooms(&mut world);
    let id = world.spawn(PortalRoomId(1)).id();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    scene.capture(&world);
    for opted_in in [true, false] {
        let cull = scene
            .prepare_for_view(view(), view().clip, opted_in, &mut scratch, |_, _| true)
            .unwrap();
        let at = |z| Aabb3d::from_center_half_extents(Vec3::Z * z, Vec3::splat(0.25)).unwrap();
        assert!(cull.is_visible(id, &at(-2.1)));
        assert!(cull.is_visible(id, &at(-6.1)));
        assert_eq!(cull.is_visible(id, &at(-4.)), !opted_in);
    }
}
#[test]
fn rebasing_absolute_rooms_and_links_is_idempotent() {
    use nara_scene::spatial::WorldOriginOffset3d;
    let mut world = World::new();
    world.insert_resource(PortalVisibilityConfig);
    let offset = Vec3::X * 10000.;
    for (id, center) in [(0, offset), (1, Vec3::ZERO), (2, offset - Vec3::Z * 4.)] {
        world.spawn(PortalRoom3d {
            id: PortalRoomId(id),
            bounds: Aabb3d::from_center_half_extents(center, Vec3::splat(2.)).unwrap(),
        });
    }
    let door = world
        .spawn(PortalLink3d {
            from: PortalRoomId(0),
            to: PortalRoomId(2),
            corners: [(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]
                .map(|(x, y)| offset + Vec3::new(x, y, -2.)),
            open: false,
            two_way: false,
        })
        .id();
    let id = world.spawn(PortalRoomId(2)).id();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    scene.capture(&world);
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: offset.as_dvec3().to_array(),
        ..Default::default()
    });
    for open in [false, true, true, false] {
        world.get_mut::<PortalLink3d>(door).unwrap().open = open;
        scene.capture(&world);
        let cull = scene.prepare(view(), &mut scratch, |_, _| true).unwrap();
        assert_eq!(
            cull.is_visible(
                id,
                &Aabb3d::from_center_half_extents(Vec3::NEG_Z * 4., Vec3::splat(0.1)).unwrap()
            ),
            open
        );
    }
}
#[test]
fn occluder_winding_and_singular_models_match_draw_admission() {
    for (scale, double_sided, visible) in [
        (Vec3::ONE, false, false),
        (Vec3::new(1., 1., -1.), false, true),
        (Vec3::new(-1., 1., 1.), false, false),
        (Vec3::new(1., 1., -1.), true, false),
        (Vec3::new(1., 1., 0.), false, true),
        (Vec3::new(1., 1., 0.), true, true),
    ] {
        let mut world = World::new();
        world.insert_resource(SoftwareOccluderConfig::default());
        let mut wall = SoftwareOccluder3d::quad_occluder(Vec2::ONE);
        wall.double_sided = double_sided;
        world.spawn((
            wall,
            GlobalTransform3d::from_transform(Transform3d::from_xyz(0., 0., -2.).with_scale(scale)),
        ));
        let object = world.spawn_empty().id();
        let mut scene = VisibilityScene3d::default();
        let mut scratch = VisibilityScratch3d::default();
        scene.capture(&world);
        let cull = scene.prepare(view(), &mut scratch, |_, _| true).unwrap();
        assert_eq!(
            cull.is_visible(
                object,
                &Aabb3d::from_center_half_extents(Vec3::NEG_Z * 4., Vec3::splat(0.1)).unwrap()
            ),
            visible,
            "{scale:?}"
        );
    }
}
#[test]
fn wall_in_invisible_room_cannot_occlude_untagged_draws() {
    let mut world = World::new();
    let door = rooms(&mut world);
    world.insert_resource(SoftwareOccluderConfig::default());
    let wall = world
        .spawn((
            SoftwareOccluder3d::quad_occluder(Vec2::ONE),
            PortalRoomId(1),
        ))
        .id();
    let object = world.spawn_empty().id();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    // Test both a wall inside B and one touching the visible room at z = -2.
    for (z, open) in [(-3., true), (-3., false), (-2., false), (-2., true)] {
        world
            .entity_mut(wall)
            .insert(GlobalTransform3d::from_transform(Transform3d::from_xyz(
                0., 0., z,
            )));
        world.get_mut::<PortalLink3d>(door).unwrap().open = open;
        scene.capture(&world);
        let cull = scene.prepare(view(), &mut scratch, |_, _| true).unwrap();
        assert_eq!(
            cull.is_visible(
                object,
                &Aabb3d::from_center_half_extents(Vec3::NEG_Z * 4., Vec3::splat(0.1)).unwrap()
            ),
            !open
        );
    }
}
#[test]
fn large_camera_translation_preserves_sub_ulp_occluder_offset() {
    use nara_core::Mat4;
    let mut world = World::new();
    world.insert_resource(SoftwareOccluderConfig::default());
    let mut wall = SoftwareOccluder3d::quad_occluder(Vec2::ONE);
    for v in std::sync::Arc::make_mut(&mut wall.vertices) {
        v.z = -0.001;
    }
    world.spawn((
        wall,
        GlobalTransform3d::from_transform(Transform3d::from_xyz(0., 0., 49998.)),
    ));
    let object = world.spawn_empty().id();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    scene.capture(&world);
    let eye = Vec3::Z * 50000.;
    // Reverse-Z orthographic, near 0 and far 10.
    let projection = Mat4::from_translation(Vec3::Z) * Mat4::from_scale(Vec3::new(0.5, 0.5, 0.1));
    let clip = projection * Mat4::from_translation(-eye);
    let view = MeshletView {
        eye,
        clip,
        frustum: Frustum::from_clip_matrix(clip).unwrap(),
        ..view()
    };
    let cull = scene.prepare(view, &mut scratch, |_, _| true).unwrap();
    for (z, visible) in [(49998., true), (49997., false)] {
        assert_eq!(
            cull.is_visible(
                object,
                &Aabb3d::from_center_half_extents(Vec3::Z * z, Vec3::new(0.1, 0.1, 0.)).unwrap()
            ),
            visible
        );
    }
}
#[test]
fn meshlet_pixel_threshold_uses_unjittered_projection() {
    use nara_core::Mat4;
    let mut world = World::new();
    world.insert_resource(MeshletCullingSeam);
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let data = MeshletData3d::new(mesh.clone(), 2).unwrap();
    let mut view = view();
    let expanded = Mat4::from_scale(Vec3::new(0.99, 0.99, 1.)) * view.clip;
    view.frustum = Frustum::from_clip_matrix(expanded).unwrap();
    let transform = Affine3A::from_translation(Vec3::NEG_Z * 4.);
    let radius = data.table().meshlets[0].radius;
    view.min_pixels = 0.995 * 128. * radius / (4. - radius);
    assert!(
        !MeshletView {
            clip: expanded,
            ..view
        }
        .any_visible(data.table(), transform, true)
    );
    let id = world.spawn(data).id();
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    scene.capture(&world);
    let cull = scene
        .prepare_for_view(view, expanded, false, &mut scratch, |_, _| true)
        .unwrap();
    assert!(cull.mesh_visible(id, &mesh, transform, true));
}
