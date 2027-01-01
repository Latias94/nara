use TouchPhase::*;
use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_input::*;
const A: InputSeatId = InputSeatId::PRIMARY;
const W: InputWindowId = InputWindowId::PRIMARY;
fn stick(mode: StickAnchorMode) -> VirtualStick {
    VirtualStick {
        mode,
        radius: 50.,
        deadzone: 0.2,
    }
}
fn fixture(mode: StickAnchorMode) -> App {
    with_sensitivity(mode, 0.01)
}
fn with_sensitivity(mode: StickAnchorMode, sensitivity: f32) -> App {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let mut b = ActionMapBuilder::gameplay();
    for (name, x, y) in [
        ("move", GamepadAxis::LeftStickX, GamepadAxis::LeftStickY),
        ("look", GamepadAxis::RightStickX, GamepadAxis::RightStickY),
    ] {
        b.bind_axis_2d(
            name,
            Axis2dBinding::Gamepad {
                x,
                y,
                dead_zone: Default::default(),
            },
        )
        .unwrap();
    }
    b.bind_key("fire", KeyCode::Space)
        .unwrap()
        .bind_key("jump", KeyCode::Enter)
        .unwrap();
    let maps = ActionMaps::new(b.build().unwrap());
    let mut v = VirtualControls::default();
    let mut actions = ActionState::default();
    let region = |x| TouchRegion {
        min: Vec2::new(x, 0.),
        max: Vec2::new(x + 100., 100.),
    };
    let controls = [
        ("move", VirtualControlKind::Stick(stick(mode))),
        ("fire", VirtualControlKind::Button(Default::default())),
        ("jump", VirtualControlKind::Button(Default::default())),
        (
            "look",
            VirtualControlKind::Look(TouchLookRegion {
                sensitivity: Vec2::splat(sensitivity),
            }),
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (name, kind))| VirtualControl {
        id: VirtualControlId(i as u32),
        action: ActionId::new(name).unwrap(),
        context: ActionContext::gameplay(),
        region: region(i as f32 * 100.),
        kind,
    })
    .collect();
    v.install(
        VirtualControlLayout {
            window: W,
            seat: A,
            geometry_revision: 1,
            usable: TouchRegion {
                min: Vec2::new(10., 0.),
                max: Vec2::new(400., 100.),
            },
            controls,
        },
        &maps,
        &mut actions,
    )
    .unwrap();
    app.insert_resource(maps)
        .unwrap()
        .insert_resource(v)
        .unwrap();
    app
}
fn send(app: &mut App, kind: InputEdgeKind) {
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::new(W, A, kind))
        .unwrap();
}
fn touch(app: &mut App, id: u64, phase: TouchPhase, x: f32) {
    send(
        app,
        InputEdgeKind::Touch {
            id,
            phase,
            position: Vec2::new(x, 50.),
            force: None,
        },
    );
}
fn step(app: &mut App) -> &FixedActionState {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.world().resource()
}
#[test]
fn extreme_stick_geometry_preserves_direction() {
    let stick = VirtualStick {
        radius: 1e-20,
        ..stick(StickAnchorMode::Fixed)
    };
    assert_eq!(
        stick.sample(Vec2::new(1e20, 0.), Vec2::ZERO).unwrap(),
        Vec2::X
    );
    let diagonal = stick
        .sample(Vec2::splat(f32::MAX), Vec2::splat(-f32::MAX))
        .unwrap();
    assert!(diagonal.abs_diff_eq(Vec2::ONE.normalize(), 1e-6));
    assert!(stick.sample(Vec2::NAN, Vec2::ZERO).is_err());
}

#[test]
fn large_look_motion_matches_live_and_fixed_actions() {
    for (gain, positions) in [
        (1., &[1e20][..]),
        (f32::MAX, &[311., 312.][..]),
        (f32::MAX, &[312., 311.][..]),
    ] {
        let mut app = with_sensitivity(StickAnchorMode::Fixed, gain);
        touch(&mut app, 1, Started, 310.);
        for &x in positions {
            touch(&mut app, 1, Moved, x);
        }
        let fixed = step(&mut app);
        fixed.snapshot().validate().unwrap();
        assert_eq!(fixed.axis_2d("look"), Vec2::X);
        assert_eq!(
            app.world().resource::<ActionState>().axis_2d("look"),
            Vec2::X
        );
    }
}

#[test]
fn deadzone_and_floating_clamp() {
    let s = stick(StickAnchorMode::Fixed);
    assert_eq!(
        s.sample(Vec2::new(10., 0.), Vec2::ZERO).unwrap(),
        Vec2::ZERO
    );
    assert_eq!(s.sample(Vec2::new(80., 0.), Vec2::ZERO).unwrap(), Vec2::X);
    assert!(
        VirtualStick {
            radius: f32::NAN,
            ..s
        }
        .sample(Vec2::ZERO, Vec2::ZERO)
        .is_err()
    );
    let mut app = fixture(StickAnchorMode::Floating);
    touch(&mut app, 1, Started, 1.);
    touch(&mut app, 1, Moved, 40.);
    assert!((step(&mut app).axis_2d("move").x - 0.5).abs() < 1e-6);
}
#[test]
fn simultaneous_hold_drag_look_and_snapshot() {
    let mut app = fixture(StickAnchorMode::Fixed);
    touch(&mut app, 1, Started, 80.);
    touch(&mut app, 2, Started, 120.);
    touch(&mut app, 2, Moved, 220.);
    touch(&mut app, 3, Started, 310.);
    touch(&mut app, 3, Moved, 330.);
    let f = step(&mut app);
    assert!(f.just_pressed("fire") && !f.pressed("jump"));
    assert!((f.axis_2d("move").x - 0.5).abs() < 1e-6);
    assert!((f.axis_2d("look").x - 0.2).abs() < 1e-6);
    let recorded = f.snapshot();
    recorded.validate().unwrap();
    assert_eq!(
        app.world()
            .resource::<InputCausalState>()
            .snapshot()
            .capture
            .touches,
        3
    );
    let mut replay = FixedActionState::default();
    replay.restore(&recorded);
    assert_eq!(replay.snapshot(), recorded);
    assert!(recorded.edges().iter().all(|e| e.binding.is_none()));
    let f = step(&mut app);
    assert!(f.pressed("fire") && !f.just_pressed("fire"));
    assert_eq!(f.axis_2d("look"), Vec2::ZERO);
    touch(&mut app, 2, Ended, 200.);
    touch(&mut app, 1, Cancelled, 80.);
    let f = step(&mut app);
    assert!(f.just_released("fire"));
    assert_eq!(f.axis_2d("move"), Vec2::ZERO);
}
#[test]
fn loss_modal_and_late_edges() {
    use InputWindowEvent::*;
    for event in [
        Some(Focused(false)),
        Some(Resized {
            logical_size: Vec2::ONE,
        }),
        Some(ApplicationSuspended),
        Some(ScaleFactorChanged { scale_factor: 2. }),
        Some(ViewportMetricsChanged {
            geometry_revision: 2,
            logical_width: 1.,
            logical_height: 1.,
            usable_min: [0.; 2],
            usable_max: [1.; 2],
        }),
        Some(SurfaceRetired),
        None,
    ] {
        let mut app = fixture(StickAnchorMode::Fixed);
        touch(&mut app, 1, Started, 80.);
        touch(&mut app, 2, Started, 120.);
        assert!(step(&mut app).pressed("fire"));
        if let Some(e) = event {
            send(&mut app, InputEdgeKind::Window(e))
        } else {
            let mut maps = app.world_mut().unwrap().resource_mut::<ActionMaps>();
            let t = maps
                .push_context(InputContextLayer::new(
                    ActionContext::navigation(),
                    300,
                    ModalPolicy::BlockLower,
                ))
                .unwrap();
            maps.pop_context(t);
        }
        touch(&mut app, 1, Moved, 90.);
        touch(&mut app, 2, Ended, 120.);
        let f = step(&mut app);
        assert!(!f.pressed("fire"));
        assert_eq!(f.axis_2d("move"), Vec2::ZERO);
        assert!(
            app.world()
                .resource::<VirtualControls>()
                .owner(TouchKey {
                    window: W,
                    seat: A,
                    id: 1
                })
                .is_none()
        );
    }
}
#[test]
fn removing_a_button_preserves_the_physical_source_until_release() {
    let mut app = fixture(StickAnchorMode::Fixed);
    touch(&mut app, 7, Started, 150.);
    send(
        &mut app,
        InputEdgeKind::Key {
            key: KeyCode::Space,
            phase: ButtonTransitionPhase::Pressed,
        },
    );
    assert!(step(&mut app).just_pressed("fire"));
    app.world_mut().unwrap().resource_scope(
        |world, mut controls: nara_ecs::Mut<VirtualControls>| {
            controls.remove(
                W,
                A,
                VirtualControlId(1),
                &mut world.resource_mut::<ActionState>(),
            )
        },
    );
    touch(&mut app, 7, Moved, 250.);
    let fixed = step(&mut app);
    assert!(fixed.pressed("fire") && !fixed.just_released("fire") && !fixed.pressed("jump"));
    send(
        &mut app,
        InputEdgeKind::Key {
            key: KeyCode::Space,
            phase: ButtonTransitionPhase::Released,
        },
    );
    assert!(step(&mut app).just_released("fire"));
}
#[cfg(feature = "replay")]
#[test]
fn fixed_replay_needs_no_touch_layout() {
    use nara_input::replay::*;
    fn digest(world: &nara_ecs::World) -> Result<ReplayObservation, ReplaySampleError> {
        let f = world.resource::<FixedActionState>();
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&f.axis_2d("move").x.to_le_bytes());
        bytes[4] = u8::from(f.pressed("fire"));
        bytes[5] = u8::from(f.just_released("fire"));
        Ok(ReplayObservation::digest_only(bytes))
    }
    let mut app = fixture(StickAnchorMode::Fixed);
    app.add_plugin(FixedInputReplayPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(digest);
    let mut snapshots = Vec::new();
    for phase in [Started, Moved, Ended] {
        touch(&mut app, 1, phase, 80.);
        touch(&mut app, 2, phase, 150.);
        snapshots.push(step(&mut app).snapshot());
    }
    let log = app
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let mut playback = App::new();
    playback
        .add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    playback
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_playback(log, digest)
        .unwrap();
    for expected in snapshots {
        assert_eq!(step(&mut playback).snapshot(), expected);
    }
}

#[test]
fn queued_samples_cannot_cross_removal_or_reinstallation() {
    use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
    for reinstall in [false, true] {
        let mut app = fixture(StickAnchorMode::Fixed);
        app.add_systems(
            nara_app::FrameIntent,
            (move |mut controls: ResMut<VirtualControls>,
                   maps: Res<ActionMaps>,
                   mut actions: ResMut<ActionState>| {
                assert!(
                    controls
                        .owner(TouchKey {
                            window: W,
                            seat: A,
                            id: 7
                        })
                        .is_some()
                );
                controls.remove(W, A, VirtualControlId(1), &mut actions);
                if reinstall {
                    let region = TouchRegion {
                        min: Vec2::ZERO,
                        max: Vec2::splat(200.),
                    };
                    controls
                        .install(
                            VirtualControlLayout {
                                window: W,
                                seat: A,
                                geometry_revision: 1,
                                usable: region,
                                controls: vec![VirtualControl {
                                    id: VirtualControlId(1),
                                    action: ActionId::new("fire").unwrap(),
                                    context: ActionContext::gameplay(),
                                    region,
                                    kind: VirtualControlKind::Button(Default::default()),
                                }],
                            },
                            &maps,
                            &mut actions,
                        )
                        .unwrap();
                }
            })
            .after(InputSet::RouteVirtualControls)
            .before(InputSet::CalibrateInput),
        )
        .unwrap();
        touch(&mut app, 7, Started, 120.);
        let fixed = step(&mut app);
        assert!(!fixed.just_pressed("fire") && !fixed.pressed("fire"));
    }
}
#[test]
fn touch_contribution_reaches_fixed_why() {
    let mut app = fixture(StickAnchorMode::Fixed);
    let world = app.world_mut().unwrap();
    let id = world
        .resource_mut::<InputCorrelationLedger>()
        .allocate()
        .unwrap();
    world.write_message(
        InputEdge::new(
            W,
            A,
            InputEdgeKind::Touch {
                id: 4,
                phase: Started,
                position: Vec2::new(120., 50.),
                force: None,
            },
        )
        .with_correlation(id),
    );
    assert!(step(&mut app).just_pressed("fire"));
    let record = app
        .world()
        .resource::<InputCorrelationLedger>()
        .records(id)
        .find(|r| r.contribution_id.is_some())
        .unwrap();
    let why = app
        .world()
        .resource::<InputCausalState>()
        .why(record.edge_id)
        .unwrap();
    assert_eq!(why.source_device, InputEventDevice::Touch);
    assert_eq!(why.consumed_by, InputConsumptionOwner::VirtualControls);
    assert!(why.fixed_action_emitted);
}

#[test]
fn earlier_viewport_change_preserves_layout_for_last_resize_in_batch() {
    let mut app = fixture(StickAnchorMode::Fixed);
    for geometry_revision in [0, 1] {
        send(
            &mut app,
            InputEdgeKind::Window(InputWindowEvent::ViewportMetricsChanged {
                geometry_revision,
                logical_width: 400.,
                logical_height: 100.,
                usable_min: [10., 0.],
                usable_max: [400., 100.],
            }),
        );
    }
    touch(&mut app, 2, Started, 120.);
    assert!(step(&mut app).just_pressed("fire"));
}
