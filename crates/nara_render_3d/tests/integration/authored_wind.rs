use nara_app::App;
use nara_asset::AssetPlugin;
use nara_render_3d::Render3dCorePlugin;
use nara_scene::WorldWind3d;
use nara_scene::spatial::Spatial3dPlugin;

#[test]
fn active_wind_follows_scene_entity_order_and_live_edits() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Spatial3dPlugin, Render3dCorePlugin))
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
