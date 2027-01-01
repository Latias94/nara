use super::*;
use nara_scene::{EnvironmentHistory3d, WindPhase3d};

#[test]
fn extracted_globals_use_both_environment_samples_and_fall_back_to_virtual_time() {
    let mut world = World::new();
    let origin = [12.0, 0.0, 16.0];
    let wind = WorldWind3d {
        speed: 2.0,
        ..Default::default()
    };
    world.spawn(wind);
    let extracted = ExtractedWind3d::capture(&world).at_time(4.0);
    assert_eq!(
        extracted.globals(origin),
        GlobalShaderParams::new(wind, 4.0, origin)
    );
    assert_eq!(
        extracted.previous_globals(0.5, origin),
        GlobalShaderParams::new(wind, 3.5, origin)
    );

    let mut phase = WindPhase3d::at_time(&wind, 1.0);
    phase.advance(
        &WorldWind3d {
            gust_frequency: 0.5,
            ..wind
        },
        0.25,
    );
    world.insert_resource(phase);
    let extracted = ExtractedWind3d::capture(&world).at_time(4.0);
    assert_eq!(extracted.current().wind_phase, phase);
    assert_eq!(
        extracted.globals(origin).wind_motion[0],
        phase.gust_phase() as f32
    );

    let mut history = EnvironmentHistory3d::new(EnvironmentFrame3d {
        wind,
        ..Default::default()
    });
    let mut next = EnvironmentFrame3d::from_cyclic_phase(2.5);
    next.wind.speed = 8.0;
    history.advance_with(next, 0.25);
    world.insert_resource(history);
    let extracted = ExtractedWind3d::capture(&world).at_time(4.0);
    assert_eq!(
        extracted.globals(origin),
        GlobalShaderParams::from_environment(history.current(), origin)
    );
    assert_eq!(
        extracted.previous_globals(0.5, origin),
        GlobalShaderParams::from_environment(history.previous(), origin)
    );
}
