use nara_asset::{
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{MeshAsset, MeshAttributes},
};
use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World, bevy_ecs::system::SystemState};
use nara_picking::{Pickable3d, RayPick3d, RayPickQuery3d};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{Mesh3d, Sprite3dFilterMode, Sprite3dPickQuad, Sprite3dPickSnapshot};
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
        filter_mode: Sprite3dFilterMode::SharpBilinear,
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
        layer_images: Vec::new(),
        depth_map: None,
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

#[test]
fn sheared_card_solves_both_axes() {
    let mut q = quad(Entity::PLACEHOLDER);
    q.image = None;
    q.up_half = Vec3::new(1., 1., 0.);
    let hit = |x| q.intersect_ray(Ray3d::new(Vec3::new(x, 0.75, 2.), Vec3::NEG_Z).unwrap(), 3.);
    assert_eq!(hit(1.5).unwrap().uv, Vec2::new(0.875, 0.125));
    assert!(hit(-0.75).is_none());
}

#[test]
fn bilinear_cutoff_outline_and_atlas_clamp_match_coverage() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let mut q = quad(entity);
    let mut pick = |q: &Sprite3dPickQuad, x| cast(&mut world, q.clone(), x, 3., RenderLayers::ALL);
    q.filter_mode = Sprite3dFilterMode::Linear;
    // At x=0.125 the interpolated alpha is 0.375, while nearest is transparent.
    q.alpha_cutoff = 0.375;
    assert_eq!(pick(&q, 0.125), Some(entity));
    q.alpha_cutoff = 0.376;
    assert_eq!(pick(&q, 0.125), None);
    assert_eq!(pick(&q, 0.5), None);
    q.outline_alpha = 1.;
    q.outline_width_texels = 1.;
    assert_eq!(pick(&q, 0.5), Some(entity));
    q.uv_min.x = 0.5;
    q.alpha_cutoff = 0.1;
    q.outline_width_texels = 0.25;
    assert_eq!(pick(&q, -0.99), None);
}

#[test]
fn equal_depth_prefers_larger_sort_key_then_smaller_entity() {
    let mut world = World::new();
    let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
    ids.sort();
    for (key, expected) in [(1., ids[1]), (0., ids[0]), (-1., ids[0])] {
        let mut top = quad(ids[1]);
        top.sort_key = key;
        let mut snapshot = Sprite3dPickSnapshot::default();
        snapshot.set_fallback_quads(vec![top, quad(ids[0])]);
        world.insert_resource(snapshot);
        let ray = Ray3d::new(Vec3::new(-0.5, 0., 2.), Vec3::NEG_Z).unwrap();
        let mut state = SystemState::<RayPickQuery3d>::new(&mut world);
        let hit = state
            .get(&world)
            .unwrap()
            .cast(ray, RayPick3d::default())
            .unwrap();
        assert_eq!(hit.entity, expected);
    }
}

#[test]
fn excluded_camera_picks_nothing_even_with_live_fallback() {
    use nara_render_frame::{
        PresentedMeshes3d, PresentedRay3d, RenderFrameSourceGeneration, RenderPresentationStamp,
        RenderTarget, RenderViewId, TargetMeshes,
    };
    use nara_window::WindowId;
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let views = [
        RenderViewId::try_acquire().unwrap(),
        RenderViewId::try_acquire().unwrap(),
    ];
    let mut snapshot = Sprite3dPickSnapshot::default();
    snapshot.set_fallback_quads(vec![quad(entity)]);
    snapshot.set_view_quads(views[0], vec![]);
    snapshot.set_view_quads(views[1], vec![quad(entity)]);
    snapshot.retire_view(views[1]);
    assert!(snapshot.quads_for_view(Some(views[1])).is_empty());
    assert_eq!(snapshot.quads_for_view(None)[0].entity, entity);
    snapshot.set_view_quads(views[1], vec![quad(entity)]);
    world.insert_resource(snapshot);
    let presentation = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: Some(1.try_into().unwrap()),
    };
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let table = nara_render_data_3d::PresentedSpriteQuads::default();
    let mut batch = nara_render_data_3d::Sprite3dPickBatch::default();
    batch.push(quad(entity), Vec3::ZERO, Vec3::ZERO);
    let batches = std::collections::HashMap::from([
        (views[0], Default::default()),
        (views[1], std::sync::Arc::new(batch)),
    ]);
    let stale = RenderPresentationStamp {
        submission_id: Some(2.try_into().unwrap()),
        ..presentation
    };
    table.publish(target, stale, batches.clone());
    world.insert_resource(table.clone());
    world.init_resource::<PresentedMeshes3d>();
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(
            presentation,
            [0.; 3],
            views.map(|v| (v, vec![])).into(),
            || true,
        ),
    );
    for (view, expected) in views.into_iter().zip([None, Some(entity)]) {
        let ray = PresentedRay3d {
            view_layers: RenderLayers::layer(3).into(),
            window: WindowId::PRIMARY,
            frame_index: 1,
            presentation,
            target,
            camera: world.spawn_empty().id(),
            view,
            ray: Ray3d::new(Vec3::new(-0.5, 0., 2.), Vec3::NEG_Z).unwrap(),
            raster_position: Vec2::ZERO,
            far_distance: None,
        };
        let mut state = SystemState::<RayPickQuery3d>::new(&mut world);
        let query = state.get(&world).unwrap();
        table.publish(target, stale, batches.clone());
        assert!(
            query
                .cast_presented(ray, RayPick3d::default(), RenderLayers::ALL)
                .is_none()
        );
        assert!(query.occluder_distance(ray, RenderLayers::ALL).is_none());
        assert_eq!(
            query.try_cast_presented(ray, RayPick3d::default(), RenderLayers::ALL),
            Err(nara_picking::PickUnavailable::MissingPresentation)
        );
        assert_eq!(
            query.try_occluder_distance(ray, RenderLayers::ALL),
            Err(nara_picking::PickUnavailable::MissingPresentation)
        );
        table.publish(target, presentation, batches.clone());
        table.retire(target, stale, view);
        assert_eq!(
            query
                .cast_presented(ray, RayPick3d::default(), RenderLayers::ALL)
                .map(|h| h.entity),
            expected
        );
        assert_eq!(
            query.occluder_distance(ray, RenderLayers::ALL),
            expected.map(|_| 2.)
        );
    }
}

#[test]
fn presented_sprite_keeps_split_center_residual_after_large_shift() {
    use nara_render_data_3d::{PresentedSpriteQuads, Sprite3dPickBatch};
    use nara_render_frame::{
        PresentedMeshes3d, PresentedRay3d, RenderFrameSourceGeneration, RenderPresentationStamp,
        RenderTarget, RenderViewId, TargetMeshes,
    };
    use nara_scene::WorldOriginOffset3d;
    use nara_window::WindowId;
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let view = RenderViewId::try_acquire().unwrap();
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let presentation = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: Some(1.try_into().unwrap()),
    };
    let base = 67_108_864.;
    let mut batch = Sprite3dPickBatch::default();
    batch.push(quad(entity), Vec3::Z * base, Vec3::Z);
    let table = PresentedSpriteQuads::default();
    table.publish(target, presentation, [(view, Arc::new(batch))].into());
    world.insert_resource(table);
    world.init_resource::<PresentedMeshes3d>();
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(presentation, [0.; 3], [(view, vec![])].into(), || true),
    );
    world.init_resource::<WorldOriginOffset3d>();
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset[2] = f64::from(base);
    let ray = PresentedRay3d {
        view_layers: RenderLayers::ALL.mask(),
        window: WindowId::PRIMARY,
        frame_index: 1,
        presentation,
        target,
        camera: world.spawn_empty().id(),
        view,
        ray: Ray3d::new(Vec3::new(-0.5, 0., 1.), Vec3::Z).unwrap(),
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    let mut state = SystemState::<RayPickQuery3d>::new(&mut world);
    let hit = state
        .get(&world)
        .unwrap()
        .cast_presented(
            ray,
            RayPick3d {
                max_distance: base,
                ..Default::default()
            },
            RenderLayers::ALL,
        )
        .unwrap();
    assert_eq!(hit.point, ray.ray.origin());
    assert_eq!(hit.distance, base);
}
