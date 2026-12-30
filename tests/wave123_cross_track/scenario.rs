use super::{ai, portable};
use nara_ai::{AiPlugin, AiSet, NavSpatialBridge2dPlugin};
use nara_animation::{KeyframeValue, timeline::*};
use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_asset::allocate_anonymous_handle;
use nara_camera_rig::{CameraBrain, CameraRigPlugin, VirtualCamera};
use nara_core::{AssetId, Vec2, ViewportRect};
use nara_ecs::{Entity, IntoScheduleConfigs, World};
use nara_input::{
    ActionMapBuilder, ActionMaps, ButtonTransitionPhase, FixedActionState, InputEdge,
    InputEdgeKind, InputPlugin, InputSeatId, KeyCode, RecordedActions,
};
use nara_nav::{Nav2dPlugin, NavAgent2d, NavMesh2dQuery, NavObstacle2d};
use nara_nav_bake::{NavBake2dInput, NavBake2dSettings, bake_nav_mesh_2d};
use nara_net::{
    input::QuantizedInputFrame,
    reelback_core::EntityKey,
    rollback::{RollbackAdmissionPolicy, RollbackIdentity, RollbackLocal, RollbackWorldRunner},
};
use nara_scene::{
    DespawnAfter, EntityIdentity,
    spatial::{SpatialPlugin, Transform},
};
use std::{num::NonZeroU32, sync::Arc, time::Duration};

pub const DT: Duration = Duration::from_nanos(16_666_667);
pub const TICKS: u64 = 360;
pub const SEED: u64 = 0x123_cafe;
pub const TOGGLE_FRAME: u64 = 34;
pub const START: Vec2 = Vec2::new(2.5, 5.5);
pub const PASSAGE: Vec2 = Vec2::new(8.5, 5.5);
pub const GOAL: Vec2 = Vec2::new(13.5, 5.5);
pub const DETOUR: Vec2 = Vec2::new(13.5, 9.5);

pub fn inputs() -> Vec<[QuantizedInputFrame; 3]> {
    let bindings = [
        ("move", KeyCode::KeyD),
        ("override", KeyCode::KeyO),
        ("vault", KeyCode::KeyV),
    ];
    let mut maps = ActionMaps::default();
    for (index, (action, key)) in bindings.into_iter().enumerate() {
        let mut builder = ActionMapBuilder::gameplay();
        builder.bind_key(action, key).unwrap();
        maps.insert(InputSeatId::new(index as u32), builder.build().unwrap())
            .unwrap();
    }
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    app.insert_resource(maps).unwrap();
    let mut held = [false; 3];
    (0..=TICKS)
        .map(|frame| {
            let states = [
                (18..45).contains(&frame) || (152..181).contains(&frame),
                (74..82).contains(&frame) || (202..209).contains(&frame),
                frame == TOGGLE_FRAME,
            ];
            for (index, (_, key)) in bindings.into_iter().enumerate() {
                if held[index] != states[index] {
                    let phase = if states[index] {
                        ButtonTransitionPhase::Pressed
                    } else {
                        ButtonTransitionPhase::Released
                    };
                    let mut edge = InputEdge::primary(InputEdgeKind::Key { key, phase });
                    edge.seat = InputSeatId::new(index as u32);
                    app.world_mut().unwrap().write_message(edge).unwrap();
                }
            }
            held = states;
            assert_eq!(app.update_with_delta(DT).unwrap().status.fixed_steps, 1);
            let snapshot = RecordedActions::from_state(app.world().resource::<FixedActionState>());
            std::array::from_fn(|index| {
                QuantizedInputFrame::from_recorded_actions(
                    &snapshot.for_seat(InputSeatId::new(index as u32)),
                    false,
                    vec![],
                )
                .unwrap()
            })
        })
        .collect()
}

pub fn cue_asset(index: u8) -> AssetId {
    AssetId::try_from_bytes([index; 16]).unwrap()
}

fn cue(frame: u32, index: u8) -> AudioCueMarker {
    AudioCueMarker {
        time_secs: frame as f32 / 60.,
        clip: cue_asset(index),
        bus: "sfx".into(),
        volume: 0.5,
        pitch: 1.,
        target: TimelineTarget::SelfEntity,
    }
}

fn timelines() -> [TimelineAsset; 2] {
    let main = TimelineAsset::new(
        4.,
        vec![
            TimelineTrack::Property {
                target: TimelineTarget::Named("vault".into()),
                component_type: "nara.Transform".into(),
                field_path: "translation.x".into(),
                keyframes: [(0., 8.5), (1.5, 8.75)]
                    .map(|(time_secs, value)| TimelineKeyframe {
                        time_secs,
                        value: KeyframeValue::F32(value),
                        interpolation: TimelineInterpolation::Linear,
                    })
                    .into(),
            },
            TimelineTrack::AudioCue {
                markers: vec![cue(36, 1), cue(37, 3), cue(150, 4)],
            },
            TimelineTrack::CameraCut {
                markers: vec![
                    CameraCutMarker {
                        time_secs: 30. / 60.,
                        camera: TimelineTarget::Named("anchor".into()),
                        blend_secs: 0.45,
                    },
                    CameraCutMarker {
                        time_secs: 150. / 60.,
                        camera: TimelineTarget::Named("vault".into()),
                        blend_secs: 0.,
                    },
                ],
            },
        ],
    )
    .unwrap();
    let alarm = TimelineAsset::new(
        1.,
        vec![TimelineTrack::AudioCue {
            markers: vec![cue(36, 2)],
        }],
    )
    .unwrap();
    [main, alarm].map(|asset| TimelineAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap())
}

#[derive(Clone, Copy)]
pub struct Entities {
    pub timeline: Entity,
    pub guard: Entity,
    pub anchor: Entity,
    pub gate: Entity,
    pub alarm: Entity,
    pub timer: Entity,
    pub mover: Entity,
}

pub fn entities(world: &World) -> Entities {
    let mut entities = [Entity::PLACEHOLDER; 7];
    for row in world
        .archetypes()
        .iter()
        .flat_map(|archetype| archetype.entities())
    {
        if let Some(identity) = world.get::<RollbackIdentity>(row.id()) {
            entities[(identity.0.network_id.get() - 1) as usize] = row.id();
        }
    }
    let [timeline, guard, anchor, gate, alarm, timer, mover] = entities;
    Entities {
        timeline,
        guard,
        anchor,
        gate,
        alarm,
        timer,
        mover,
    }
}

#[derive(Clone, Copy)]
pub enum Fault {
    None,
    Timeline,
    Nav,
}

pub fn build(candidate: bool, presentation: bool, fault: Fault) -> RollbackWorldRunner {
    let mut handles = [
        allocate_anonymous_handle().unwrap(),
        allocate_anonymous_handle().unwrap(),
    ];
    if candidate {
        handles.reverse();
    }
    let mut app = App::new();
    app.add_plugins((
        InputPlugin,
        SpatialPlugin,
        Nav2dPlugin,
        AiPlugin,
        NavSpatialBridge2dPlugin,
        StrictTimelinePlugin::new(handles.into_iter().zip(timelines())),
    ))
    .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    app.insert_resource(ai::runtime()).unwrap();
    let nav = bake_nav_mesh_2d(
        NavBake2dInput::from_solid_grid(16, 12, 1., Vec2::ZERO, |x, y| {
            (6..=10).contains(&x) && !matches!(y, 5 | 9)
        })
        .unwrap(),
        NavBake2dSettings { agent_radius: 0. },
    )
    .unwrap();
    if presentation {
        app.add_plugin(nara_render_2d::FlatViewPlugin).unwrap();
        app.add_plugin(CameraRigPlugin).unwrap();
    }
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh2dQuery::new(Arc::new(nav)).unwrap());
    for index in if candidate {
        [6, 4, 5, 2, 1, 7, 3]
    } else {
        [1, 2, 3, 4, 5, 6, 7]
    } {
        let identity = RollbackIdentity(EntityKey::try_from_raw(index, 1).unwrap());
        world.spawn((identity, identity.spatial_identity(), Transform::IDENTITY));
    }
    let actors = entities(world);
    world.entity_mut(actors.guard).insert((
        Transform::from_translation(START.extend(0.)),
        NavAgent2d::autonomous(GOAL)
            .with_speed(1.)
            .with_radius(0.125),
        ai::guard(),
    ));
    world
        .entity_mut(actors.anchor)
        .insert(Transform::from_xy(12., 5.));
    world.entity_mut(actors.gate).insert((
        Transform::from_translation(PASSAGE.extend(0.)),
        NavObstacle2d::rectangle(Vec2::new(0.45, 0.55))
            .with_carve(true)
            .with_avoid(false)
            .with_enabled(false),
    ));
    world
        .entity_mut(actors.timer)
        .insert(DespawnAfter::new(DT * 300).with_fixed_time(true));
    if presentation {
        let mut camera = nara_render_2d::Camera::flat_2d();
        camera.viewport = ViewportRect::new(0, 0, 128, 128);
        world.spawn((
            RollbackLocal,
            camera,
            CameraBrain::default(),
            Transform::from_xy(-4., 2.),
        ));
        let initial = VirtualCamera {
            priority: 0,
            ..Default::default()
        };
        world.spawn((RollbackLocal, initial, Transform::from_xy(-4., 2.)));
        let anchor_shot = VirtualCamera {
            priority: -1,
            ..Default::default()
        };
        world.entity_mut(actors.anchor).insert(anchor_shot);
        let gate_shot = VirtualCamera {
            priority: -2,
            ..Default::default()
        };
        world.entity_mut(actors.gate).insert(gate_shot);
    }
    if !candidate {
        let mut main = TimelinePlayer::new_fixed(handles[0], 1);
        main.pause();
        let mut alarm = TimelinePlayer::new_fixed(handles[1], 1);
        alarm.pause();
        let anchor = world.get::<EntityIdentity>(actors.anchor).unwrap().0;
        world.entity_mut(actors.timeline).insert((
            main,
            TimelineBindings {
                named: [
                    ("vault".into(), actors.gate),
                    ("anchor".into(), actors.anchor),
                ]
                .into(),
                entities: [(anchor, actors.anchor)].into(),
            },
        ));
        world.entity_mut(actors.alarm).insert(alarm);
    }
    app.add_systems(
        CoreStage::FixedUpdate,
        (
            (move |world: &mut World| {
                let input = world.resource::<FixedActionState>();
                let toggle = input.for_seat(InputSeatId::new(2)).just_pressed("vault");
                let move_player = input.for_seat(InputSeatId::new(0)).pressed("move");
                if move_player {
                    world
                        .get_mut::<Transform>(actors.mover)
                        .unwrap()
                        .translation
                        .x += 0.125;
                }
                if toggle {
                    let mut obstacle = world.get_mut::<NavObstacle2d>(actors.gate).unwrap();
                    obstacle.enabled = !obstacle.enabled;
                    world
                        .get_mut::<TimelinePlayer>(actors.alarm)
                        .unwrap()
                        .seek_to(0.75, TimelineSeek::Silent);
                }
            })
            .in_set(FixedSimSet::NavPlan)
            .before(nara_nav::Nav2dUpdateSet),
            (move |world: &mut World| ai::rebuild(world, actors))
                .after(FixedSimSet::NavPlan)
                .before(AiSet),
            (move |world: &mut World| ai::command(world, actors))
                .in_set(FixedSimSet::GameplayIntent),
            (move |world: &mut World| {
                if world.resource::<FixedTime>().tick() == 137 {
                    match fault {
                        Fault::None => {}
                        Fault::Timeline => world
                            .get_mut::<TimelinePlayer>(actors.timeline)
                            .unwrap()
                            .set_fixed_rate(1, NonZeroU32::new(2).unwrap()),
                        Fault::Nav => {
                            world.get_mut::<NavAgent2d>(actors.guard).unwrap().speed = 0.75
                        }
                    }
                }
            })
            .after(FixedSimSet::AnimationSample),
        ),
    )
    .unwrap();
    let mut runner =
        RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict).unwrap();
    runner
        .register_portable(portable::Timeline(handles))
        .unwrap();
    runner.register_portable(portable::Ai).unwrap();
    runner
        .register_settlement(ai::PublishAi::default())
        .unwrap();
    assert!(
        runner.coverage_audit().is_portable_ready(),
        "{:?}",
        runner.coverage_audit()
    );
    runner
}
