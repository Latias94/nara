use super::*;
use crate::prelude::{
    CameraOcclusionFade3d, CameraOcclusionHits3d, CameraOcclusionIgnore3d, CameraOcclusionTarget3d,
    ViewOcclusionFades3d, step_camera_occlusion_fades,
};
use nara_render_data::RenderLayers;
use nara_render_frame::RenderViewId;

#[test]
fn hits_step_once_and_recover_until_removed() {
    let mut world = nara_ecs::World::new();
    let camera = world.spawn_empty().id();
    let wall = world.spawn_empty().id();
    let mut fades = ViewOcclusionFades3d::default();
    let fade = CameraOcclusionFade3d::default()
        .with_fade_speed(2.0)
        .with_affect_shadows(true);
    let view = RenderViewId::try_acquire().unwrap();
    for expected in [0.75, 0.5, 0.25, 0.25] {
        step_camera_occlusion_fades(&mut fades, camera, &fade, [wall, wall], 0.125);
        assert_eq!(fades.resolve_opacity(view, camera, wall), expected);
    }
    assert_eq!(fades.resolve_policy(view, camera, None), fade.view_policy());
    for expected in [0.5, 0.75, 1.0] {
        step_camera_occlusion_fades(&mut fades, camera, &fade, [], 0.125);
        assert_eq!(fades.resolve_opacity(view, camera, wall), expected);
    }
    assert!(!fades.has_any_fades());
}

fn table(app: &App) -> &ViewOcclusionFades3d {
    app.world().resource::<ViewOcclusionFades3d>()
}

#[test]
fn explicit_hits_filter_layers_self_and_ignore_and_prune_retired_cameras() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let player = world.spawn(Transform::default()).id();
    let ignored = world.spawn(CameraOcclusionIgnore3d).id();
    let wall = world.spawn_empty().id();
    let other = world.spawn(RenderLayers::layer(4)).id();
    let fade = CameraOcclusionFade3d::default().with_fade_speed(0.0);
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            Transform::from_xyz(0.0, 0.9, 8.0),
            fade,
            CameraOcclusionTarget3d::new(player),
        ))
        .id();
    world.entity_mut(camera).insert(CameraOcclusionHits3d(vec![
        player, camera, wall, ignored, other,
    ]));
    let second = world
        .spawn((
            Camera::pbr_3d(),
            Transform::default(),
            fade.with_layer_mask(RenderLayers::layer(4)),
            CameraOcclusionTarget3d::new(player),
            CameraOcclusionHits3d(vec![wall, other]),
        ))
        .id();
    app.update_with_delta(STEP).unwrap();
    let first = table(&app).camera_fades(camera).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[&wall], fade.fade_opacity);
    let alternate = table(&app).camera_fades(second).unwrap();
    assert_eq!(alternate.len(), 1);
    assert_eq!(alternate[&other], fade.fade_opacity);
    app.world_mut()
        .unwrap()
        .entity_mut(camera)
        .insert(fade.with_enabled(false));
    app.step_fixed(STEP).unwrap();
    assert!(table(&app).camera_fades(camera).is_none());
    assert!(table(&app).camera_fades(second).is_some());
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(fade);
    world.despawn(second);
    app.update_with_delta(STEP).unwrap();
    assert!(table(&app).camera_fades(second).is_none());
    assert!(table(&app).camera_fades(camera).is_some());
    app.world_mut().unwrap().despawn(player);
    app.step_fixed(STEP).unwrap();
    assert!(!table(&app).has_any_fades());
}

#[test]
fn paused_recovery_cannot_keep_invalid_occluders_or_inactive_cameras() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let player = world.spawn(Transform::default()).id();
    let wall = world.spawn_empty().id();
    let tree = world.spawn_empty().id();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            Transform::from_xyz(0.0, 0.9, 8.0),
            CameraOcclusionFade3d::default().with_fade_speed(2.0),
            CameraOcclusionTarget3d::new(player),
            CameraOcclusionHits3d(vec![wall, tree]),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let hits = table(&app).camera_fades(camera).unwrap();
    assert_eq!(hits.len(), 2);
    assert!((hits[&wall] - 0.92).abs() < 1e-5);
    for _ in 0..2 {
        app.world_mut().unwrap().run_schedule(CoreStage::Extract);
        assert!((table(&app).camera_fades(camera).unwrap()[&wall] - 0.92).abs() < 1e-5);
    }
    app.world_mut().unwrap().despawn(tree);
    app.update_with_delta(Duration::ZERO).unwrap();
    let hits = table(&app).camera_fades(camera).unwrap();
    assert_eq!(hits.len(), 1);
    assert!((hits[&wall] - 0.92).abs() < 1e-5);
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(camera)
        .unwrap()
        .enabled = false;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!table(&app).has_any_fades());
}

#[cfg(feature = "physics-3d")]
#[test]
fn rapier_ray_and_swept_sphere_collect_every_pillar_on_the_segment() {
    use nara_physics3d::{Collider3d, Physics3dPlugin};
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let mut pillar = |x, z| {
        world
            .spawn((
                Transform::from_xyz(x, 0.9, z),
                Collider3d::Cuboid {
                    half_extents: Vec3::new(0.1, 0.25, 0.1),
                },
            ))
            .id()
    };
    let near = pillar(0.0, 6.0);
    let far = pillar(0.0, 2.0);
    let side = pillar(0.3, 4.0);
    let ignored = pillar(0.0, 3.0);
    let masked = pillar(0.0, 5.0);
    pillar(0.0, -1.0);
    world.entity_mut(ignored).insert(CameraOcclusionIgnore3d);
    world.entity_mut(masked).insert(RenderLayers::layer(2));
    let target = world
        .spawn((Transform::default(), Collider3d::Sphere { radius: 1.0 }))
        .id();
    let settings = CameraOcclusionFade3d::default().with_fade_speed(0.0);
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            Transform::from_xyz(0.0, 0.9, 8.0),
            Collider3d::Sphere { radius: 0.1 },
            CameraOcclusionFade3d {
                probe_radius: f32::INFINITY,
                ..settings
            },
            CameraOcclusionTarget3d::new(target),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let hits = table(&app).camera_fades(camera).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[&near], settings.fade_opacity);
    assert_eq!(hits[&far], settings.fade_opacity);
    app.world_mut()
        .unwrap()
        .entity_mut(camera)
        .insert(settings.with_probe_radius(0.25));
    app.update_with_delta(STEP).unwrap();
    let hits = table(&app).camera_fades(camera).unwrap();
    assert_eq!(hits.len(), 3);
    for entity in [near, far, side] {
        assert_eq!(hits[&entity], settings.fade_opacity);
    }
}

#[cfg(feature = "physics-3d")]
#[test]
fn rapier_probe_preserves_near_vertical_endpoints_and_stationary_sphere() {
    use nara_physics3d::{Collider3d, Physics3dPlugin};
    for (end, hit, miss) in [
        (
            Vec3::new(0.5, 1000.0, 0.0),
            Vec3::new(0.499, 998.0, 0.0),
            Vec3::new(0.25, 998.0, 0.0),
        ),
        (Vec3::ZERO, Vec3::X * 0.08, Vec3::X * 0.15),
    ] {
        let mut app = app();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let [expected, _] = [hit, miss].map(|p| {
            world
                .spawn((
                    Transform::from_translation(p),
                    Collider3d::Sphere { radius: 0.01 },
                ))
                .id()
        });
        let target = world.spawn(Transform::from_translation(end)).id();
        let camera = world
            .spawn((
                Camera::pbr_3d(),
                Transform::default(),
                CameraOcclusionFade3d::default()
                    .with_probe_radius(0.1)
                    .with_fade_speed(0.0),
                CameraOcclusionTarget3d {
                    target,
                    target_offset: Vec3::ZERO,
                },
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let hits = table(&app).camera_fades(camera).unwrap();
        assert_eq!(hits.len(), 1, "{end:?}");
        assert!(hits.contains_key(&expected), "{end:?}");
    }
}

#[test]
fn non_finite_fade_parameters_cannot_poison_an_active_fade() {
    let mut world = nara_ecs::World::new();
    let camera = world.spawn_empty().id();
    let wall = world.spawn_empty().id();
    let view = RenderViewId::try_acquire().unwrap();
    for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut fades = ViewOcclusionFades3d::default();
        let mut fade = CameraOcclusionFade3d::default().with_fade_speed(2.0);
        step_camera_occlusion_fades(&mut fades, camera, &fade, [wall], 0.25);
        step_camera_occlusion_fades(&mut fades, camera, &fade, [wall], invalid);
        assert_eq!(fades.resolve_opacity(view, camera, wall), 0.5);
        fade.fade_speed = invalid;
        step_camera_occlusion_fades(&mut fades, camera, &fade, [wall], 0.25);
        assert_eq!(fades.resolve_opacity(view, camera, wall), fade.fade_opacity);
        fade.fade_opacity = invalid;
        step_camera_occlusion_fades(&mut fades, camera, &fade, [wall], 0.25);
        assert_eq!(fades.resolve_opacity(view, camera, wall), 1.0);
    }
}
