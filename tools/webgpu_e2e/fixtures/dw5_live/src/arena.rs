//! Identical fixed simulation on native and Wasm. Only the presentation observes cue emission.
use nara_app::{App, CoreStage, FixedTime};
use nara_ecs::{Res, ResMut, Resource, World};
use nara_input::{
    ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
    RecordedActions,
};
use nara_net::{
    NetError,
    input::{NaraInputPredictor, QUANTIZED_INPUT_LAYOUT_VERSION, QuantizedInputFrame as Input},
    participant::{AuthorityDomain, PortableParticipant},
    portable::PortableState,
    reelback::wire::SchemaTable,
    reelback_core::*,
    rollback::{NaraSimulation, PortableSetup, RollbackWorldRunner},
    rooms::ArenaHost,
    schema::{HostManifest, NetMode},
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const HOLD: u64 = 174;
pub const CUT: u64 = 180;
pub const END: u64 = 360;
const STEP: Duration = Duration::from_millis(16);
pub type Room<D> = ArenaHost<NaraSimulation<Input>, Input, D, NaraInputPredictor>;

#[derive(Debug, Serialize, Deserialize)]
pub enum Control {
    Correct,
    Hidden,
    Visible,
    Checkpoint {
        frame: u64,
        prefix: [u8; 32],
        digest: String,
    },
    Resumed,
    Complete {
        tick: u64,
        digest: String,
        prefix: [u8; 32],
    },
}

#[derive(Default, Clone, Copy, PartialEq, Resource, Serialize, Deserialize)]
pub struct Race {
    pub tick: u32,
    pub meters: [u32; 2],
}
fn race(actions: Res<FixedActionState>, mut state: ResMut<Race>) {
    for seat in 0..2 {
        let boost = actions
            .for_seat(InputSeatId::new(seat as u32))
            .pressed("boost");
        state.meters[seat] += 1 + if boost { 8 } else { 0 };
        #[cfg(target_arch = "wasm32")]
        if seat == 1 && state.tick == 0 && boost {
            crate::web::cue_emitted();
        }
    }
    state.tick += 1;
}
struct Track;
impl PortableParticipant for Track {
    fn section_id(&self) -> &'static str {
        "dw5.race"
    }
    fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
        Ok(serde_json::to_vec(world.resource::<Race>()).unwrap())
    }
    fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
        let race: Race = serde_json::from_slice(bytes)
            .map_err(|e| NetError::PortableCheckpoint(e.to_string()))?;
        world.insert_resource(race);
        Ok(())
    }
}
fn runner() -> Result<RollbackWorldRunner, NetError> {
    let mut app = App::new();
    app.insert_resource(FixedTime::new(STEP).unwrap())
        .unwrap()
        .add_plugins(InputPlugin)
        .unwrap()
        .init_resource::<Race>()
        .unwrap()
        .add_systems(CoreStage::FixedUpdate, race)
        .unwrap();
    let mut runner = RollbackWorldRunner::new(app)?;
    runner
        .register_resource::<Race>(Track.section_id(), |r, d| {
            d.push_u32(r.tick);
            for meters in r.meters {
                d.push_u32(meters);
            }
            Ok(())
        })?
        .register_portable(Track)?;
    Ok(runner)
}
pub fn manifest() -> HostManifest {
    HostManifest {
        mode: NetMode::Arena,
        fixed_dt_nanos: STEP.as_nanos() as u64,
        seed: 120,
        input_layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
        max_seats: 2,
        schema_fingerprint: SchemaTable::new().fingerprint(),
        content_digest: [1; 32],
        ai_nav_digest: [0; 32],
        dictionary_digest: [0; 32],
        quantization_version: 1,
        physics_backend_tag: 0,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}
pub fn room<D: TransportDriver>(driver: D, local_player: usize) -> Room<D> {
    let mut sim = NaraSimulation::new(runner().unwrap()).unwrap();
    sim.enable_portable(PortableSetup {
        manifest: manifest(),
        state: PortableState {
            match_id: 120,
            domain: AuthorityDomain::ArenaCommitted,
            delivered_through: 0,
            anchor: CheckpointAnchor {
                basis: Default::default(),
                running_prefix: [0; 32],
            },
            rng: [1; 4],
            identities: vec![],
        },
        limits: Default::default(),
        factory: Box::new(|_| runner()),
    })
    .unwrap();
    let cfg = RollbackConfig {
        mode: SessionMode::DeterministicRollback,
        player_count: 2,
        local_player,
        max_prediction: 12,
        max_input_delay: 2,
        initial_input_delay: 0,
        snapshot_capacity: 32,
        input_capacity: 64,
        settled_log_capacity: 384,
        digest_interval: 1,
        match_seed: manifest().seed,
        desync_policy: DesyncPolicy::Halt,
    };
    ArenaHost::new(
        sim,
        driver,
        NaraInputPredictor,
        Input::default(),
        cfg,
        manifest(),
        1100,
    )
    .unwrap()
}
pub fn input(player: u32, frame: u64) -> Input {
    let boost = if player == 0 {
        frame == 0 || (frame >= 4 && frame % 13 < 5) || frame == HOLD
    } else {
        frame % 11 < 4
    };
    if !boost {
        return Input::default();
    }
    let actions = RecordedActions::from_parts(
        [(
            InputSeatId::new(player),
            ActionId::new("boost").unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap();
    Input::from_recorded_actions(&actions, false, vec![]).unwrap()
}
pub fn send<D: TransportDriver>(room: &mut Room<D>, id: SessionId, msg: Control, now: Timestamp) {
    room.send_control(
        id,
        OutboundMessage::reliable_ordered(serde_json::to_vec(&msg).unwrap()),
    )
    .unwrap();
    room.flush(now);
}
pub fn digest<D: TransportDriver>(room: &Room<D>) -> String {
    let bytes = room
        .simulation()
        .unwrap()
        .runner()
        .canonical_digest()
        .unwrap();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub fn settle<D: TransportDriver>(room: &mut Room<D>) {
    room.settle_confirmed(|_| Ok(())).unwrap();
}
