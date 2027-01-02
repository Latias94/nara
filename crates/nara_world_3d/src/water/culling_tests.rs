use nara_core::{Affine3A, Color};
use nara_render_3d::CameraProjection;
use nara_render_core::{RenderViewId, ViewLoadOp, ViewportRect};

use super::*;

#[test]
fn directed_water_exclusions_move_only_in_render_capture() {
    use nara_render_data::CameraPresentationPoses;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn((
        Water3d::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let volume = world
        .spawn((
            crate::WaterExclusion3d::default(),
            GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut poses = CameraPresentationPoses::default();
    poses.insert_pose(volume, Affine3A::from_translation(Vec3::X * 20.0));
    world.insert_resource(poses);
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    let mut feature = WaterFeature3d::default();
    for expected in [20.0, 100.0] {
        feature.extract(&world, &[&frame]);
        assert_eq!(feature.exclusions.active.len(), 1);
        assert_eq!(feature.exclusions.active[0].2.translation.x, -expected);
        let mut canonical = Exclusions::default();
        let mut query = world.query::<ExclusionQuery>();
        canonical.capture_all(query.iter(&world), None);
        assert_eq!(canonical.active[0].2.translation.x, -100.0);
        assert_eq!(
            world
                .get::<GlobalTransform>(volume)
                .unwrap()
                .translation()
                .x,
            100.0
        );
        world
            .resource_mut::<CameraPresentationPoses>()
            .clear_poses();
    }
}

#[test]
fn finite_water_culling_includes_wave_displacement_and_keeps_infinite_oceans() {
    let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
    let view = ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 40.0,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap()
        .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let frustum = SurfaceFrustum::new(&view).unwrap();
    let transform = Affine3A::from_translation(Vec3::new(2.2, 0.0, -5.0));
    let mut surface = Surface {
        origin_exempt: false,
        entity: Entity::PLACEHOLDER,
        component: Water3d {
            size: Vec2::splat(2.0),
            wave_amplitude: 0.0,
            ..Default::default()
        },
        world_from_local: transform,
        local_from_world: transform.inverse(),
    };
    let environment = EnvironmentSnapshot3d::default();
    assert!(!water_visible(&frustum, &surface, environment, 0));
    surface.component.wave_amplitude = 1.0;
    assert!(water_visible(&frustum, &surface, environment, 0));
    surface.world_from_local = Affine3A::from_translation(Vec3::X * 1_000.0);
    assert!(!water_visible(&frustum, &surface, environment, 0));
    surface.component.infinite_ocean = true;
    assert!(water_visible(&frustum, &surface, environment, 0));

    use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldWind3d};
    surface.component.infinite_ocean = false;
    surface.component.wave_amplitude = 0.0;
    surface.component.wave_model =
        crate::WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default());
    surface.world_from_local = transform;
    let wind = WorldWind3d {
        speed: 8.0,
        ..Default::default()
    };
    let mut world = World::new();
    world.spawn(wind);
    world.insert_resource(WindPhase3d::at_time(&wind, 3.0));
    assert!(water_visible(
        &frustum,
        &surface,
        EnvironmentSnapshot3d::capture(&world),
        0
    ));
    world.insert_resource(EnvironmentHistory3d::new(EnvironmentFrame3d {
        wind: WorldWind3d { speed: 0.0, ..wind },
        ..Default::default()
    }));
    assert!(!water_visible(
        &frustum,
        &surface,
        EnvironmentSnapshot3d::capture(&world),
        0
    ));
}

#[test]
fn late_river_is_extracted_and_keeps_its_own_surface_kind() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    let mapping = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 24.0,
        near: 0.1,
        far: 50.0,
    }
    .view_mapping(
        Mat4::from_translation(Vec3::Y * 15.0)
            * Mat4::from_rotation_x(-std::f32::consts::FRAC_PI_2),
        viewport,
    )
    .unwrap();
    let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
    let entity = world
        .spawn((
            Water3d::default(),
            nara_scene::spatial::GlobalTransform::IDENTITY,
            nara_scene::spatial::InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut feature = WaterFeature3d::default();
    feature.extract(&world, &[&frame]);
    assert_eq!(feature.surfaces.len(), 1);
    assert!(feature.river_query.is_none());
    world.entity_mut(entity).insert(River3d::default());
    feature.extract(&world, &[&frame]);
    let entries: Vec<_> = feature.visible[&frame.views()[0].id]
        .surfaces
        .iter()
        .map(|&index| {
            let entry = &feature.surfaces[index];
            (entry.surface.entity, entry.is_river)
        })
        .collect();
    assert_eq!(entries, [(entity, false), (entity, true)]);
    feature.clear_caches();
    assert_eq!(feature.visible[&frame.views()[0].id].surfaces.len(), 2);
    assert!(feature.rivers.contains_key(&entity));
}

#[test]
fn water_uniform_pack_exclusions_prioritizes_nearest_and_tracks_overflow() {
    use nara_scene::spatial::Transform;

    let mut world = World::new();
    for i in 0..MAX_WATER_EXCLUSIONS {
        world.spawn((
            crate::WaterExclusion3d::default(),
            nara_scene::spatial::GlobalTransform::from(Transform::from_xyz(
                200.0 + i as f32 * 4.0,
                0.0,
                0.0,
            )),
            nara_scene::spatial::InheritedVisibility::VISIBLE,
            nara_scene::spatial::Visibility::Visible,
        ));
    }
    // Higher-index volume right at the camera origin should take slot 0 despite spawning last.
    world.spawn((
        crate::WaterExclusion3d::default(),
        nara_scene::spatial::GlobalTransform::from(Transform::from_xyz(2.0, 0.0, 0.0)),
        nara_scene::spatial::InheritedVisibility::VISIBLE,
        nara_scene::spatial::Visibility::Visible,
    ));
    let mut exclusions = Exclusions::default();
    let mut query = world.query::<ExclusionQuery>();
    exclusions.capture_all(query.iter(&world), None);

    let mut uniform: WaterUniform = bytemuck::Zeroable::zeroed();
    let mut scratch = Vec::new();
    let stats = uniform.pack_exclusions(
        &exclusions,
        Vec3::ZERO,
        nara_render_data::RenderLayers::ALL,
        &mut scratch,
    );
    assert_eq!(
        stats,
        WorldBudgetCount3d::new(MAX_WATER_EXCLUSIONS + 1, MAX_WATER_EXCLUSIONS)
    );
    assert_eq!(stats.dropped(), 1);
    assert_eq!(uniform.origin_count[3], MAX_WATER_EXCLUSIONS as f32);
    // Closest exclusion (at x = +2.0) maps camera origin (0,0,0) to local (-2.0, 0, 0).
    assert!((uniform.exclusions[0][0][3] + 2.0).abs() < 1.0e-5);
}
