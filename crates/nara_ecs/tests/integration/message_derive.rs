use nara_ecs::prelude::*;

#[derive(Message)]
struct Hit<T>(T)
where
    T: Send + Sync + 'static;

#[test]
fn facade_prelude_derives_and_delivers_a_generic_message() {
    let mut world = World::new();
    world.init_resource::<Messages<Hit<u32>>>();
    let mut schedule = Schedule::default();
    schedule.add_systems(
        (
            |mut writer: MessageWriter<Hit<u32>>| {
                writer.write(Hit(12));
            },
            |mut reader: MessageReader<Hit<u32>>| {
                assert_eq!(reader.read().map(|hit| hit.0).collect::<Vec<_>>(), [12]);
            },
        )
            .chain(),
    );
    schedule.run(&mut world);
}
