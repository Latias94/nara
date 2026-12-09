
use super::*;
use nara_app::RuntimeTimeSettings;
use nara_ecs::Res;
use std::time::Duration;

#[test]
fn developer_queues_clear_before_population_without_touching_application_lines() {
    fn populate_2d(layers: Res<DebugDrawLayers>, mut geometry: ResMut<DeveloperDebugGeometry>) {
        if layers.colliders {
            geometry.two_d.line(Vec2::ZERO, Vec2::Y, Color::WHITE);
        }
    }

    fn populate_3d(layers: Res<DebugDrawLayers>, mut geometry: ResMut<DeveloperDebugGeometry>) {
        if layers.navigation {
            geometry.three_d.line(Vec3::ZERO, Vec3::Z, Color::WHITE);
        }
    }

    let mut app = App::new();
    app.add_plugin(DebugDrawPlugin).unwrap();
    app.add_systems(
        CoreStage::Extract,
        (populate_2d, populate_3d).in_set(DebugDrawDeveloperSet::Populate),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<DebugDraw2d>()
        .line(Vec2::ZERO, Vec2::X, Color::BLACK);
    world
        .resource_mut::<DebugDraw3d>()
        .line(Vec3::ZERO, Vec3::X, Color::BLACK);
    let mut generated = world.resource_mut::<DeveloperDebugGeometry>();
    generated.two_d.set_max_lines(2);
    generated.three_d.set_max_lines(3);
    generated.two_d.line(Vec2::ZERO, Vec2::X, Color::BLACK);
    generated.three_d.line(Vec3::ZERO, Vec3::X, Color::BLACK);
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);

    for (colliders, navigation) in [
        (false, false),
        (true, true),
        (true, true),
        (false, true),
        (false, false),
    ] {
        let mut layers = app.world_mut().unwrap().resource_mut::<DebugDrawLayers>();
        layers.colliders = colliders;
        layers.navigation = navigation;
        let frame = app.update_with_delta(Duration::ZERO).unwrap();
        assert!(frame.status.simulation_paused);
        let generated = app.world().resource::<DeveloperDebugGeometry>();
        assert_eq!(generated.two_d.lines().len(), usize::from(colliders));
        assert_eq!(generated.three_d.lines().len(), usize::from(navigation));
        assert_eq!(
            generated.two_d.remaining_lines(),
            2 - usize::from(colliders)
        );
        assert_eq!(
            generated.three_d.remaining_lines(),
            3 - usize::from(navigation)
        );
        assert_eq!(app.world().resource::<DebugDraw2d>().lines().len(), 1);
        assert_eq!(app.world().resource::<DebugDraw3d>().lines().len(), 1);
    }
}
