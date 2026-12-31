use crate::arena::*;
use nara::{
    asset::web::{wasm_bindgen, wasm_bindgen_futures},
    audio::{
        AudioConfirmationPolicy, AudioCueIntent, AudioCueKey, AudioMixer, AudioRollbackReconciler,
        AudioSourceId, CueId,
    },
    prelude::*,
};
use nara_net::{
    drivers::BulkSnapshot,
    reelback_core::{
        AdvanceOutcome, ArenaRoomEvent, AuthRejectReason, BeforeFrame, CheckpointAnchor,
        CompletedTick, DisconnectReason, ReconnectPolicy, SessionId, Timestamp, TransportFaultKind,
    },
    rollback::RollbackFrameBudget,
    rooms::ArenaRosterPolicy,
};
use nara_net_web::{
    BrowserCandidate, BrowserConnectConfig, BrowserEndpoint, BrowserVisibility,
    BrowserVisibilityHandle, connect,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    error::Error,
};
use wasm_bindgen::closure::Closure;

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function settings() { return JSON.stringify(globalThis.__dw5.config); }
export function command() { return globalThis.__dw5.command; }
export function now_ms() { return performance.now(); }
export function report(data) { globalThis.__nara_e2e.state.live = JSON.parse(data); }
export function fail(message) { console.error(message); }
export function listen(fn) { document.addEventListener('visibilitychange', () => fn(document.hidden)); }
"#)]
extern "C" {
    fn settings() -> String;
    fn command() -> u32;
    fn now_ms() -> f64;
    fn report(data: &str);
    fn fail(message: &str);
    fn listen(callback: &Closure<dyn FnMut(bool)>);
}
fn now() -> Timestamp {
    Timestamp((now_ms() * 1000.) as u64)
}
thread_local! {
    static CLIENT: RefCell<Option<Client>> = const {RefCell::new(None)};
    static CUES: Cell<u32> = const {Cell::new(0)};
}
pub fn cue_emitted() {
    CUES.set(CUES.get() + 1);
}

#[derive(Deserialize)]
struct Config {
    url: String,
    pin: [u8; 32],
    token: [u8; 32],
}
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
enum Stage {
    Pin,
    Auth,
    Dial,
    Predict,
    Correct,
    Race,
    Parked,
    Hidden,
    Resume,
    Restored,
    Finish,
    Done,
}
type Live = Room<BrowserEndpoint>;
struct Client {
    config: Config,
    stage: Stage,
    room: Live,
    page: BrowserVisibility,
    attempt: Option<BrowserVisibilityHandle>,
    id: Option<SessionId>,
    pin_error: Option<u16>,
    auth_error: Option<u16>,
    retired: u32,
    remote: [bool; END as usize],
    correction: bool,
    replay: u64,
    resyncs: u32,
    hidden_at: f64,
    hidden_ms: f64,
    checkpoint: Option<Control>,
    snapshot: Option<BulkSnapshot>,
    chunks: u32,
    restored: Option<String>,
    prior: Option<String>,
    complete: Option<Control>,
    final_digest: Option<String>,
    max_steps: usize,
    max_replay: u64,
}
impl Config {
    fn ws(&self) -> bool {
        self.url.starts_with("ws:")
    }
    fn dial(&self, stage: Stage) -> (Live, BrowserVisibility) {
        let mut pin = self.pin;
        if stage == Stage::Pin || self.ws() {
            pin[0] ^= 1;
        }
        let wt = BrowserCandidate::WebTransport {
            url: self.url.replacen("ws:", "https:", 1),
            server_certificate_hashes: vec![pin],
        };
        let ws = BrowserCandidate::WebSocket {
            url: self.url.clone(),
        };
        let mut ticket = self.token;
        if stage == Stage::Auth {
            ticket[0] ^= 1;
        }
        let candidates = match (self.ws(), stage) {
            (true, Stage::Auth) => vec![ws],
            (true, Stage::Dial) => vec![wt, ws],
            _ => vec![wt],
        };
        let mut config =
            BrowserConnectConfig::new(candidates, manifest().auth_payload(&ticket).unwrap());
        config.reconnect = ReconnectPolicy::no_reconnect();
        config.hidden_resync_threshold_us = 250_000;
        let (driver, page) = connect(config).unwrap();
        (room(driver, 1), page)
    }
}
impl Client {
    fn new() -> Self {
        let config: Config = serde_json::from_str(&settings()).unwrap();
        let stage = if config.ws() { Stage::Auth } else { Stage::Pin };
        let (room, page) = config.dial(stage);
        Self {
            config,
            stage,
            room,
            page,
            attempt: None,
            id: None,
            pin_error: None,
            auth_error: None,
            retired: 0,
            remote: [false; END as usize],
            correction: false,
            replay: 0,
            resyncs: 0,
            hidden_at: 0.,
            hidden_ms: 0.,
            checkpoint: None,
            snapshot: None,
            chunks: 0,
            restored: None,
            prior: None,
            complete: None,
            final_digest: None,
            max_steps: 0,
            max_replay: 0,
        }
    }
    fn send(&mut self, msg: Control) {
        send(&mut self.room, self.id.unwrap(), msg, now());
    }
    fn visibility(&mut self, hidden: bool) {
        let handle = self.page.active().unwrap();
        handle.set_visibility(hidden, now());
        match (self.stage, hidden) {
            (Stage::Parked, true) => {
                self.hidden_at = now_ms();
                self.stage = Stage::Hidden;
                self.send(Control::Hidden);
            }
            (Stage::Hidden, false) => {
                self.hidden_ms = now_ms() - self.hidden_at;
                assert!(handle.take_foreground_resync_needed());
                assert!(!handle.take_foreground_resync_needed());
                self.resyncs += 1;
                self.stage = Stage::Resume;
                self.send(Control::Visible);
            }
            _ => panic!("unexpected visibility change {:?} {hidden}", self.stage),
        }
    }
    // One poll and at most four live steps per presentation. The browser leads by six
    // speculative frames at the visibility barrier. The host settles those inputs only
    // after receiving Hidden, so no fabricated remote inputs enter the checkpoint.
    fn pump(&mut self) {
        if matches!(self.stage, Stage::Done | Stage::Hidden) {
            return;
        }
        let mut budget = RollbackFrameBudget::default().begin(now());
        let poll = self.room.poll_paced(&mut budget, now).unwrap();
        if self.resyncs > 0 {
            assert!(
                !self.page.take_foreground_resync_needed(),
                "duplicate foreground resync"
            );
        }
        if self.attempt.as_ref().is_some_and(|h| !h.is_active()) {
            self.retired += 1;
            self.attempt = None;
        }
        if self.attempt.is_none() {
            self.attempt = self.page.active();
        }
        for event in poll.events {
            match event {
                ArenaRoomEvent::PeerDisconnected { reason, .. } => {
                    let next = match (self.stage, reason) {
                        (
                            Stage::Pin,
                            DisconnectReason::TransportFault(TransportFaultKind::ConnectFailed),
                        ) => {
                            self.pin_error = Some(reason.wire_code());
                            Stage::Auth
                        }
                        (
                            Stage::Auth,
                            DisconnectReason::AuthRejected(AuthRejectReason::Custom(401)),
                        ) => {
                            self.auth_error = Some(reason.wire_code());
                            Stage::Dial
                        }
                        _ => panic!("unexpected disconnect {:?} {reason:?}", self.stage),
                    };
                    assert!(self.attempt.is_none());
                    self.stage = next;
                    (self.room, self.page) = self.config.dial(next);
                    return;
                }
                ArenaRoomEvent::PeerConnected { session_id, .. } => {
                    assert_eq!(self.stage, Stage::Dial);
                    assert_eq!(self.retired, 2);
                    self.room
                        .bind_peer_player(session_id, 0, &manifest())
                        .unwrap();
                    self.id = Some(session_id);
                    self.stage = Stage::Predict;
                }
                ArenaRoomEvent::RemoteInputReceived {
                    frame,
                    mispredicted,
                    ..
                } => {
                    if frame.get() == 0 && mispredicted {
                        self.correction = true;
                    }
                    self.remote[frame.get() as usize] = true;
                }
                other => panic!("browser event {other:?}"),
            }
        }
        for m in poll.control {
            let msg = serde_json::from_slice(&m.payload).unwrap();
            match msg {
                Control::Checkpoint { .. } if self.stage == Stage::Resume => {
                    assert!(self.checkpoint.replace(msg).is_none())
                }
                Control::Complete { .. } if self.stage == Stage::Finish => {
                    assert!(self.complete.replace(msg).is_none())
                }
                _ => panic!("unexpected message {msg:?}"),
            }
        }
        assert!(poll.bulk.len() <= 4);
        for m in poll.bulk {
            assert_eq!(self.stage, Stage::Resume);
            self.chunks += 1;
            if let Some(snapshot) = self.room.receive_bulk(&m).unwrap() {
                assert!(self.snapshot.replace(snapshot).is_none());
            }
        }
        if self.snapshot.is_some() && self.checkpoint.is_some() {
            self.resume();
        }
        let frame = self.room.session().current_frame().get();
        match self.stage {
            Stage::Predict if frame == 1 && command() >= 2 => {
                self.send(Control::Correct);
                self.stage = Stage::Correct;
            }
            Stage::Correct if frame == 2 && command() >= 3 => self.stage = Stage::Race,
            Stage::Restored if command() >= 4 => {
                // Send the final remote input before our final advance so both frontiers settle at 359.
                self.room.increase_input_delay(1).unwrap();
                self.send(Control::Resumed);
                self.stage = Stage::Finish;
            }
            _ => {}
        }
        let limit = match self.stage {
            Stage::Predict => 1,
            Stage::Correct if self.correction => 2,
            Stage::Race => CUT,
            Stage::Finish => {
                if self.remote[END as usize - 1] {
                    END
                } else {
                    END - 1
                }
            }
            _ => return,
        };
        while self.room.session().current_frame().get() < limit {
            let s = self.room.session();
            let target = s.current_frame().get() + u64::from(s.input_delay());
            let result = self
                .room
                .advance_paced(&mut budget, now, || input(1, target))
                .unwrap();
            if !matches!(result, Some(AdvanceOutcome::Advanced { .. })) {
                break;
            }
            settle(&mut self.room);
        }
        self.max_steps = self.max_steps.max(budget.metrics().live_steps);
        self.max_replay = self.max_replay.max(budget.metrics().replay_steps);
        self.replay += budget.metrics().replay_steps;
        let s = self.room.session();
        if self.stage == Stage::Race
            && s.current_frame() == BeforeFrame(CUT)
            && self.remote[HOLD as usize - 1]
        {
            self.stage = Stage::Parked;
        }
        if s.current_frame() == BeforeFrame(END)
            && let Some(Control::Complete {
                tick,
                digest: expected,
                prefix,
            }) = &self.complete
        {
            assert_eq!(*tick, END - 1);
            assert_eq!(s.frontier().committed(), Some(CompletedTick(*tick)));
            assert_eq!(s.settled_log().running_prefix(), *prefix);
            let local = digest(&self.room);
            assert_eq!(&local, expected);
            self.final_digest = Some(local);
            self.stage = Stage::Done;
        }
    }
    fn resume(&mut self) {
        let Some(Control::Checkpoint {
            frame,
            prefix,
            digest: expected,
        }) = self.checkpoint.take()
        else {
            unreachable!()
        };
        let snapshot = self.snapshot.take().unwrap();
        assert_eq!(frame, CUT);
        assert_eq!(snapshot.anchor.transfer_id, 1);
        self.prior = Some(digest(&self.room));
        let policy = ArenaRosterPolicy {
            reserved_players: 2,
            frame: BeforeFrame(frame),
            anchor: CheckpointAnchor {
                basis: self.room.session().basis(),
                running_prefix: prefix,
            },
            bridge: vec![],
            delivered_through: frame,
        };
        let cut = self.room.resume_bulk(&snapshot, &policy).unwrap();
        assert_eq!(cut, policy.frame);
        assert_eq!(self.room.bulk_reservations(self.id.unwrap()), (0, 0));
        let local = digest(&self.room);
        assert_eq!(local, expected);
        self.restored = Some(local);
        self.stage = Stage::Restored;
    }
}

#[derive(Resource)]
struct Sound(Handle<AudioClip>);
#[derive(Component)]
struct Racer(usize, f32);
fn step(
    sound: Res<Sound>,
    mut mixer: ResMut<AudioMixer>,
    clips: Res<Assets<AudioClip>>,
    mut ledger: ResMut<AudioRollbackReconciler>,
    mut pieces: Query<(&Racer, &mut Transform)>,
) {
    if command() == 0 {
        return;
    }
    CLIENT.with_borrow_mut(|slot| {
        let client = slot.get_or_insert_with(Client::new);
        let prior = CUES.get();
        client.pump();
        let sim = client.room.simulation().unwrap();
        let race = sim.runner().app().world().resource::<Race>();
        let key = AudioCueKey {
            sim_tick: 1,
            source: AudioSourceId(1),
            cue: CueId(1),
        };
        if CUES.get() != prior {
            assert_eq!(CUES.get(), prior + 1);
            let intent = AudioCueIntent::new(
                key,
                sound.0,
                AudioConfirmationPolicy::Speculative {
                    grace_frames: 0,
                    fade_frames: 64,
                },
            );
            ledger
                .begin_replay_batch(1, 1, sim.restore_generation())
                .unwrap();
            ledger.record_tick_cues(1, &[intent]).unwrap();
            ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
            if prior == 1 {
                assert!(client.replay > 0 && client.correction);
                assert_eq!(
                    client.room.session().frontier().committed(),
                    Some(CompletedTick(0))
                );
                ledger.settle_confirmed(1, &mut mixer, &clips).unwrap();
            }
        }
        for (r, mut t) in &mut pieces {
            t.translation.x = -427. + ((race.meters[r.0] * 22) % 860) as f32 + r.1;
        }
        client.publish(race, &ledger, key);
    });
}

impl Client {
    fn publish(&self, race: &Race, ledger: &AudioRollbackReconciler, key: AudioCueKey) {
        let stats = ledger.snapshot();
        let s = self.room.session();
        let proof = json!({
            "stage": self.stage, "tick": race.tick, "meters": race.meters,
            "committed": s.frontier().committed().map(|v| v.get()),
            "pinError": self.pin_error, "authError": self.auth_error, "retired": self.retired,
            "mispredicted": self.correction, "replaySteps": self.replay,
            "maxSteps": self.max_steps, "maxReplay": self.max_replay,
            "digest": self.final_digest,
            "prefix": self.final_digest.as_ref().map(|_| s.settled_log().running_prefix()),
            "resync": {
                "count": self.resyncs, "hiddenMs": self.hidden_ms, "chunks": self.chunks,
                "prior": self.prior, "digest": self.restored,
            },
            "audio": {
                "emissions": CUES.get(), "admissions": stats.admissions,
                "physicalStarts": ledger.physical_starts(key), "deduplicated": stats.deduplicated,
                "duplicateStarts": stats.duplicate_starts, "confirmed": stats.confirmed_tick,
            }
        });
        report(&proof.to_string());
    }
}

fn draw(world: &mut World) {
    let mut camera = Camera::flat_2d();
    if let CameraProjection::Orthographic { height, .. } = &mut camera.projection {
        *height = 720.;
    }
    world.spawn(camera);
    let mut rect = |x: f32, y: f32, w: f32, h: f32, color: Color, layer: i32| {
        let mut t = Transform::from_xy(x, y);
        t.translation.z = layer as f32;
        world.spawn((t, Sprite::from_color(Vec2::new(w, h), color)));
    };
    rect(0., 0., 1280., 720., Color::rgb(0.025, 0.04, 0.075), 0);
    for y in [110., -110.] {
        rect(0., y, 1120., 180., Color::rgb(0.07, 0.11, 0.17), 1);
        for i in -13..=13 {
            rect(i as f32 * 40., y, 1., 180., Color::rgb(0.12, 0.18, 0.25), 2);
            rect(i as f32 * 40., y, 18., 3., Color::rgb(0.28, 0.38, 0.48), 3);
        }
        for i in 0..18 {
            rect(
                504. + (i % 2) as f32 * 10.,
                y - 85. + i as f32 * 10.,
                10.,
                10.,
                Color::rgb(0.72, 0.78, 0.86),
                3,
            );
        }
    }
    for (seat, color) in [Color::rgb(1., 0.56, 0.15), Color::rgb(0.08, 0.86, 0.88)]
        .into_iter()
        .enumerate()
    {
        let y = 110. - seat as f32 * 220.;
        for (x, dy, w, h, c, z) in [
            (-42., 0., 54., 6., color, 4),
            (-20., 0., 30., 52., color, 5),
            (4., 0., 48., 34., color, 5),
            (32., 0., 13., 16., color, 5),
            (0., 0., 22., 20., Color::rgb(0.06, 0.11, 0.22), 6),
            (7., 0., 5., 14., Color::rgb(0.8, 0.98, 1.), 7),
        ] {
            let mut t = Transform::from_xy(x - 427., y + dy);
            t.translation.z = z as f32;
            world.spawn((Racer(seat, x), t, Sprite::from_color(Vec2::new(w, h), c)));
        }
    }
}
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    std::panic::set_hook(Box::new(|p| fail(&p.to_string())));
    async {
        let mut app = crate::boot::app(DefaultPlugins::new("DW5")).await?;
        let world = app.world_mut()?;
        draw(world);
        let sound = add_asset(world, AudioClip::from_bytes(include_bytes!("pickup.wav"))?)?;
        world.insert_resource(Sound(sound));
        let callback = Closure::wrap(Box::new(|hidden: bool| {
            CLIENT.with_borrow_mut(|c| {
                if let Some(c) = c {
                    c.visibility(hidden)
                }
            })
        }) as Box<dyn FnMut(bool)>);
        listen(&callback);
        callback.forget();
        app.add_systems(Update, step)?;
        app.run()?;
        Ok::<(), Box<dyn Error>>(())
    }
    .await
    .map_err(|e| wasm_bindgen::JsValue::from_str(&e.to_string()))
}
