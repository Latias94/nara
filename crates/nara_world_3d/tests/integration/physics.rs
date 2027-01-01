use std::sync::Arc;

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::prelude::DetectChanges;
use nara_physics3d::{
    Collider3d, LockedAxes3d, Physics3dPlugin, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d,
    Velocity3d,
};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_world_3d::{Heightfield3dAsset, Terrain3d, TerrainCollider3d, World3dSimulationPlugin};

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
fn native_heightfield_hole_only_drops_the_sphere_above_the_carved_cell() {
    use nara_physics3d::{PhysicsBackend, PhysicsError3d};
    for backend in [PhysicsBackend::Rapier, PhysicsBackend::Baryx] {
        if matches!(
            PhysicsWorld3d::try_with_backend(backend),
            Err(PhysicsError3d::BackendUnavailable(_))
        ) {
            continue;
        }
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            Physics3dPlugin::with_backend(backend),
            World3dSimulationPlugin,
        ))
        .unwrap();
        let mut terrain =
            Terrain3d::new(Heightfield3dAsset::flat(4, 5, Vec2::new(8., 6.), 0.).unwrap());
        // Row 2, column 1 is cell 9. Its neighbor is solid.
        terrain.settings.holes = vec![0, 2];
        let world = app.world_mut().unwrap();
        world.spawn((terrain, TerrainCollider3d));
        let [open, solid] = [-1., 1.].map(|x| {
            world
                .spawn((
                    RigidBody3d::Dynamic,
                    Velocity3d::default(),
                    Collider3d::sphere(0.2),
                    Transform::from_xyz(x, 2., 2.),
                ))
                .id()
        });
        for _ in 0..120 {
            tick(&mut app);
        }
        let physics = app.world().resource::<PhysicsWorld3d>();
        let y = |e| physics.body_pose(e).unwrap().translation.y;
        assert!(y(open) < -4., "{backend:?} open {}", y(open));
        assert!(
            (y(solid) - 0.2).abs() < 0.015,
            "{backend:?} solid {}",
            y(solid)
        );
    }
}

fn tick(app: &mut App) {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
}

#[test]
fn rapier_heightfield_supports_falling_spheres_at_multiple_local_coordinates() {
    let field = Arc::new(
        Heightfield3dAsset::from_fn(17, 25, Vec2::new(12.0, 8.0), 1.6, |x, z| {
            0.013 * x * x + 0.009 * z * z + 0.01 * x * z - 0.03 * (x * 1.4).sin()
        })
        .unwrap(),
    );
    let mut app = app();
    let transform = Transform::from_xyz(5.0, 2.0, -3.0).with_rotation(Quat::from_rotation_y(0.37));
    let terrain = app
        .world_mut()
        .unwrap()
        .spawn((
            Terrain3d::new(Arc::clone(&field)),
            TerrainCollider3d,
            transform,
        ))
        .id();
    assert_eq!(
        app.world().get::<RigidBody3d>(terrain),
        Some(&RigidBody3d::Static)
    );
    tick(&mut app);

    const RADIUS: f32 = 0.18;
    let mut spheres = Vec::new();
    for (x, z) in [(-2.3, -1.6), (-0.23, 2.21), (1.23, -1.24), (3.22, 1.83)] {
        let plane = transform.affine().transform_point3(Vec3::new(
            x,
            field.sample_height(x, z).unwrap(),
            z,
        ));
        let origin = plane + Vec3::Y * 2.0;
        let hit = app
            .world()
            .resource::<PhysicsWorld3d>()
            .cast_ray(origin, -Vec3::Y, 4.0, PhysicsQueryFilter3d::default())
            .unwrap()
            .unwrap();
        assert_eq!(hit.entity, terrain);
        assert!(
            (hit.point.y - plane.y).abs() < 1.0e-5,
            "{hit:?}, expected {plane}"
        );
        let expected_normal = transform.rotation * field.sample_normal(x, z).unwrap();
        assert!(hit.normal.abs_diff_eq(expected_normal, 1e-5), "{hit:?}");
        // Keep the contact coordinate fixed while the sphere settles. The slopes are shallow
        // enough that its contact offset along the triangle normal is within the Y tolerance.
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Velocity3d::default(),
                Collider3d::Sphere { radius: RADIUS },
                LockedAxes3d {
                    lock_translation_x: true,
                    lock_translation_z: true,
                    ..Default::default()
                },
                Transform::from_translation(origin),
            ))
            .id();
        spheres.push((entity, plane));
    }
    for _ in 0..180 {
        tick(&mut app);
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    for (sphere, plane) in spheres {
        let actual = physics.body_pose(sphere).unwrap().translation;
        let expected = plane + Vec3::Y * RADIUS;
        assert!(
            actual.abs_diff_eq(expected, 0.004),
            "settled at {actual}, expected {expected}"
        );
        let velocity = app.world().get::<Velocity3d>(sphere).unwrap();
        assert!(velocity.linear.length() < 0.01, "{velocity:?}");
    }
}

#[test]
fn bridge_shares_height_storage_replaces_revisions_and_retires_generated_colliders() {
    let source = Heightfield3dAsset::flat(3, 5, Vec2::new(6.0, 4.0), 0.0).unwrap();
    let splat_edit = source
        .clone()
        .with_splat_weights([[255, 0, 0, 0]; 15])
        .unwrap();
    let updated = Heightfield3dAsset::from_fn(5, 3, Vec2::new(12.0, 6.0), 2.0, |_, _| 0.5).unwrap();
    let mut app = app();
    let terrain = app
        .world_mut()
        .unwrap()
        .spawn((Terrain3d::new(source.clone()), TerrainCollider3d))
        .id();
    tick(&mut app);
    let check_binding = |app: &App, field: &Heightfield3dAsset| {
        let entity = app.world().entity(terrain);
        let collider = entity.get_ref::<Collider3d>().unwrap();
        let Collider3d::Heightfield {
            holes,
            rows,
            columns,
            heights,
            scale,
        } = &*collider
        else {
            panic!("expected heightfield");
        };
        assert!(holes.is_none());
        assert!(Arc::ptr_eq(heights, field.heights()));
        assert_eq!((*rows, *columns), (field.rows(), field.columns()));
        assert_eq!(
            *scale,
            Vec3::new(field.size().x, field.height_scale(), field.size().y)
        );
        collider.last_changed()
    };
    let first_tick = check_binding(&app, &source);
    app.world_mut()
        .unwrap()
        .get_mut::<Terrain3d>(terrain)
        .unwrap()
        .heightfield = Arc::new(splat_edit);
    tick(&mut app);
    assert_eq!(check_binding(&app, &source), first_tick);

    app.world_mut()
        .unwrap()
        .get_mut::<Terrain3d>(terrain)
        .unwrap()
        .heightfield = Arc::new(updated.clone());
    tick(&mut app);
    assert_ne!(check_binding(&app, &updated), first_tick);
    let physics = app.world().resource::<PhysicsWorld3d>();
    let hit = physics
        .cast_ray(
            Vec3::new(5.0, 3.0, 0.0),
            -Vec3::Y,
            4.0,
            PhysicsQueryFilter3d::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, terrain);
    assert!((hit.point.y - 1.0).abs() < 1e-6);

    app.world_mut()
        .unwrap()
        .entity_mut(terrain)
        .remove::<Terrain3d>();
    tick(&mut app);
    assert!(app.world().get::<Collider3d>(terrain).is_none());
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .colliders()
            .next()
            .is_none()
    );

    app.world_mut()
        .unwrap()
        .entity_mut(terrain)
        .insert(Terrain3d::new(updated));
    tick(&mut app);
    let manual = Collider3d::Sphere { radius: 0.8 };
    app.world_mut()
        .unwrap()
        .entity_mut(terrain)
        .remove::<TerrainCollider3d>()
        .insert(manual.clone());
    tick(&mut app);
    assert_eq!(app.world().get::<Collider3d>(terrain), Some(&manual));
}

#[test]
fn invalid_or_padding_only_masks_leave_a_solid_collider() {
    let mut app = app();
    let mut tile = Terrain3d::new(Heightfield3dAsset::flat(4, 4, Vec2::splat(6.), 0.).unwrap());
    tile.settings.holes = vec![0xff];
    let e = app
        .world_mut()
        .unwrap()
        .spawn((tile, TerrainCollider3d))
        .id();
    for (bytes, expected) in [
        (vec![255], None),
        (vec![0, 255], Some([0, 1])),
        (vec![0, 254], None),
        (vec![1, 2, 3], None),
    ] {
        app.world_mut()
            .unwrap()
            .get_mut::<Terrain3d>(e)
            .unwrap()
            .settings
            .holes = bytes;
        tick(&mut app);
        let Collider3d::Heightfield { holes, .. } = app.world().get::<Collider3d>(e).unwrap()
        else {
            panic!("missing terrain collider")
        };
        assert_eq!(holes.as_deref(), expected.as_ref().map(|m| m.as_slice()));
    }
}
