use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::Vec2;
use nara_render_3d::Render3dCorePlugin;
use nara_scene::WorldWind3d;
use nara_scene::spatial::SpatialPlugin;

#[test]
fn active_wind_follows_scene_entity_order_and_live_edits() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let baseline = WorldWind3d {
        speed: 2.0,
        ..Default::default()
    };
    let authored = [
        WorldWind3d {
            speed: 8.0,
            ..baseline
        },
        WorldWind3d {
            speed: 12.0,
            ..baseline
        },
    ];
    let mut entities = authored.map(|wind| app.world_mut().unwrap().spawn(wind).id());
    entities.sort();
    app.update().unwrap();
    let first = *app.world().get::<WorldWind3d>(entities[0]).unwrap();
    assert_eq!(WorldWind3d::from_world(app.world()), Some(first));
    app.world_mut()
        .unwrap()
        .get_mut::<WorldWind3d>(entities[0])
        .unwrap()
        .speed = 9.0;
    app.update().unwrap();
    assert_eq!(WorldWind3d::from_world(app.world()).unwrap().speed, 9.0);
    app.world_mut().unwrap().despawn(entities[0]);
    app.update().unwrap();
    assert_eq!(
        app.world().get::<WorldWind3d>(entities[1]).copied(),
        WorldWind3d::from_world(app.world())
    );
    app.world_mut().unwrap().despawn(entities[1]);
    app.update().unwrap();
    assert_eq!(WorldWind3d::from_world(app.world()), None);
}

#[test]
fn wind_repeats_and_is_continuous_at_tile_boundaries() {
    let wind = WorldWind3d::default();
    let point = Vec2::new(0.0, 8.0);
    let sample = wind.sample_wind(point, 0.0);
    for axis in [Vec2::X, Vec2::Y] {
        assert!(sample.abs_diff_eq(wind.sample_wind(point + wind.noise_scale * axis, 0.0), 1e-5));
        assert!(
            wind.sample_wind(point + 1e-4 * axis, 0.0)
                .abs_diff_eq(wind.sample_wind(point - 1e-4 * axis, 0.0), 1e-3)
        );
    }
    assert_ne!(wind.sample_wind(point, 1.0), sample);
    assert_eq!(
        WorldWind3d { speed: 0.0, ..wind }.sample_wind(point, 1.0),
        Vec2::ZERO
    );
}
