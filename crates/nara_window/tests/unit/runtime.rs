use super::*;
use nara_app::{RuntimeControl, RuntimeControlRequestResult, RuntimeFrameKind, RuntimeInstance};
use nara_ecs::{MessageReader, Res};
use std::time::Duration;

#[test]
fn cloned_backend_handles_share_one_authority_registry() {
    let handles = backend::BackendWindowHandles::default();
    let clone = handles.clone();
    let independent = backend::BackendWindowHandles::default();

    assert!(handles.shares_authority_with(&clone));
    assert!(!handles.shares_authority_with(&independent));
}

#[derive(Resource, Default)]
struct Seen(Vec<WindowEvent>);

fn observe_events(mut app: App) -> RuntimeInstance {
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
    RuntimeInstance::start(app).unwrap()
}

#[test]
fn message_reader_sees_direct_and_driver_events_once_in_snapshot_order() {
    let mut runtime = observe_events(App::new());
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
    assert_eq!(runtime.world().resource::<Messages<WindowEvent>>().len(), 1);
    assert_eq!(
        runtime.world().resource::<WindowEvents>().as_slice(),
        &[direct.clone(), driver.clone()]
    );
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

#[test]
fn pre_plugin_push_reaches_the_first_update_once() {
    let mut app = App::new();
    let event = WindowEvent::Created {
        window_id: WindowId::PRIMARY,
    };
    push_window_event(app.world_mut().unwrap(), event.clone());
    let mut runtime = observe_events(app);
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(
        runtime.world().resource::<Seen>().0.as_slice(),
        std::slice::from_ref(&event)
    );
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(runtime.world().resource::<Seen>().0, [event]);
}

#[test]
fn pending_resize_survives_two_exact_ticks_until_frame_ingress() {
    let mut runtime = observe_events(App::new());
    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    let resize = WindowEvent::Resized {
        window_id: WindowId::PRIMARY,
        resolution: WindowResolution::new(640, 480),
    };
    runtime
        .with_driver_scope(|scope| push_window_driver_event(scope, resize.clone()))
        .unwrap()
        .output
        .unwrap();
    for _ in 0..2 {
        assert!(
            runtime
                .world()
                .resource::<Messages<WindowEvent>>()
                .is_empty()
        );
        assert_eq!(
            runtime.world().resource::<WindowEvents>().as_slice(),
            std::slice::from_ref(&resize)
        );
        assert!(matches!(
            runtime.request_control(RuntimeControl::StepFixedTick),
            RuntimeControlRequestResult::Accepted(_)
        ));
        let outcome = runtime.drive(Duration::ZERO).unwrap();
        assert_eq!(outcome.frame_kind(), Some(RuntimeFrameKind::ExactFixedTick));
        assert!(runtime.world().resource::<Seen>().0.is_empty());
    }
    assert!(matches!(
        runtime.request_control(RuntimeControl::Resume),
        RuntimeControlRequestResult::Accepted(_)
    ));
    let outcome = runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(outcome.frame_kind(), Some(RuntimeFrameKind::FullFrame));
    assert_eq!(runtime.world().resource::<Seen>().0, [resize]);
}

#[test]
fn driver_rejects_a_missing_message_queue_before_publishing() {
    let mut runtime = observe_events(App::new());
    let result = runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.remove_resource::<Messages<WindowEvent>>();
            });
            push_window_driver_event(
                scope,
                WindowEvent::Resized {
                    window_id: WindowId::PRIMARY,
                    resolution: WindowResolution::new(640, 480),
                },
            )
        })
        .unwrap();
    assert_eq!(
        result.output,
        Err(WindowDriverEventError::Access(
            RuntimeWorldAccessError::MissingResource {
                type_name: std::any::type_name::<Messages<WindowEvent>>(),
            }
        ))
    );
    assert!(
        runtime
            .world()
            .resource::<PendingWindowEvents>()
            .0
            .is_empty()
    );
    assert!(
        runtime
            .world()
            .resource::<WindowEvents>()
            .as_slice()
            .is_empty()
    );
}
