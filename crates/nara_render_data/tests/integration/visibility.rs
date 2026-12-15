use nara_core::{
    Aabb3d, Mat4, Vec2, Vec3, camera::rh::proj::directx::perspective_infinite_reverse,
};
use nara_reflect::Schema;
use nara_render_data::*;
fn clip() -> Mat4 {
    perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 1., 0.1)
}
fn bounds(center: Vec3, half: f32) -> Aabb3d {
    Aabb3d::from_center_half_extents(center, Vec3::splat(half)).unwrap()
}
fn rooms() -> [PortalRoom3d; 3] {
    [0, 1, 2].map(|i| PortalRoom3d {
        id: PortalRoomId(i),
        bounds: bounds(Vec3::NEG_Z * (4. * i as f32), 2.),
    })
}
fn door(a: u32, b: u32, z: f32, left: f32, right: f32) -> PortalLink3d {
    PortalLink3d {
        from: PortalRoomId(a),
        to: PortalRoomId(b),
        open: true,
        two_way: true,
        corners: [(left, -1.), (right, -1.), (right, 1.), (left, 1.)]
            .map(|(x, y)| Vec3::new(x, y, z)),
    }
}
#[test]
fn portal_optional_schemas_roundtrip() {
    let link = door(0, 1, -2., -1., 1.);
    let room = rooms()[0];

    assert_eq!(
        PortalRoom3d::decode_component((&room.encode_component().unwrap()).into()).unwrap(),
        room
    );
    assert_eq!(
        PortalLink3d::decode_component((&link.encode_component().unwrap()).into()).unwrap(),
        link
    );
    #[cfg(feature = "cooked")]
    assert_eq!(
        PortalLink3d::decode_postcard(&link.encode_postcard().unwrap()).unwrap(),
        link
    );
}
#[test]
fn nested_tight_scissors_clip_against_parent_and_frustum() {
    let graph = PortalVisibilityGraph::new(
        &rooms(),
        &[door(0, 1, -2., -3., 0.5), door(1, 2, -6., -1., 4.)],
    );
    let result = graph.traverse(Vec3::ZERO, clip());
    assert_eq!(result.visible_rooms.len(), 3);
    let r = result.visible_rooms[&PortalRoomId(1)];
    assert!(r.min.abs_diff_eq(Vec2::new(-1., -0.5), 1e-6));
    assert!(r.max.abs_diff_eq(Vec2::new(0.25, 0.5), 1e-6));
    let r = result.visible_rooms[&PortalRoomId(2)];
    assert!(r.min.abs_diff_eq(Vec2::splat(-1. / 6.), 1e-6));
    assert!(r.max.abs_diff_eq(Vec2::new(0.25, 1. / 6.), 1e-6));
    for (x, visible) in [(0., true), (2., true), (2.2, false), (-2., false)] {
        assert_eq!(
            result.is_aabb_visible(PortalRoomId(2), &bounds(Vec3::new(x, 0., -8.), 0.1), clip()),
            visible
        );
    }
    assert!(!result.is_aabb_visible(PortalRoomId(12), &bounds(Vec3::NEG_Z, 0.1), clip()));
}
#[test]
fn cyclic_graph_merges_distinct_paths_without_propagating_gap() {
    let links = [
        door(0, 1, -2., -1., -0.5),
        door(0, 1, -2., 0.5, 1.),
        door(1, 2, -6., -1., 1.),
        PortalLink3d {
            two_way: false,
            ..door(2, 0, -3., -3., 3.)
        },
    ];
    let result = PortalVisibilityGraph::new(&rooms(), &links).traverse(Vec3::ZERO, clip());
    assert_eq!(result.visible_rooms.len(), 2);
    assert!(
        result.visible_rooms[&PortalRoomId(1)]
            .min
            .abs_diff_eq(Vec2::splat(-0.5), 1e-6)
    );
    let mut reversed = links;
    reversed.reverse();
    assert_eq!(
        result,
        PortalVisibilityGraph::new(&rooms(), &reversed).traverse(Vec3::ZERO, clip())
    );
    let mut cycle = links;
    cycle[2] = door(1, 2, -6., 1., 3.);
    assert_eq!(
        PortalVisibilityGraph::new(&rooms(), &cycle)
            .traverse(Vec3::ZERO, clip())
            .visible_rooms
            .len(),
        3
    );
}
#[test]
fn closed_offscreen_and_one_way_links_are_not_traversed() {
    let base = door(0, 1, -2., -1., 1.);
    for link in [
        PortalLink3d {
            open: false,
            ..base
        },
        PortalLink3d {
            two_way: false,
            from: base.to,
            to: base.from,
            ..base
        },
        door(0, 1, 2., -1., 1.),
        door(0, 1, -2., 3., 4.),
    ] {
        let result = PortalVisibilityGraph::new(&rooms(), &[link]).traverse(Vec3::ZERO, clip());
        assert_eq!(result.visible_rooms.len(), 1, "{link:?}");
    }
}
#[test]
fn near_portal_and_outside_fall_back_without_popping() {
    for z in [0., -0.01] {
        let graph = PortalVisibilityGraph::new(&rooms(), &[door(0, 1, z, -1., 1.)]);
        assert_eq!(
            graph.traverse(Vec3::ZERO, clip()).visible_rooms[&PortalRoomId(1)],
            PortalScissorRect::FULL
        );
        let outside = graph.traverse(Vec3::X * 5., clip());
        assert_eq!(outside.visible_rooms.len(), 3);
        assert!(
            outside
                .visible_rooms
                .values()
                .all(|r| *r == PortalScissorRect::FULL)
        );
    }
    let result = PortalVisibilityGraph::new(&rooms(), &[]).traverse(Vec3::NEG_Z * 2., clip());
    assert_eq!(result.visible_rooms.len(), 2);
}
#[test]
fn wall_culls_only_fully_covered_strictly_farther_boxes_without_allocations() {
    let mut depth = SoftwareDepthBuffer::new(65, 37);
    let wall = SoftwareOccluder3d::quad_occluder(Vec2::ONE);
    let vp = clip();
    let model = Mat4::from_translation(Vec3::NEG_Z * 2.);
    let ptr = depth.depths().as_ptr();
    let behind = bounds(Vec3::NEG_Z * 4., 0.2);
    let allocations = super::mesh2d::DECODE_ALLOCATIONS.with(|n| {
        n.set(Some(0));
        for _ in 0..5 {
            depth.clear();
            assert!(!depth.is_aabb_occluded(&behind, vp));
            depth.rasterize(&wall, vp * model);
            assert!(depth.is_aabb_occluded(&behind, vp));
        }
        n.take().unwrap()
    });
    assert_eq!(allocations, 0);
    assert_eq!(ptr, depth.depths().as_ptr());
    for p in [
        Vec3::NEG_Z,
        Vec3::NEG_Z * 2.,
        Vec3::new(2.7, 0., -4.),
        Vec3::new(0., 1.99, -4.),
        Vec3::ZERO,
        Vec3::Z,
    ] {
        assert!(!depth.is_aabb_occluded(&bounds(p, 0.2), vp), "{p:?}");
    }
}
#[test]
fn clipped_triangles_sidedness_and_near_plane_never_hide_foreground() {
    let mut depth = SoftwareDepthBuffer::default();
    let vp = clip();
    let mut wall = SoftwareOccluder3d::quad_occluder(Vec2::ONE);
    wall.double_sided = false;
    let reverse =
        vp * Mat4::from_translation(Vec3::NEG_Z) * Mat4::from_scale(Vec3::new(-1., 1., 1.));
    depth.rasterize(&wall, reverse);
    assert!(depth.depths().iter().all(|&z| z == 0.));
    wall.double_sided = true;
    depth.rasterize(&wall, reverse);
    assert!(depth.is_aabb_occluded(&bounds(Vec3::NEG_Z * 4., 0.1), vp));
    depth.clear();
    wall.vertices = [
        Vec3::new(-0.2, -0.2, -0.5),
        Vec3::new(0.2, -0.2, -0.5),
        Vec3::new(0., 0.1, -0.05),
    ]
    .into();
    wall.indices = [[0, 1, 2], [0, 2, 99]].into();
    depth.rasterize(&wall, vp);
    assert!(depth.depths().iter().any(|&z| z > 0.));
    for z in [0., -0.05, -0.1, -0.15, -0.25] {
        assert!(!depth.is_aabb_occluded(&bounds(Vec3::Z * z, 0.05), vp));
    }
    assert!(!depth.is_aabb_occluded(&bounds(Vec3::new(1.5, 0., -2.), 0.05), vp));
    depth.clear();
    depth.rasterize(
        &SoftwareOccluder3d::box_occluder(Vec3::splat(0.5)),
        vp * Mat4::from_translation(Vec3::NEG_Z * 2.),
    );
    assert!(depth.is_aabb_occluded(&bounds(Vec3::NEG_Z * 4., 0.1), vp));
}

#[cfg(feature = "runtime")]
#[test]
fn registration_is_optional_idempotent_and_outside_builtin_catalog() {
    let builtin = builtin_render_data_schemas().unwrap();
    let mut app = nara_app::App::new();
    assert!(register_visibility_schemas(&mut app).is_err());
    app.add_plugin(nara_reflect::ComponentRegistryPlugin)
        .unwrap();
    register_visibility_schemas(&mut app).unwrap();
    register_visibility_schemas(&mut app).unwrap();
    assert_eq!(builtin_render_data_schemas().unwrap(), builtin);
    for schema in [
        PortalRoomId::type_schema().unwrap(),
        PortalRoom3d::type_schema().unwrap(),
        PortalLink3d::type_schema().unwrap(),
    ] {
        assert!(!builtin.contains(&schema));
    }
}

#[test]
fn angled_portal_is_polygon_clipped_before_taking_bounds() {
    let parent = door(0, 1, -2., 1., 2.);
    let mut diamond = door(1, 2, -6., -1., 1.);
    diamond.corners =
        [(-4.5, 0.), (0., -4.5), (4.5, 0.), (0., 4.5)].map(|(x, y)| Vec3::new(x, y, -6.));
    let graph = PortalVisibilityGraph::new(&rooms(), &[parent, diamond]);
    let result = graph.traverse(Vec3::ZERO, clip());
    let scissor = result.visible_rooms[&PortalRoomId(2)];
    assert!(scissor.min.abs_diff_eq(Vec2::new(0.5, -0.25), 1e-6));
    assert!(scissor.max.abs_diff_eq(Vec2::new(0.75, 0.25), 1e-6));
}

#[test]
fn traversal_exhaustion_fails_open_instead_of_losing_the_last_room() {
    let rooms: Vec<_> = (0..80)
        .map(|id| PortalRoom3d {
            id: PortalRoomId(id),
            bounds: bounds(Vec3::NEG_Z * id as f32, 0.25),
        })
        .collect();
    let links: Vec<_> = (0..79)
        .map(|id| door(id, id + 1, -0.5 - id as f32, -1., 1.))
        .collect();
    let result = PortalVisibilityGraph::new(&rooms, &links).traverse(Vec3::ZERO, clip());
    assert_eq!(result.visible_rooms.len(), 80);
    assert_eq!(
        result.visible_rooms[&PortalRoomId(79)],
        PortalScissorRect::FULL
    );
}

#[test]
fn subpixel_holes_and_clipped_folded_quads_cannot_claim_full_coverage() {
    let mut depth = SoftwareDepthBuffer::new(64, 64);
    let mut wall = SoftwareOccluder3d::quad_occluder(Vec2::new(0.49, 1.));
    for x in [-0.5, 0.5] {
        depth.rasterize(&wall, Mat4::from_translation(Vec3::new(x, 0., 0.8)));
    }
    assert!(!depth.is_aabb_occluded(&bounds(Vec3::Z * 0.1, 0.05), Mat4::IDENTITY));
    assert!(depth.is_aabb_occluded(&bounds(Vec3::new(0.5, 0., 0.1), 0.05), Mat4::IDENTITY));
    depth.clear();
    // The diagonal crosses the viewport at z=0.5, below the clipped perimeter.
    wall.vertices = [
        Vec3::new(-2., -2., 0.1),
        Vec3::new(2., -2., 0.9),
        Vec3::new(2., 2., 0.9),
        Vec3::new(-2., 2., 0.9),
    ]
    .into();
    depth.rasterize(&wall, Mat4::IDENTITY);
    assert!(!depth.is_aabb_occluded(&bounds(Vec3::Z * 0.55, 0.05), Mat4::IDENTITY));
}

#[test]
fn malformed_open_links_inherit_parent_but_closed_links_stay_closed() {
    let parent = door(0, 1, -2., 0., 1.);
    for mut link in [door(1, 2, -6., 0., 0.), door(1, 2, -6., f32::NAN, 0.)] {
        assert_eq!(
            PortalVisibilityGraph::try_new(&rooms(), &[parent, link]).unwrap_err(),
            InvalidPortal(1)
        );
        let result =
            PortalVisibilityGraph::new(&rooms(), &[parent, link]).traverse(Vec3::ZERO, clip());
        assert_eq!(
            result.visible_rooms[&link.to],
            result.visible_rooms[&link.from]
        );
        link.open = false;
        let result =
            PortalVisibilityGraph::new(&rooms(), &[parent, link]).traverse(Vec3::ZERO, clip());
        assert!(!result.visible_rooms.contains_key(&link.to));
    }
}
#[test]
fn off_axis_near_slab_preserves_adjacent_sightlines() {
    let mut link = door(0, 1, -0.05, 0.01, 0.03);
    for p in &mut link.corners {
        p.y *= 0.02;
    }
    for z in [-0.05, -0.1, -0.2, 0.05] {
        link.corners[1].z = z;
        link.corners[2].z = z;
        let result = PortalVisibilityGraph::try_new(&rooms(), &[link])
            .unwrap()
            .traverse(Vec3::ZERO, clip());
        assert_eq!(result.visible_rooms[&link.to], PortalScissorRect::FULL);
        assert!(result.is_aabb_visible(link.to, &bounds(Vec3::new(0.8, 0., -2.), 0.01), clip()));
    }
}
#[test]
fn orthographic_near_rectangle_can_see_disconnected_rooms() {
    let rooms = [-0.25, 0.75].map(|x| PortalRoom3d {
        id: PortalRoomId(u32::from(x > 0.)),
        bounds: bounds(Vec3::X * x, 0.5),
    });
    let result = PortalVisibilityGraph::new(&rooms, &[]).traverse(Vec3::ZERO, Mat4::IDENTITY);
    for room in rooms {
        assert!(result.is_aabb_visible(room.id, &room.bounds, Mat4::IDENTITY));
    }
}
#[test]
fn active_portals_and_software_depth_reuse_capture_and_traversal_storage() {
    use nara_ecs::World;
    use nara_scene::spatial::{Frustum, GlobalTransform3d, Transform3d};
    let mut world = World::new();
    world.insert_resource(PortalVisibilityConfig);
    world.insert_resource(SoftwareOccluderConfig::default());
    for room in rooms() {
        world.spawn(room);
    }
    world.spawn(door(0, 1, -2., -1., 1.));
    world.spawn((
        SoftwareOccluder3d::quad_occluder(Vec2::ONE),
        PortalRoomId(1),
        GlobalTransform3d::from_transform(Transform3d::from_xyz(0., 0., -3.)),
    ));
    let hidden = world.spawn(PortalRoomId(2)).id();
    let behind = world.spawn(PortalRoomId(1)).id();
    let view = MeshletView {
        clip: clip(),
        eye: Vec3::ZERO,
        frustum: Frustum::from_clip_matrix(clip()).unwrap(),
        viewport: [128., 128.],
        min_pixels: 0.,
    };
    let mut scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    let mut frame = || {
        scene.capture(&world);
        let cull = scene.prepare(view, &mut scratch, |_, _| true).unwrap();
        assert!(!cull.is_visible(hidden, &bounds(Vec3::new(1., 0., -8.), 0.1)));
        assert!(!cull.is_visible(behind, &bounds(Vec3::NEG_Z * 4., 0.1)));
        assert!(cull.is_visible(behind, &bounds(Vec3::NEG_Z * 2.5, 0.1)));
    };
    frame();
    let count = super::mesh2d::DECODE_ALLOCATIONS.with(|n| {
        n.set(Some(0));
        for _ in 0..10 {
            frame();
        }
        n.take().unwrap()
    });
    assert_eq!(count, 0);
}
