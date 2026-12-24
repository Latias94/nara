#![cfg(feature = "3d")]
use nara_asset::{
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{MeshAsset, MeshAttributes},
};
use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World, bevy_ecs::system::SystemState};
use nara_picking::{Pickable3d, RayPick3d, RayPickQuery3d};
use nara_render_data::{Mesh3d, RenderLayers, Sprite3dPickQuad, Sprite3dPickSnapshot};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};
use std::sync::Arc;
fn quad(entity: Entity) -> Sprite3dPickQuad {
    Sprite3dPickQuad {
        entity,
        render_layers: RenderLayers::layer(3),
        center: Vec3::ZERO,
        right_half: Vec3::X,
        up_half: Vec3::Y,
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        alpha_cutoff: 0.5,
        double_sided: true,
        sharp_bilinear: true,
        outline_alpha: 0.0,
        outline_width_texels: 0.0,
        sort_key: 0.0,
        image: Some(Arc::new(
            ImageAsset::new(
                ImageExtent::new(2, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![255, 255, 255, 255, 255, 255, 255, 0],
            )
            .unwrap(),
        )),
    }
}
fn cast(
    world: &mut World,
    quad: Sprite3dPickQuad,
    x: f32,
    limit: f32,
    layers: RenderLayers,
) -> Option<Entity> {
    let mut snapshot = Sprite3dPickSnapshot::default();
    snapshot.set_fallback_quads(vec![quad]);
    world.insert_resource(snapshot);
    let ray = Ray3d::new(Vec3::new(x, 0., 2.), Vec3::NEG_Z).unwrap();
    SystemState::<RayPickQuery3d>::new(world)
        .get(world)
        .unwrap()
        .cast_on_layers(
            ray,
            RayPick3d {
                max_distance: limit,
                ..Default::default()
            },
            layers,
        )
        .map(|hit| hit.entity)
}
#[test]
fn alpha_and_flip_follow_atlas_texels() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let mut q = quad(entity);
    for flip in [false, true] {
        q.flip_x = flip;
        let x = if flip { 0.5 } else { -0.5 };
        assert_eq!(
            cast(&mut world, q.clone(), x, 2., RenderLayers::ALL),
            Some(entity)
        );
        assert_eq!(cast(&mut world, q.clone(), -x, 2., RenderLayers::ALL), None);
    }
}
#[test]
fn layers_range_and_dead_entities_filter_hits() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let q = quad(entity);
    assert_eq!(
        cast(&mut world, q.clone(), -0.5, 3., RenderLayers::DEFAULT),
        None
    );
    assert_eq!(
        cast(&mut world, q.clone(), -0.5, 1.99, RenderLayers::ALL),
        None
    );
    world.despawn(entity);
    assert_eq!(cast(&mut world, q, -0.5, 3., RenderLayers::ALL), None);
}
#[test]
fn sprites_compete_with_meshes_by_distance_then_entity() {
    let mut world = World::new();
    register_spatial(&mut world);
    let sprite = world.spawn_empty().id();
    let mesh = MeshAsset::new(
        vec![
            Vec3::new(-2., -2., 0.),
            Vec3::new(2., -2., 0.),
            Vec3::new(0., 2., 0.),
        ],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let mesh = world
        .spawn((
            Mesh3d::from_mesh(Arc::new(mesh)),
            Transform::IDENTITY,
            Pickable3d::Triangles,
        ))
        .id();
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    for (z, expected) in [(0.25, sprite), (-0.25, mesh), (0., mesh.min(sprite))] {
        let mut q = quad(sprite);
        q.center.z = z;
        assert_eq!(
            cast(&mut world, q.clone(), -0.5, 3., RenderLayers::ALL),
            Some(expected)
        );
        assert_eq!(cast(&mut world, q, 0.5, 3., RenderLayers::ALL), Some(mesh));
    }
}
