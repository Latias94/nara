use super::*;

#[test]
fn cloned_backend_handles_share_one_authority_registry() {
    let handles = backend::BackendWindowHandles::default();
    let clone = handles.clone();
    let independent = backend::BackendWindowHandles::default();

    assert!(handles.shares_authority_with(&clone));
    assert!(!handles.shares_authority_with(&independent));
}

#[test]
fn message_reader_sees_direct_and_driver_events_once_in_snapshot_order() {
    use nara_ecs::{MessageReader, Res};
    use std::time::Duration;

    #[derive(Resource, Default)]
    struct Seen(Vec<WindowEvent>);

    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    app.init_resource::<Seen>().unwrap();
    app.add_systems(
        CoreStage::Update,
        |mut reader: MessageReader<WindowEvent>,
         snapshot: Res<WindowEvents>,
         mut seen: ResMut<Seen>| {
            let frame: Vec<_> = reader.read().cloned().collect();
            assert_eq!(frame, snapshot.as_slice());
            seen.0.extend(frame);
        },
    )
    .unwrap();
    let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
    let direct = WindowEvent::Created {
        window_id: WindowId::PRIMARY,
    };
    let driver = WindowEvent::RedrawRequested {
        window_id: WindowId::PRIMARY,
    };
    let outcome = runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| push_window_event(world, direct.clone()));
            push_window_driver_event(scope, driver.clone())
        })
        .unwrap();
    assert!(outcome.post_operation_fault.is_none());
    outcome.output.unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert!(
        runtime
            .world()
            .resource::<WindowEvents>()
            .as_slice()
            .is_empty()
    );
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(runtime.world().resource::<Seen>().0, [direct, driver]);
}
