use std::time::Duration;

use nara_app::{App, CoreStage};
use nara_ecs::{
    ResMut, Resource,
    bevy_ecs::message::{Message, MessageReader, Messages},
};

#[derive(Message)]
struct Pulse(u32);

#[derive(Default, Resource)]
struct Received(Vec<u32>);

#[test]
fn registered_messages_are_available_and_age_once_per_frame() {
    let mut app = App::new();
    app.add_message::<Pulse>()
        .unwrap()
        .add_message::<Pulse>()
        .unwrap()
        .init_resource::<Received>()
        .unwrap()
        .add_systems(
            CoreStage::Update,
            |mut pulses: MessageReader<Pulse>, mut received: ResMut<Received>| {
                received.0.extend(pulses.read().map(|pulse| pulse.0));
            },
        )
        .unwrap();
    app.world_mut().unwrap().write_message(Pulse(7)).unwrap();

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Received>().0, [7]);
    assert_eq!(app.world().resource::<Messages<Pulse>>().len(), 1);

    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert!(app.world().resource::<Messages<Pulse>>().is_empty());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Received>().0, [7]);
}
