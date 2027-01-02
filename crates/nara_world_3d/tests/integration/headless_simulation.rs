use std::{num::NonZeroU32, sync::Arc};

use nara_app::{App, FixedTime, PluginCategory};
use nara_asset::{AssetPlugin, AssetProductRef, AssetServer, Assets};
use nara_core::{Vec2, Vec3};
use nara_physics3d::{
    Collider3d, MassProperties3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d, Velocity3d,
};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_world_3d::{
    Heightfield3dAsset, Terrain3d, Terrain3dSource, TerrainCollider3d, Water3d, WaterFloater3d,
    World3dSimulationPlugin,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Physics3dPlugin,
        World3dSimulationPlugin,
    ))
    .unwrap();
    app
}

#[test]
fn water_floater_drifts_downstream_and_rests_on_ice() {
    use nara_scene::EnvironmentHistory3d;
    use nara_world_3d::{River3d, RiverControlPoint3d};

    let mut app = app();
    let world = app.world_mut().unwrap();
    world.insert_resource(EnvironmentHistory3d::new(super::hydrology::winter()));
    let a = RiverControlPoint3d {
        half_width: 3.0,
        ..Default::default()
    };
    world.spawn(River3d {
        points: vec![
            a,
            RiverControlPoint3d {
                position: Vec3::Z * 40.0,
                ..a
            },
        ],
        ..Default::default()
    });
    let [center, bank] = [0.0, 2.75].map(|x| {
        world
            .spawn((
                Transform::from_xyz(x, 0.25, 8.0),
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.06 },
                MassProperties3d::mass(1.0),
                WaterFloater3d {
                    linear_drag: 2.0,
                    ..WaterFloater3d::default()
                },
            ))
            .id()
    });
    app.step_fixed_batch(FixedTime::DEFAULT_TIMESTEP, NonZeroU32::new(240).unwrap())
        .unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let [center, bank] = [center, bank].map(|id| physics.body_pose(id).unwrap().translation);
    assert!(center.z > 8.65, "{center:?}");
    assert!(
        (bank.z - 8.0).abs() < 0.12 && bank.y > center.y + 0.04,
        "center {center:?}, bank {bank:?}"
    );
}

#[test]
fn preloaded_heightfields_build_colliders_in_the_first_exact_tick() {
    for batch in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let heightfield =
            AssetProductRef::primary("0193f990-1111-7000-8000-000000000001".parse().unwrap());
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<Heightfield3dAsset>(heightfield)
            .unwrap();
        world.resource_mut::<Assets<Heightfield3dAsset>>().insert(
            handle,
            Heightfield3dAsset::flat(3, 3, Vec2::splat(8.0), 2.0).unwrap(),
        );
        let entity = world
            .spawn((
                Terrain3dSource {
                    heightfield: Some(heightfield),
                    ..Default::default()
                },
                TerrainCollider3d,
            ))
            .id();
        assert!(world.get::<Terrain3d>(entity).is_none());
        if batch {
            app.step_fixed_batch(FixedTime::DEFAULT_TIMESTEP, NonZeroU32::new(2).unwrap())
                .unwrap();
        } else {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let world = app.world();
        let terrain = world.get::<Terrain3d>(entity).unwrap();
        assert_eq!(terrain.heightfield.sample_height(0.0, 0.0), Some(2.0));
        assert!(
            world
                .resource::<PhysicsWorld3d>()
                .colliders()
                .any(|collider| {
                    collider.entity == entity
                        && matches!(collider.shape, Collider3d::Heightfield { .. })
                })
        );
        let previous = Arc::downgrade(&terrain.heightfield);
        assert!(app.world_mut().unwrap().despawn(entity));
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(previous.upgrade().is_none());
    }
}

#[test]
fn terrain_collision_and_hydrostatic_buoyancy_share_headless_fixed_steps() {
    let mut app = app();
    assert!(
        app.installed_plugins()
            .all(|plugin| plugin.category != PluginCategory::Render)
    );

    let world = app.world_mut().unwrap();
    world.spawn((
        Terrain3d::new(Heightfield3dAsset::flat(3, 3, Vec2::splat(8.0), 0.0).unwrap()),
        TerrainCollider3d,
    ));

    let radius = 0.25;
    let falling = world
        .spawn((
            Transform::from_xyz(0.0, 2.0, 0.0),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius },
            Velocity3d::default(),
        ))
        .id();

    let water = Water3d {
        size: Vec2::splat(8.0),
        wave_amplitude: 0.0,
        ..Water3d::default()
    };
    let surface = water.sample_surface(Vec2::ZERO, 0.0);
    world.spawn((water, Transform::from_xyz(20.0, 0.0, 0.0)));
    let floater = WaterFloater3d::default();
    let pontoon_r = 0.12_f32;
    let v_full = (4.0 / 3.0) * std::f32::consts::PI * pontoon_r.powi(3);
    let target_fraction = (1.0 / floater.fluid_density) / v_full;
    let mut lo = 0.0_f32;
    let mut hi = 2.0_f32;
    for _ in 0..48 {
        let mid = 0.5 * (lo + hi);
        if 0.25 * mid * mid * (3.0 - mid) < target_fraction {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let expected_center_y = surface.height + pontoon_r - 0.5 * (lo + hi) * pontoon_r;
    let floating = world
        .spawn((
            Transform::from_xyz(20.0, 2.0, 0.0),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius },
            MassProperties3d::mass(1.0),
            floater,
        ))
        .id();

    for _ in 0..420 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }

    let world = app.world();
    let physics = world.resource::<PhysicsWorld3d>();
    let terrain_contact = physics.body_pose(falling).unwrap().translation;
    let equilibrium = physics.body_pose(floating).unwrap().translation;
    assert!(
        terrain_contact.abs_diff_eq(Vec3::Y * radius, 0.005),
        "{terrain_contact}"
    );
    assert!(
        equilibrium.abs_diff_eq(Vec3::new(20.0, expected_center_y, 0.0), 0.01),
        "{equilibrium} vs expected y={expected_center_y}"
    );
    let final_vel = *world.get::<Velocity3d>(floating).unwrap();
    assert!(final_vel.linear.length() < 0.01, "{final_vel:?}");
}
