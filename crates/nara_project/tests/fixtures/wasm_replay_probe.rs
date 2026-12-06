use std::error::Error;

use nara_app::{App, FixedTime};
use nara_core::{Vec2, Vec3};
use nara_input::{
    ActionState,
    replay::{
        CanonicalDigest, HeadlessReplayStep, RecordedActions, ReplayCausalEvent, ReplayLog,
        ReplayMetadata, ReplayObservation, ReplayQuantity, ReplaySample, run_headless_replay,
    },
};
use nara_physics2d::{Collider2d, ExternalImpulse2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d};
use nara_physics3d::{Collider3d, ExternalImpulse3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d};
use nara_scene::spatial::{Transform2d, Transform3d};

fn run(bytes: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let log = serde_json::from_slice(bytes)?;
    let mut app = App::new();
    app.add_plugins((Physics2dPlugin, Physics3dPlugin))?;
    let world = app.world_mut()?;
    let body_2d = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform2d::from_xy(0.0, 1.0),
        ))
        .id();
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(4.0, 0.5),
        },
        Transform2d::from_xy(0.0, -0.5),
    ));
    let body_3d = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_translation(Vec3::Y),
        ))
        .id();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::new(4.0, 0.5, 4.0),
        },
        Transform3d::from_translation(Vec3::NEG_Y * 0.5),
    ));
    let mut input = ActionState::default();
    let physics = nara_physics2d::PHYSICS_PROVENANCE;
    let metadata = ReplayMetadata {
        seed: Some(17),
        target_triple: Some(physics.target_triple.into()),
        build_profile: Some(physics.build_profile.into()),
        ..Default::default()
    };
    let actual: ReplayLog =
        run_headless_replay(&log, metadata, |entry| -> Result<_, Box<dyn Error>> {
            let mut events = Vec::new();
            entry.load_input(&mut input);
            // Exercise a guest that silently discards an edge unused by its simulation.
            if cfg!(target_arch = "wasm32") && input.just_pressed("drop-in-guest") {
                input = ActionState::default();
            }
            if input.button("push") {
                let world = app.world_mut()?;
                world.entity_mut(body_2d).insert(ExternalImpulse2d {
                    impulse: Vec2::X * 0.5,
                    ..Default::default()
                });
                world.entity_mut(body_3d).insert(ExternalImpulse3d {
                    impulse: Vec3::X * 0.5,
                    ..Default::default()
                });
                events.push(ReplayCausalEvent::new("push"));
            }
            app.step_fixed(entry.delta)?;
            let world = app.world();
            let position_2d = world
                .resource::<PhysicsWorld2d>()
                .body_pose(body_2d)
                .ok_or("missing 2D replay body")?
                .translation;
            let position_3d = world
                .resource::<PhysicsWorld3d>()
                .body_pose(body_3d)
                .ok_or("missing 3D replay body")?
                .translation;
            let mut digest = CanonicalDigest::new("nara.wasm-replay-fixture.v1");
            digest.push_vec2(position_2d)?;
            digest.push_vec3(position_3d)?;
            let quantities = vec![
                ReplayQuantity::new("position.2d", "m", position_2d),
                ReplayQuantity::new("position.3d", "m", position_3d),
            ];
            let time = world.resource::<FixedTime>();
            Ok(HeadlessReplayStep {
                tick: time.tick(),
                delta: time.delta(),
                actions: RecordedActions::from_state(&input),
                observation: ReplayObservation::new(
                    digest.finish(),
                    ReplaySample { events, quantities },
                ),
            })
        })?;
    Ok(serde_json::to_vec(&actual)?)
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let input = args.next().ok_or("missing input log")?;
    let output = args.next().ok_or("missing output log")?;
    std::fs::write(output, run(&std::fs::read(input)?)?)?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn nara_replay_run(input: &[u8]) -> Result<Vec<u8>, wasm_bindgen::JsError> {
    run(input).map_err(|error| wasm_bindgen::JsError::new(&error.to_string()))
}
