use super::*;
use nara_scene::spatial::SpatialPlugin;
use std::time::Duration;

fn energy(s: &WaterSurface2dState, pool: &WaterSurface2d) -> f64 {
    let square = |x: f32| f64::from(x).powi(2);
    let kinetic = s.velocities().iter().map(|&v| square(v)).sum::<f64>();
    let spring = s.heights().iter().map(|&y| square(y)).sum::<f64>() * f64::from(pool.tension);
    let neighbors = s
        .heights()
        .windows(2)
        .map(|w| square(w[0] - w[1]))
        .sum::<f64>()
        * f64::from(pool.spread)
        * 14400.;
    0.5 * (kinetic + spring + neighbors)
}

#[test]
fn symmetric_travel_dissipates_mechanical_energy() {
    let pool = WaterSurface2d {
        columns: 65,
        ..Default::default()
    };
    let mut s = WaterSurface2dState::new(&pool);
    s.splash(0., 6., 0.5);
    assert_eq!(&s.velocities()[30..=34], &[0., 3., 6., 3., 0.]);
    let mut previous = energy(&s, &pool);
    for frame in 0..240 {
        s.advance(&pool, Duration::from_millis(10));
        let current = energy(&s, &pool);
        assert!(current <= previous, "{current} > {previous}");
        previous = current;
        for (left, right) in s.heights().iter().zip(s.heights().iter().rev()) {
            assert!((left - right).abs() < 1e-6);
        }
        if frame == 10 {
            assert!(s.heights()[37].abs() > 0.001);
        }
    }
    assert!(previous < 0.01);
}

#[test]
fn hitch_clamp_fractional_steps_interpolation_and_reset() {
    let pool = WaterSurface2d {
        columns: 5,
        max_displacement: 0.25,
        wave_passes: 0,
        ..Default::default()
    };
    let mut s = WaterSurface2dState::new(&pool);
    s.splash(0., f32::MAX, 1.);
    s.splash(0., f32::NAN, 1.);
    s.advance(&pool, Duration::from_secs(1));
    assert!((s.time() - 0.1).abs() < 1e-6);
    assert!(s.heights().iter().all(|y| y.abs() <= 0.25));
    assert!(s.velocities().iter().all(|v| v.is_finite()));
    s.reset();
    assert_eq!(s.time(), 0.);
    assert_eq!(energy(&s, &pool), 0.);
    s.splash(0., 1000., 1.);
    let mut other = s.clone();
    s.advance(&pool, Duration::from_millis(4));
    assert_eq!(s.height_at(0.), 0.);
    s.advance(&pool, Duration::from_millis(5));
    other.advance(&pool, Duration::from_millis(9));
    assert_eq!(s.heights(), other.heights());
    assert_eq!(s.height_at(0.), 0.25);
    assert_eq!(s.height_at(2.), (s.heights()[2] + s.heights()[3]) * 0.5);
    assert_eq!(s.height_at(-10.), s.heights()[0]);
    assert_eq!(s.height_at(10.), s.heights()[4]);
}

#[test]
fn clock_domains_latch_and_share_one_frame_budget() {
    let mut app = App::new();
    app.add_plugins(Water2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<nara_app::RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    world
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(20))
        .unwrap();
    let ids = [SimClock::Real, SimClock::Virtual, SimClock::Fixed].map(|clock| {
        world
            .spawn(WaterSurface2d {
                clock,
                ..Default::default()
            })
            .id()
    });
    app.update_with_delta(Duration::from_millis(54)).unwrap();
    for (id, ticks) in ids.into_iter().zip([6., 3., 2.]) {
        let state = app.world().get::<WaterSurface2dState>(id).unwrap();
        assert!((state.time() * 120. - ticks).abs() < 1e-5);
    }
}

#[test]
fn limits_survive_reconfiguration_and_rounded_tick_duration() {
    let mut pool = WaterSurface2d {
        columns: 0,
        wave_passes: u8::MAX,
        ..Default::default()
    };
    let mut s = WaterSurface2dState::new(&pool);
    assert_eq!(s.heights().len(), 2);
    let tick = Duration::from_secs_f64(1. / 120.);
    s.splash(0., 3., 0.);
    s.advance(&pool, tick);
    assert!(s.height_at(0.) > 0.);
    pool.enabled = false;
    let frozen = s.height_at(0.);
    s.advance(&pool, Duration::from_secs(1));
    assert_eq!(s.height_at(0.), frozen);
    pool.columns = u16::MAX;
    pool.enabled = true;
    s.advance(&pool, Duration::ZERO);
    assert_eq!(s.heights(), &[0.; 512]);
    pool.damping = f32::NAN;
    pool.tension = f32::MAX;
    s.splash(0., f32::MAX, 2.);
    s.advance(&pool, Duration::MAX);
    assert!(
        s.heights()
            .iter()
            .chain(s.velocities())
            .all(|x| x.is_finite())
    );
}

#[cfg(feature = "sprite-render")]
pub(crate) fn scene() -> (App, nara_render_core::RenderImagePacket) {
    use nara_render_core::{
        Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
        image::ImagePreparePlugin,
    };
    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        crate::FlatViewPlugin,
        ImagePreparePlugin,
        crate::mesh2d::Mesh2dPlugin,
        crate::sprite_render::SpriteRenderPlugin,
        Water2dPlugin,
    ))
    .unwrap();
    let packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(640, 400).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<nara_render_core::RenderImageTargets>()
        .insert(packet);
    world.spawn(
        crate::Camera::default()
            .with_target(RenderTarget::Image(packet.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 10.,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            })
            .unwrap()
            .with_clear_color(Color::rgb(0.08, 0.13, 0.26)),
    );
    world.spawn(crate::BackBufferCopy2d::default());
    (app, packet)
}

#[test]
fn splash_publishes_same_frame_and_releases_owned_slot() {
    #[cfg(feature = "sprite-render")]
    let (mut app, _) = scene();
    #[cfg(not(feature = "sprite-render"))]
    let mut app = {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Water2dPlugin)).unwrap();
        app
    };
    app.set_all_schedules_ambiguity_policy(nara_app::ScheduleAmbiguityPolicy::Error)
        .unwrap();
    let pool = WaterSurface2d {
        columns: 9,
        ..WaterSurface2d::new(8., 3.)
    };
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn((
            pool,
            Transform::from_xy(0., 1.),
            water_2d(Default::default()).unwrap(),
        ))
        .id();
    world.write_message(WaterSplash2d {
        entity,
        local_x: 0.,
        velocity: 10.,
        radius: 1.,
    });
    let delta = Duration::from_millis(20);
    app.update_with_delta(delta).unwrap();
    let world = app.world();
    let mut expected = WaterSurface2dState::new(&pool);
    expected.splash(0., 10., 1.);
    expected.advance(&pool, delta);
    let mesh = world.get::<Mesh2d>(entity).unwrap().mesh;
    let assets = world.resource::<Assets<Mesh2dAsset>>();
    let geometry = assets.get(mesh).unwrap();
    assert_eq!(geometry.indices().len(), 48);
    assert_eq!(geometry.vertices().len(), 18);
    assert!(geometry.vertices()[8].position.y > 0.);
    for (i, pair) in geometry.vertices().as_chunks::<2>().0.iter().enumerate() {
        let x = i as f32 - 4.;
        assert_eq!(pair[0].position, Vec2::new(x, expected.heights()[i]));
        assert_eq!(pair[1].position, Vec2::new(x, -3.));
        assert_eq!(pair[0].uv, Vec2::new(i as f32 / 8., 0.));
        assert_eq!(pair[1].uv, Vec2::new(i as f32 / 8., 1.));
    }
    let binding = world.get::<ShaderMaterial2d>(entity).unwrap();
    assert_eq!(binding.get_f32("phase"), Some(expected.time()));
    #[cfg(feature = "sprite-render")]
    {
        assert!((binding.get_f32("surface_screen_y").unwrap() - 0.4).abs() < 1e-6);
        assert!((binding.get_f32("screen_height_uv").unwrap() - 0.3).abs() < 1e-6);
    }
    app.update_with_delta(delta).unwrap();
    assert_eq!(app.world().get::<Mesh2d>(entity).unwrap().mesh, mesh);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<WaterSurface2d>();
    assert!(
        app.world()
            .resource::<Assets<Mesh2dAsset>>()
            .get(mesh)
            .is_none()
    );
    assert!(app.world().get::<Mesh2d>(entity).is_none());
}
