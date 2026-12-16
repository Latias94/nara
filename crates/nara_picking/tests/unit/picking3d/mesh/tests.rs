use std::sync::Arc;

use nara_asset::model::{
    AlphaMode, Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
    MeshTopology, SubMeshRange,
};
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_core::{Affine3A, Quat, Ray3d, Vec3};
use nara_ecs::{ChildOf, Entity, Schedule, World, bevy_ecs::system::SystemState};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Transform3d, Visibility, propagate_spatial_3d,
    register_spatial_3d,
};

use super::{MeshPicker, Pickable3d, RayPickHit3d};
use nara_render_data::StandardMaterial;
use nara_render_data::{Mesh3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};

use crate::picking3d::{RayPick3d, RayPickQuery3d};

fn triangle(positions: [Vec3; 3]) -> Mesh3d {
    Mesh3d::from_mesh(Arc::new(
        MeshAsset::new(positions.to_vec(), vec![0, 1, 2], MeshAttributes::default()).unwrap(),
    ))
}

fn plane() -> Mesh3d {
    triangle([
        Vec3::new(-1.0, -1.0, 0.0),
        Vec3::new(1.0, -1.0, 0.0),
        Vec3::Y,
    ])
}

fn place(world: &mut World, mesh: &Mesh3d, precision: Pickable3d, depth: f32) -> Entity {
    world
        .spawn((
            mesh.clone(),
            precision,
            Transform3d::from_translation(Vec3::Z * depth),
        ))
        .id()
}

fn propagate(world: &mut World) {
    register_spatial_3d(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial_3d);
    schedule.run(world);
}

fn cast(world: &mut World, ray: Ray3d, max_distance: f32) -> Option<RayPickHit3d> {
    SystemState::<MeshPicker>::new(world)
        .get(world)
        .unwrap()
        .cast(ray, max_distance, None, None)
}

fn forward(origin: Vec3) -> Ray3d {
    Ray3d::new(origin, Vec3::Z).unwrap()
}

#[test]
fn requires_opt_in_mesh_global_and_propagated_visibility() {
    let mut world = World::new();
    let mesh = plane();
    world.spawn((mesh.clone(), Transform3d::from_translation(Vec3::Z)));
    world.spawn(Pickable3d::Bounds);
    let hidden_parent = world
        .spawn((Transform3d::IDENTITY, Visibility::Hidden))
        .id();
    let hidden = place(&mut world, &mesh, Pickable3d::Triangles, 2.0);
    world.entity_mut(hidden).insert(ChildOf(hidden_parent));
    let without_global = place(&mut world, &mesh, Pickable3d::Triangles, 3.0);
    let without_visibility = place(&mut world, &mesh, Pickable3d::Triangles, 4.0);
    let visible = place(&mut world, &mesh, Pickable3d::Triangles, 5.0);
    propagate(&mut world);
    world
        .entity_mut(without_global)
        .remove::<GlobalTransform3d>();
    world
        .entity_mut(without_visibility)
        .remove::<InheritedVisibility>();

    let hit = cast(&mut world, forward(Vec3::ZERO), 10.0).unwrap();
    assert_eq!(hit.entity, visible);
    assert_eq!(hit.distance, 5.0);
}

#[test]
fn world_ray_picks_the_visible_multimesh_instances_in_host_space() {
    let mut world = World::new();
    let mesh = allocate_anonymous_handle().unwrap();
    let mut assets = Assets::default();
    assets.insert(mesh, plane().0.inline_asset().unwrap().as_ref().clone());
    world.insert_resource(assets);
    let instances = MultiMesh3dInstances::new([3.0, 5.0, 1.0].map(|z| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(1.0, 0.0, z)),
        ..Default::default()
    }))
    .unwrap();
    let mut multi = MultiMesh3d::new(mesh, instances);
    multi.visible_count = Some(2);
    let host = world
        .spawn((
            multi,
            Transform3d::from_xyz(3.0, 4.0, 2.0)
                .with_rotation(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2))
                .with_scale(Vec3::new(2.0, 1.0, 1.0)),
            Pickable3d::Triangles,
        ))
        .id();
    propagate(&mut world);

    let mut picker = SystemState::<RayPickQuery3d>::new(&mut world);
    let ray = forward(Vec3::new(3.0, 6.0, 0.0));
    let hit = picker
        .get(&world)
        .unwrap()
        .cast(ray, RayPick3d::default())
        .unwrap();
    assert_eq!(hit.entity, host);
    assert_eq!(hit.point, Vec3::new(3.0, 6.0, 5.0));
    assert_eq!(hit.distance, 5.0);
    assert_eq!(hit.normal, Vec3::NEG_Z);

    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = Some(0);
    assert!(
        picker
            .get(&world)
            .unwrap()
            .cast(ray, RayPick3d::default())
            .is_none()
    );
}

#[test]
fn closest_then_entity_order_is_independent_of_archetype_order() {
    let mut world = World::new();
    let mesh = plane();
    place(&mut world, &mesh, Pickable3d::Triangles, 8.0);
    let first = place(&mut world, &mesh, Pickable3d::Triangles, 2.0);
    let second = place(&mut world, &mesh, Pickable3d::Triangles, 2.0);
    let expected = first.min(second);
    propagate(&mut world);
    let ray = forward(Vec3::ZERO);
    let mut picker = SystemState::<MeshPicker>::new(&mut world);

    assert_eq!(
        picker
            .get(&world)
            .unwrap()
            .cast(ray, 10.0, None, None)
            .unwrap()
            .entity,
        expected
    );
    world.entity_mut(expected).insert(Visibility::Visible);
    let hit = picker
        .get(&world)
        .unwrap()
        .cast(ray, 10.0, None, None)
        .unwrap();
    assert_eq!(hit.entity, expected);
    assert_eq!(hit.distance, 2.0);
}

#[test]
fn triangle_preserves_world_distance_and_face_forward_normal_through_shear() {
    let mut world = World::new();
    let points = [
        Vec3::ZERO,
        Vec3::new(2.0, 0.0, 1.0),
        Vec3::new(0.0, 2.0, 0.5),
    ];
    let parent = world
        .spawn(Transform3d {
            translation: Vec3::new(-5.0, 3.0, 7.0),
            rotation: Quat::from_rotation_y(0.67),
            scale: Vec3::new(-2.0, 3.0, 0.5),
        })
        .id();
    let entity = world
        .spawn((
            triangle(points),
            Pickable3d::Triangles,
            Transform3d {
                translation: Vec3::new(1.0, 2.0, -3.0),
                rotation: Quat::from_rotation_z(0.48),
                scale: Vec3::new(1.0, 0.7, 2.0),
            },
            ChildOf(parent),
        ))
        .id();
    propagate(&mut world);
    let transform = world.get::<GlobalTransform3d>(entity).unwrap().affine();
    let [first, second, third] = points.map(|point| transform.transform_point3(point));
    let point = first + (second - first) * 0.2 + (third - first) * 0.3;
    let normal = (second - first).cross(third - first).normalize();

    for normal in [normal, -normal] {
        let ray = Ray3d::new(point + normal * 6.0, -normal * 12.0).unwrap();
        assert!(cast(&mut world, ray, 5.5).is_none());
        let hit = cast(&mut world, ray, 6.5).unwrap();
        assert_eq!(hit.entity, entity);
        assert!((hit.distance - 6.0).abs() < 1e-5);
        assert!(hit.point.abs_diff_eq(point, 1e-5));
        assert!(hit.normal.abs_diff_eq(normal, 1e-5));
    }
}

#[test]
fn bounds_are_local_and_pick_the_exit_from_inside() {
    let mut world = World::new();
    let entity = world
        .spawn((
            triangle([Vec3::NEG_ONE, Vec3::ONE, Vec3::new(1.0, -1.0, 1.0)]),
            Pickable3d::default(),
            Transform3d {
                rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
                ..Transform3d::IDENTITY
            },
        ))
        .id();
    propagate(&mut world);

    assert!(cast(&mut world, forward(Vec3::new(1.25, 1.25, -4.0)), 10.0).is_none());
    let outside = forward(Vec3::new(0.0, 0.0, -4.0));
    assert!(cast(&mut world, outside, 3.0_f32.next_down()).is_none());
    let hit = cast(&mut world, outside, 3.0).unwrap();
    assert_eq!(hit.entity, entity);
    assert_eq!(hit.distance, 3.0);
    assert_eq!(hit.point, Vec3::NEG_Z);
    assert_eq!(hit.normal, Vec3::NEG_Z);

    let inside = forward(Vec3::ZERO);
    assert!(cast(&mut world, inside, 0.99).is_none());
    let hit = cast(&mut world, inside, 1.0).unwrap();
    assert_eq!(hit.distance, 1.0);
    assert_eq!(hit.point, Vec3::Z);
    assert_eq!(hit.normal, Vec3::Z);
}

#[test]
fn triangles_are_not_an_aabb_fallback_for_empty_space_or_lines() {
    let mut world = World::new();
    let triangle = place(&mut world, &plane(), Pickable3d::Triangles, 2.0);
    let line = Mesh3d::from_mesh(Arc::new(
        MeshAsset::from_streams(
            vec![Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, 1.0, 0.0)],
            Indices::U16(vec![0, 1]),
            MeshAttributes::default(),
            MeshTopology::LineList,
            Vec::new(),
        )
        .unwrap(),
    ));
    let line = place(&mut world, &line, Pickable3d::Triangles, 1.0);
    propagate(&mut world);

    let ray = forward(Vec3::new(0.75, 0.75, 0.0));
    assert!(cast(&mut world, ray, 10.0).is_none());
    world.entity_mut(triangle).insert(Pickable3d::Bounds);
    assert_eq!(cast(&mut world, ray, 10.0).unwrap().entity, triangle);
    world.entity_mut(line).insert(Pickable3d::Bounds);
    assert_eq!(cast(&mut world, ray, 10.0).unwrap().entity, line);
}

#[test]
fn triangles_skip_undrawn_indices_and_degeneracy_without_requiring_a_box_exit() {
    let mut world = World::new();
    let mut positions: Vec<_> = [1.0, 3.0]
        .into_iter()
        .flat_map(|depth| {
            [
                Vec3::new(-1.0, -1.0, depth),
                Vec3::new(1.0, -1.0, depth),
                Vec3::new(0.0, 1.0, depth),
            ]
        })
        .collect();
    positions.extend([Vec3::NEG_Z, Vec3::Z * 10.0]);
    let mesh = Mesh3d::from_mesh(Arc::new(
        MeshAsset::from_streams(
            positions,
            Indices::U16(vec![0, 1, 2, 3, 3, 3, 3, 4, 5]),
            MeshAttributes::default(),
            MeshTopology::TriangleList,
            vec![SubMeshRange {
                first_index: 3,
                index_count: 6,
            }],
        )
        .unwrap(),
    ));
    let entity = place(&mut world, &mesh, Pickable3d::Triangles, 0.0);

    let hit = cast(&mut world, forward(Vec3::ZERO), 3.0).unwrap();
    assert_eq!(hit.entity, entity);
    assert_eq!(hit.distance, 3.0);
    assert_eq!(hit.normal, Vec3::NEG_Z);
}

#[test]
fn triangle_edges_and_vertices_are_inclusive() {
    let mut world = World::new();
    let mesh = triangle([Vec3::Z, Vec3::new(5.0, 0.0, 1.0), Vec3::new(0.0, 5.0, 1.0)]);
    let entity = place(&mut world, &mesh, Pickable3d::Triangles, 0.0);

    for origin in [Vec3::new(4.0, 1.0, 0.0), Vec3::new(5.0, 0.0, 0.0)] {
        let hit = cast(&mut world, forward(origin), 1.0).unwrap();
        assert_eq!(hit.entity, entity);
        assert_eq!(hit.point, origin + Vec3::Z);
    }
}

#[test]
fn rejects_nonfinite_limits_and_invalid_models_without_losing_small_finite_models() {
    let mut world = World::new();
    let mesh = plane();
    for (scale, depth) in [
        (Vec3::new(1.0, 0.0, 1.0), 1.0),
        (Vec3::splat(f32::INFINITY), 2.0),
    ] {
        world.spawn((
            mesh.clone(),
            Pickable3d::Bounds,
            Transform3d {
                translation: Vec3::Z * depth,
                scale,
                ..Transform3d::IDENTITY
            },
        ));
    }
    let tiny = world
        .spawn((
            mesh,
            Pickable3d::Triangles,
            Transform3d {
                translation: Vec3::Z * 3.0,
                scale: Vec3::splat(1e-20),
                ..Transform3d::IDENTITY
            },
        ))
        .id();
    propagate(&mut world);

    let ray = forward(Vec3::ZERO);
    for invalid in [f32::INFINITY, f32::NAN, -1.0] {
        assert!(cast(&mut world, ray, invalid).is_none());
    }
    let hit = cast(&mut world, ray, 4.0).unwrap();
    assert_eq!(hit.entity, tiny);
    assert_eq!(hit.distance, 3.0);
    assert_eq!(hit.normal, Vec3::NEG_Z);
}

#[test]
fn panel_occlusion_skips_blended_masked_hidden_and_uncovered_geometry() {
    let mut world = World::new();
    let cube = Mesh3d::from_mesh(test_cuboid(Vec3::splat(2.0)));
    world.spawn((cube.clone(), Transform3d::from_translation(Vec3::NEG_Z)));
    let bounds = place(&mut world, &plane(), Pickable3d::Bounds, 1.0);
    for alpha_mode in [
        AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        AlphaMode::Mask { cutoff: 0.5 },
    ] {
        world.spawn((
            cube.clone(),
            Transform3d::from_translation(Vec3::Z),
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    alpha_mode,
                    ..Default::default()
                })
                .unwrap(),
            )),
        ));
    }
    let hidden = world
        .spawn((Transform3d::IDENTITY, Visibility::Hidden))
        .id();
    world.spawn((
        cube,
        Transform3d::from_translation(Vec3::Z * 1.5),
        ChildOf(hidden),
    ));
    propagate(&mut world);

    // The marked triangle's AABB covers this pixel, but the triangle itself misses.
    let ray = Ray3d::new(Vec3::new(0.75, 0.75, 3.0), Vec3::NEG_Z).unwrap();
    let mut state = SystemState::<MeshPicker>::new(&mut world);
    let picker = state.get(&world).unwrap();
    assert_eq!(picker.cast(ray, 4.0, None, None).unwrap().entity, bounds);
    assert_eq!(
        picker.occluder_distance(ray, 4.0, RenderLayers::DEFAULT, None),
        Some(3.0)
    );
}

#[test]
fn opaque_triangle_backfaces_follow_the_material_even_on_a_reflected_mesh() {
    let mut world = World::new();
    let entity = world
        .spawn((
            plane(),
            Pickable3d::Triangles,
            Transform3d {
                translation: Vec3::Z,
                scale: Vec3::new(-1.0, 1.0, 1.0),
                ..Transform3d::IDENTITY
            },
        ))
        .id();
    propagate(&mut world);
    let mut state = SystemState::<MeshPicker>::new(&mut world);
    let ray = forward(Vec3::ZERO);
    let picker = state.get(&world).unwrap();
    assert_eq!(picker.cast(ray, 1.0, None, None).unwrap().entity, entity);
    assert_eq!(
        picker.occluder_distance(ray, 1.0, RenderLayers::DEFAULT, None),
        None
    );
    let front = Ray3d::new(Vec3::Z * 2.0, Vec3::NEG_Z).unwrap();
    assert_eq!(
        picker.occluder_distance(front, 1.0, RenderLayers::DEFAULT, None),
        Some(1.0)
    );

    world
        .entity_mut(entity)
        .insert(StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                double_sided: true,
                ..Default::default()
            })
            .unwrap(),
        )));
    assert_eq!(
        state
            .get(&world)
            .unwrap()
            .occluder_distance(ray, 1.0, RenderLayers::DEFAULT, None),
        Some(1.0)
    );
}

#[test]
fn sorted_bounds_keep_equal_reported_hit_distances_at_the_inclusive_limit() {
    let mut world = World::new();
    let mesh = plane();
    let first = place(&mut world, &mesh, Pickable3d::Triangles, 0.25);
    let second = place(&mut world, &mesh, Pickable3d::Triangles, 0.25);
    let expected = first.min(second);
    world
        .entity_mut(expected)
        .insert(Transform3d::from_translation(Vec3::Z * 0.5));
    propagate(&mut world);

    // Both exact entries round to the same f32 as the limit. Entity order resolves the tie.
    let limit = 16_777_216.0;
    let hit = cast(&mut world, forward(Vec3::NEG_Z * limit), limit).unwrap();
    assert_eq!((hit.entity, hit.distance), (expected, limit));
}

/// A consistently outward-facing triangle-list cube for mesh picking.
pub(in crate::picking3d) fn test_cuboid(size: Vec3) -> Arc<MeshAsset> {
    let positions = [
        Vec3::new(-1.0, -1.0, -1.0),
        Vec3::new(1.0, -1.0, -1.0),
        Vec3::new(1.0, 1.0, -1.0),
        Vec3::new(-1.0, 1.0, -1.0),
        Vec3::new(-1.0, -1.0, 1.0),
        Vec3::new(1.0, -1.0, 1.0),
        Vec3::new(1.0, 1.0, 1.0),
        Vec3::new(-1.0, 1.0, 1.0),
    ]
    .map(|position| position * size * 0.5)
    .to_vec();
    let indices = vec![
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 4, 7, 0, 7, 3, 1, 2, 6, 1, 6, 5, 0, 1, 5, 0, 5, 4,
        3, 7, 6, 3, 6, 2,
    ];
    Arc::new(MeshAsset::new(positions, indices, MeshAttributes::default()).unwrap())
}
#[test]
fn bvh_matches_draw_order_for_sheared_reflected_and_inside_rays() {
    use super::{Surface, cast_mesh};
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    for z in [-1., 1.] {
        for x in -16..16 {
            for y in -16..16 {
                let start = positions.len() as u32;
                let corner = Vec3::new(x as f32, y as f32, z);
                positions.extend([
                    corner,
                    corner + Vec3::X,
                    corner + Vec3::Y,
                    corner + Vec3::X + Vec3::Y,
                ]);
                indices.extend([start, start + 1, start + 2, start + 1, start + 3, start + 2]);
            }
        }
    }
    let count = indices.len() as u32;
    let mesh = MeshAsset::from_streams(
        positions,
        Indices::U32(indices),
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        vec![SubMeshRange {
            first_index: 6,
            index_count: count - 6,
        }],
    )
    .unwrap();
    let mut shear = Affine3A::from_scale(Vec3::new(-1.5, 2., 0.75));
    shear.matrix3.y_axis.x = 0.5;
    shear.matrix3.z_axis.y = -0.25;
    let mut hits = 0;
    for transform in [Affine3A::IDENTITY, shear] {
        for double_sided in [false, true] {
            for z in [-4., 0., 4.] {
                for x in [-15.75, -1., 0., 0.25, 13.5, 15.999] {
                    let origin = transform.transform_point3(Vec3::new(x, x, z));
                    let direction = if z > 0. { Vec3::NEG_Z } else { Vec3::Z };
                    let ray = Ray3d::new(origin, transform.transform_vector3(direction)).unwrap();
                    let surface = Surface::Triangles { double_sided };
                    let bits = |h: RayPickHit3d| {
                        (
                            h.distance.to_bits(),
                            h.point.to_array().map(f32::to_bits),
                            h.normal.to_array().map(f32::to_bits),
                        )
                    };
                    let fast = cast_mesh::<true>(
                        Entity::PLACEHOLDER,
                        &mesh,
                        surface,
                        transform,
                        ray,
                        origin,
                        16.,
                    );
                    let brute = cast_mesh::<false>(
                        Entity::PLACEHOLDER,
                        &mesh,
                        surface,
                        transform,
                        ray,
                        origin,
                        16.,
                    );
                    assert_eq!(fast.map(bits), brute.map(bits));
                    hits += usize::from(fast.is_some());
                }
            }
        }
    }
    assert!(hits > 24);
}

#[test]
fn bvh_equal_distance_prefers_the_earlier_triangle_even_in_the_far_child() {
    use super::{Surface, cast_mesh};
    // The tilted triangles occupy the nearer slab, but intersect the ray at the
    // same point as the first (horizontal) triangle.
    let vertices = vec![
        Vec3::new(-1., -1., 0.),
        Vec3::new(4., -1., 0.),
        Vec3::new(-1., 2., 0.),
        Vec3::new(-4., -1., -4.),
        Vec3::new(1., -1., 1.),
        Vec3::new(1., 2., 1.),
    ];
    let indices = (0..64)
        .flat_map(|i| if i % 2 == 0 { [0, 1, 2] } else { [3, 4, 5] })
        .collect();
    let mesh = MeshAsset::from_streams(
        vertices,
        Indices::U16(indices),
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap();
    let ray = Ray3d::new(Vec3::Z * 2., Vec3::NEG_Z).unwrap();
    let hit = cast_mesh::<true>(
        Entity::PLACEHOLDER,
        &mesh,
        Surface::Triangles {
            double_sided: false,
        },
        Affine3A::IDENTITY,
        ray,
        ray.origin(),
        2.,
    )
    .unwrap();
    assert_eq!(hit.normal, Vec3::Z);
    assert_eq!(hit.distance, 2.);
}

#[path = "multi.rs"]
mod multi_tests;
