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
            .resource::<backend::BackendWindowHandles>()
            .take_surface_events()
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

struct TestProvider;
impl raw_window_handle::HasWindowHandle for TestProvider {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}
impl raw_window_handle::HasDisplayHandle for TestProvider {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}
pub(crate) fn provider() -> backend::WindowHandleProvider {
    backend::WindowHandleProvider::new(std::sync::Arc::new(TestProvider))
}

#[test]
fn fast_resume_preserves_exclusivity_and_rejects_old_presentations() {
    use backend::{
        BackendWindowHandles, WindowPresentationStamp, WindowSurfaceState, WindowTargetError,
        WindowTargetTransition,
    };
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles.insert(id, provider()).unwrap();
    let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let first = WindowPresentationStamp {
        surface: lease.ready().unwrap().stamp,
        gpu_epoch: std::num::NonZeroU64::MIN,
        frame_index: 12,
        presentation_sequence: 7,
        external_texture_revision: None,
    };
    assert!(lease.publish_presented(first, &signal));
    handles.set_occluded(id, true);
    assert_eq!(
        handles.detach_surface(id).unwrap(),
        WindowTargetTransition::Applied
    );
    assert_eq!(
        handles.detach_surface(id).unwrap(),
        WindowTargetTransition::Unchanged
    );
    assert_eq!(
        handles.surface_lifecycle(id).unwrap().state,
        WindowSurfaceState::SurfaceDetached
    );
    assert!(!handles.snapshot(id).unwrap().provider_present);
    assert!(handles.acquire_surface(id).is_err());
    assert!(
        handles
            .reattach_surface(
                id,
                provider(),
                WindowResolution {
                    scale_factor: f64::NAN,
                    ..WindowResolution::default()
                },
            )
            .is_err()
    );
    handles
        .reattach_surface(id, provider(), WindowResolution::default())
        .unwrap();
    let current = handles.surface_lifecycle(id).unwrap();
    assert_eq!(current.state, WindowSurfaceState::Ready);
    assert!(current.stamp.binding > first.surface.binding);
    assert!(!lease.can_acquire_frame());
    assert!(!lease.publish_presented(first, &signal));
    assert!(matches!(
        lease.request_retirement(),
        Err(WindowTargetError::StaleSurfaceBinding { .. })
    ));
    assert!(!handles.can_attach_surface(id));
    drop(source);
    assert!(handles.can_attach_surface(id));
    let (owner, fresh) = handles.acquire_surface(id).unwrap().into_parts();
    assert_eq!(fresh.ready(), Some(current));
    assert_eq!(handles.current_presentation(id), None);
    let replay = WindowPresentationStamp {
        surface: current.stamp,
        ..first
    };
    assert!(!fresh.publish_presented(replay, &signal));
    let next = WindowPresentationStamp {
        presentation_sequence: fresh.next_presentation_sequence(),
        ..replay
    };
    assert_eq!(next.presentation_sequence, 8);
    assert!(fresh.publish_presented(next, &signal));
    lease.invalidate_presentation();
    assert_eq!(handles.current_presentation(id), Some(next));
    handles.detach_surface(id).unwrap();
    drop(owner);
    handles
        .reattach_surface(id, provider(), WindowResolution::new(0, 0))
        .unwrap();
    assert_eq!(
        handles.surface_lifecycle(id).unwrap().state,
        WindowSurfaceState::ZeroExtent
    );
    assert!(!handles.can_attach_surface(id));
    handles.detach_surface(id).unwrap();
    handles.request_retirement(id).unwrap();
    assert!(
        handles
            .reattach_surface(id, provider(), WindowResolution::default())
            .is_err()
    );
}

#[test]
fn rapid_reattachments_publish_each_resolution_in_transition_order() {
    let mut runtime = observe_events(App::new());
    let window_id = WindowId::PRIMARY;
    let handles = runtime.world().resource::<backend::BackendWindowHandles>();
    handles.insert(window_id, provider()).unwrap();
    let first = WindowResolution::new(600, 900).with_scale_factor(1.5);
    let second = WindowResolution::new(1200, 800).with_scale_factor(2.0);
    for resolution in [first, second] {
        handles.detach_surface(window_id).unwrap();
        handles
            .reattach_surface(window_id, provider(), resolution)
            .unwrap();
    }
    runtime.drive(Duration::ZERO).unwrap();
    let expected = [
        WindowEvent::SurfaceDetached { window_id },
        WindowEvent::Resized {
            window_id,
            resolution: first,
        },
        WindowEvent::SurfaceReattached { window_id },
        WindowEvent::SurfaceDetached { window_id },
        WindowEvent::Resized {
            window_id,
            resolution: second,
        },
        WindowEvent::SurfaceReattached { window_id },
    ];
    assert_eq!(runtime.world().resource::<Seen>().0, expected);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut windows = world.query::<&Window>();
                assert_eq!(windows.single(world).unwrap().resolution, second);
            })
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(runtime.world().resource::<Seen>().0, expected);
}

#[test]
fn reattach_requires_room_for_both_notifications_before_mutating_the_binding() {
    let handles = backend::BackendWindowHandles::default();
    let window_id = WindowId::PRIMARY;
    let other = WindowId::new(2);
    handles.insert(window_id, provider()).unwrap();
    handles.insert(other, provider()).unwrap();
    handles.detach_surface(window_id).unwrap();
    let before = handles.surface_lifecycle(window_id).unwrap();
    assert_eq!(
        handles.take_surface_events(),
        [WindowEvent::SurfaceDetached { window_id }]
    );
    let resolution = WindowResolution::new(640, 480);
    for _ in 0..MAX_PENDING_WINDOW_EVENTS / 3 {
        handles.detach_surface(other).unwrap();
        handles
            .reattach_surface(other, provider(), resolution)
            .unwrap();
    }
    assert_eq!(
        handles.reattach_surface(window_id, provider(), resolution),
        Err(backend::WindowTargetError::LifecycleQueueFull { window_id })
    );
    assert_eq!(handles.surface_lifecycle(window_id), Some(before));
    assert!(!handles.snapshot(window_id).unwrap().provider_present);
    let events = handles.take_surface_events();
    assert_eq!(events.len(), MAX_PENDING_WINDOW_EVENTS - 1);
    assert!(events.iter().all(|event| event.window_id() == other));
    handles
        .reattach_surface(window_id, provider(), resolution)
        .unwrap();
    assert_eq!(
        handles.take_surface_events(),
        [
            WindowEvent::Resized {
                window_id,
                resolution
            },
            WindowEvent::SurfaceReattached { window_id },
        ]
    );
}

#[test]
fn lifecycle_notifications_preserve_window_identity_and_ime_intent() {
    let mut app = App::new();
    let id = WindowId::PRIMARY;
    let ime = crate::WindowImeState {
        enabled: true,
        candidate_rect: Some(crate::WindowImeRect::new([1., 2.], [3., 4.])),
    };
    let window = Window::new("resume", WindowResolution::default());
    let entity = app.world_mut().unwrap().spawn((window.clone(), ime)).id();
    app.add_plugin(WindowPlugin {
        primary_window: None,
    })
    .unwrap();
    app.init_resource::<Seen>().unwrap();
    app.add_systems(
        CoreStage::Update,
        |mut reader: MessageReader<WindowEvent>, mut seen: ResMut<Seen>| {
            seen.0.extend(reader.read().cloned())
        },
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let handles = runtime
        .world()
        .resource::<backend::BackendWindowHandles>()
        .clone();
    handles.insert(id, provider()).unwrap();
    let resolution = WindowResolution::new(900, 1200).with_scale_factor(2.0);
    handles.detach_surface(id).unwrap();
    handles
        .reattach_surface(id, provider(), resolution)
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(
        runtime.world().get::<Window>(entity),
        Some(&Window {
            resolution,
            ..window
        })
    );
    assert_eq!(
        runtime.world().get::<crate::WindowImeState>(entity),
        Some(&ime)
    );
    assert_eq!(
        runtime.world().resource::<Seen>().0,
        [
            WindowEvent::SurfaceDetached { window_id: id },
            WindowEvent::Resized {
                window_id: id,
                resolution
            },
            WindowEvent::SurfaceReattached { window_id: id }
        ]
    );
}

#[test]
fn pending_keyboard_inset_survives_two_exact_ticks_until_frame_ingress() {
    #[derive(Resource, Default)]
    struct SeenInsets(Vec<SoftKeyboardInsetEvent>);

    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    app.init_resource::<SeenInsets>().unwrap();
    app.add_systems(
        CoreStage::Update,
        |mut reader: MessageReader<SoftKeyboardInsetEvent>, mut seen: ResMut<SeenInsets>| {
            seen.0.extend(reader.read().copied());
        },
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    let window_id = WindowId::PRIMARY;
    let inset = SoftKeyboardInset::new(true, 180., None).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                assert!(set_soft_keyboard_inset(world, window_id, inset).unwrap());
                let mut insets = world.query::<&SoftKeyboardInset>();
                assert_eq!(*insets.single(world).unwrap(), inset);
            })
        })
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            runtime.request_control(RuntimeControl::StepFixedTick),
            RuntimeControlRequestResult::Accepted(_)
        ));
        let outcome = runtime.drive(Duration::ZERO).unwrap();
        assert_eq!(outcome.frame_kind(), Some(RuntimeFrameKind::ExactFixedTick));
        assert!(runtime.world().resource::<SeenInsets>().0.is_empty());
        assert!(
            runtime
                .world()
                .resource::<Messages<SoftKeyboardInsetEvent>>()
                .is_empty()
        );
    }
    assert!(matches!(
        runtime.request_control(RuntimeControl::Resume),
        RuntimeControlRequestResult::Accepted(_)
    ));
    let outcome = runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(outcome.frame_kind(), Some(RuntimeFrameKind::FullFrame));
    let expected = [SoftKeyboardInsetEvent { window_id, inset }];
    assert_eq!(runtime.world().resource::<SeenInsets>().0, expected);
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(runtime.world().resource::<SeenInsets>().0, expected);
}

#[test]
fn full_keyboard_queue_rejects_changes_without_mutating_the_component() {
    let mut world = World::new();
    let entity = world.spawn(Window::default()).id();
    let window_id = WindowId::PRIMARY;
    let inset = SoftKeyboardInset::new(true, 200., None).unwrap();
    let hidden = SoftKeyboardInset::default();
    for index in 0..MAX_PENDING_WINDOW_EVENTS {
        let next = if index % 2 == 0 { inset } else { hidden };
        assert!(set_soft_keyboard_inset(&mut world, window_id, next).unwrap());
    }
    assert!(!set_soft_keyboard_inset(&mut world, window_id, hidden).unwrap());
    assert_eq!(
        set_soft_keyboard_inset(&mut world, window_id, inset),
        Err(backend::WindowTargetError::KeyboardInsetQueueFull { window_id })
    );
    assert_eq!(world.get::<SoftKeyboardInset>(entity), Some(&hidden));
    assert_eq!(
        world.resource::<PendingSoftKeyboardInsetEvents>().0.len(),
        MAX_PENDING_WINDOW_EVENTS
    );
}

#[test]
fn keyboard_validates_host_reports_and_only_notifies_changed_window() {
    use crate::WindowImeRect;
    for bad in [-1., f32::INFINITY, f32::NAN] {
        assert!(SoftKeyboardInset::new(true, bad, None).is_none());
        assert!(
            SoftKeyboardInset::new(true, 0., Some(WindowImeRect::new([bad, 0.], [1., 1.])))
                .is_none()
        );
        assert!(
            SoftKeyboardInset::new(true, 0., Some(WindowImeRect::new([0., 0.], [1., bad])))
                .is_none()
        );
    }
    assert!(SoftKeyboardInset::new(false, 1., None).is_none());
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    let id = WindowId::new(2);
    let entity = world
        .spawn(Window {
            id,
            ..Default::default()
        })
        .id();
    let inset =
        SoftKeyboardInset::new(true, 0., Some(WindowImeRect::new([22., 23.], [300., 100.])))
            .unwrap();
    assert!(set_soft_keyboard_inset(world, id, inset).unwrap());
    assert!(!set_soft_keyboard_inset(world, id, inset).unwrap());
    assert!(
        set_soft_keyboard_inset(
            world,
            id,
            SoftKeyboardInset {
                occluded_bottom_logical: f32::NAN,
                ..inset
            }
        )
        .is_err()
    );
    assert!(set_soft_keyboard_inset(world, WindowId::new(3), inset).is_err());
    assert_eq!(world.get::<SoftKeyboardInset>(entity), Some(&inset));
    assert!(
        world
            .query::<(&Window, &SoftKeyboardInset)>()
            .iter(world)
            .any(|(w, i)| w.id == WindowId::PRIMARY && *i == SoftKeyboardInset::default())
    );
    assert!(set_soft_keyboard_inset(world, id, SoftKeyboardInset::default()).unwrap());
    assert!(
        world
            .resource::<Messages<SoftKeyboardInsetEvent>>()
            .is_empty()
    );
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let events = runtime
        .world()
        .resource::<Messages<SoftKeyboardInsetEvent>>();
    assert_eq!(
        events
            .get_cursor()
            .read(events)
            .copied()
            .collect::<Vec<_>>(),
        [
            SoftKeyboardInsetEvent {
                window_id: id,
                inset
            },
            SoftKeyboardInsetEvent {
                window_id: id,
                inset: SoftKeyboardInset::default()
            }
        ]
    );
}

#[test]
fn reattachment_clears_occlusion_until_the_next_driver_edge() {
    let mut runtime = observe_events(App::new());
    let window_id = WindowId::PRIMARY;
    let handles = runtime
        .world()
        .resource::<backend::BackendWindowHandles>()
        .clone();
    handles.insert(window_id, provider()).unwrap();
    let occlude = |runtime: &mut RuntimeInstance| {
        runtime
            .with_driver_scope(|scope| {
                push_window_driver_event(
                    scope,
                    WindowEvent::Occluded {
                        window_id,
                        occluded: true,
                    },
                )
            })
            .unwrap()
            .output
            .unwrap();
    };
    occlude(&mut runtime);
    assert!(
        runtime
            .world()
            .resource::<LifecycleStateMachine>()
            .window(window_id)
            .unwrap()
            .occluded
    );
    handles.detach_surface(window_id).unwrap();
    handles
        .reattach_surface(window_id, provider(), WindowResolution::default())
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let machine = runtime.world().resource::<LifecycleStateMachine>();
    let (source, lease) = handles.acquire_surface(window_id).unwrap().into_parts();
    machine
        .record(Fact::DeviceAvailable {
            epoch: std::num::NonZeroU64::MIN,
        })
        .unwrap();
    machine
        .record(Fact::SurfaceBound {
            stamp: lease.ready().unwrap().stamp,
        })
        .unwrap();
    assert!(machine.can_acquire(window_id));
    drop(source);
    handles.detach_surface(window_id).unwrap();
    handles
        .reattach_surface(window_id, provider(), WindowResolution::default())
        .unwrap();
    occlude(&mut runtime);
    runtime.drive(Duration::ZERO).unwrap();
    assert!(
        runtime
            .world()
            .resource::<LifecycleStateMachine>()
            .window(window_id)
            .unwrap()
            .occluded
    );
    assert!(!handles.can_attach_surface(window_id));
}

#[test]
fn driver_geometry_after_reattach_wins_before_first() {
    let mut runtime = observe_events(App::new());
    let window_id = WindowId::PRIMARY;
    let handles = runtime
        .world()
        .resource::<backend::BackendWindowHandles>()
        .clone();
    handles.insert(window_id, provider()).unwrap();
    handles.detach_surface(window_id).unwrap();
    handles
        .reattach_surface(window_id, provider(), WindowResolution::new(640, 480))
        .unwrap();
    let resolution = WindowResolution::new(1280, 720);
    runtime
        .with_driver_scope(|scope| {
            push_window_driver_event(
                scope,
                WindowEvent::Resized {
                    window_id,
                    resolution,
                },
            )?;
            push_window_driver_event(
                scope,
                WindowEvent::ScaleFactorChanged {
                    window_id,
                    scale_factor: 2.0,
                },
            )
        })
        .unwrap()
        .output
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let expected = resolution.with_scale_factor(2.0);
    assert_eq!(
        handles.surface_lifecycle(window_id).unwrap().resolution,
        expected
    );
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                assert_eq!(
                    world.query::<&Window>().single(world).unwrap().resolution,
                    expected
                );
            })
        })
        .unwrap();
}

#[test]
fn plugin_configuration_ignores_the_sign_of_zero() {
    let config = |scale_factor, inset| {
        let mut window = Window::default();
        window.resolution.scale_factor = scale_factor;
        window.resolution.safe_area_insets = WindowSafeAreaInsets {
            left: inset,
            top: inset,
            right: inset,
            bottom: inset,
        };
        window_plugin_configuration(Some(&window))
    };
    assert_eq!(config(0.0, 0.0), config(-0.0, -0.0));
    assert_eq!(config(1.5, 0.0), config(1.5, -0.0));
    assert_ne!(config(1.5, 0.0), config(1.5, 1.0));
}
