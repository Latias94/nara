//! CPU-only differential model. Symbolic counters never depend on process allocation order.
use crate::*;
use LifecycleEvent as Event;
use PresentationRejection as Reject;
use std::num::NonZeroU64;
const W: WindowId = WindowId::PRIMARY;
const OTHER: WindowId = WindowId::new(42);
const BASE_SEED: u64 = 0x4E41_5241_0113_0001;
const SEQUENCES: u64 = 512;
const EVENTS_PER_SEQUENCE: usize = 256;
struct SequenceRng(u64);
impl SequenceRng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn choose(&mut self, count: usize) -> usize {
        (self.next() % count as u64) as usize
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum Op {
    Resume,
    Suspend,
    Resize,
    Acquire,
    SurfaceLost,
    DeviceLost,
    Recover,
    Close,
    Background,
    Foreground,
    ResizeZero,
    Scale,
    Safe,
    Overlay,
    KeyboardResize,
    Focus,
    Blur,
    Present,
    Discard,
    Occlude,
    Unocclude,
    Interrupt,
    AudioResume,
    Memory,
    Success,
    Fail,
    StaleSuccess,
    StalePresent,
    TouchStart,
    TouchCancel,
    ImeBegin,
    ImeCommit,
    Disconnect,
    Clock,
    Duplicate,
    AudioLoss,
}
use Op::*;
const OPS: [Op; 36] = [
    Resume,
    Suspend,
    Resize,
    Acquire,
    SurfaceLost,
    DeviceLost,
    Recover,
    Close,
    Background,
    Foreground,
    ResizeZero,
    Scale,
    Safe,
    Overlay,
    KeyboardResize,
    Focus,
    Blur,
    Present,
    Discard,
    Occlude,
    Unocclude,
    Interrupt,
    AudioResume,
    Memory,
    Success,
    Fail,
    StaleSuccess,
    StalePresent,
    TouchStart,
    TouchCancel,
    ImeBegin,
    ImeCommit,
    Disconnect,
    Clock,
    Duplicate,
    AudioLoss,
];
#[derive(Debug, Clone, Copy)]
struct Action {
    op: Op,
    stale: bool,
    value: u64,
}
impl Action {
    fn new(op: Op, value: u64) -> Self {
        Self {
            op,
            stale: false,
            value,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ready,
    Retiring,
    Timer(u64),
    Pending(u64),
    Exhausted,
    Interrupted,
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unit {
    state: State,
    version: u64,
    attempts: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    window: u64,
    binding: u64,
    geometry: u64,
    gpu: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    active: bool,
    closed: bool,
    hidden: bool,
    zero: bool,
    focused: bool,
    geometry: u64,
    units: [Unit; 4],
    contact: bool,
    ime: bool,
    pointer: bool,
    requests: [usize; 4],
    installs: usize,
    presents: u64,
    commits: u64,
    cancels: usize,
}
const S: usize = 0;
const G: usize = 1;
const B: usize = 2;
const A: usize = 3;
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Effects {
    requests: [usize; 4],
    installs: usize,
    retired: [usize; 4],
    trim: usize,
    discarded: usize,
}
#[derive(Clone)]
struct Reference {
    snap: Snapshot,
    now: u64,
    shape: (Op, u64),
    held: Option<Identity>,
    consumed: Option<u64>,
    live: bool,
    acquired: u64,
    discarded: u64,
}
impl Reference {
    fn new() -> Self {
        Self {
            snap: Snapshot {
                active: true,
                closed: false,
                hidden: false,
                zero: false,
                focused: true,
                geometry: 1,
                units: [Unit {
                    state: State::Ready,
                    version: 1,
                    attempts: 0,
                }; 4],
                contact: false,
                ime: false,
                pointer: false,
                requests: [0; 4],
                installs: 0,
                presents: 0,
                commits: 0,
                cancels: 0,
            },
            now: 0,
            shape: (Resize, 0),
            held: None,
            consumed: None,
            live: false,
            acquired: 0,
            discarded: 0,
        }
    }
    fn id(&self) -> Identity {
        Identity {
            window: 1,
            binding: self.snap.units[S].version,
            geometry: self.snap.geometry,
            gpu: self.snap.units[G].version,
        }
    }
    fn drawable(&self) -> Result<(), Reject> {
        let s = &self.snap;
        if s.closed {
            Err(Reject::Closing)
        } else if !s.active {
            Err(Reject::Suspended)
        } else if s.units[G].state != State::Ready {
            Err(Reject::Gpu)
        } else if s.hidden || s.zero || s.units[S].state != State::Ready {
            Err(Reject::NotDrawable)
        } else {
            Ok(())
        }
    }
    fn acquire(&mut self) -> Result<Identity, Reject> {
        self.drawable()?;
        if self.live {
            return Err(Reject::Busy);
        }
        self.held = Some(self.id());
        self.live = true;
        self.acquired += 1;
        Ok(self.id())
    }
    // A symbolic serial is assigned only after a successful borrow. The
    // reference owns its own consumption and ordering history.
    fn present(&mut self, identity: Identity, sequence: u64) -> Result<(), Reject> {
        self.drawable()?;
        let id = self.id();
        if identity.window != id.window {
            return Err(Reject::Window);
        }
        if identity.gpu != id.gpu {
            return Err(Reject::Gpu);
        }
        if identity.binding != id.binding {
            return Err(Reject::Binding);
        }
        if identity.geometry != id.geometry {
            return Err(Reject::Geometry);
        }
        if self.consumed == Some(self.acquired) {
            return Err(Reject::Duplicate);
        }
        if !self.live || self.held != Some(identity) {
            return Err(Reject::Discarded);
        }
        if sequence <= self.snap.presents {
            return Err(Reject::Order);
        }
        self.live = false;
        self.consumed = Some(self.acquired);
        self.snap.presents = sequence;
        self.snap.units[S].attempts = 0;
        self.snap.units[G].attempts = 0;
        Ok(())
    }
    fn drop_frame(&mut self) {
        if self.live {
            self.discarded += 1;
            self.live = false;
        }
    }
    fn revoke(&mut self, ime: bool) {
        self.snap.cancels += usize::from(self.snap.contact);
        self.snap.contact = false;
        self.snap.pointer = false;
        if ime {
            self.snap.ime = false;
        }
    }
    fn eligible(&self, i: usize) -> bool {
        let s = &self.snap;
        s.active
            && !s.closed
            && (i != S || (!s.hidden && !s.zero))
            && (!matches!(i, S | B) || s.units[G].state == State::Ready)
    }
    fn backoff(&mut self, i: usize) {
        // This is deliberately independent of the production delay table.
        let waits: &[u64] = match i {
            G => &[100, 250, 500, 1000],
            A => &[100, 250, 500],
            _ => &[16, 32, 64, 128, 256, 512],
        };
        let u = &mut self.snap.units[i];
        u.state = waits
            .get(u.attempts as usize)
            .map_or(State::Exhausted, |delay| State::Timer(self.now + delay));
    }
    fn tick(&mut self, ms: u64, e: &mut Effects) {
        for i in 0..4 {
            if self.snap.units[i].state == State::Retiring {
                self.backoff(i);
            }
        }
        self.now += ms;
        for i in 0..4 {
            if let State::Timer(at) = self.snap.units[i].state
                && at <= self.now
                && self.eligible(i)
            {
                self.snap.units[i].state = State::Pending(if matches!(i, S | B) {
                    self.snap.units[G].version
                } else {
                    0
                });
                self.snap.units[i].attempts += 1;
                e.requests[i] += 1;
                self.snap.requests[i] += 1;
            }
        }
    }
    fn finish(&mut self, i: usize, ok: bool, e: &mut Effects) {
        let State::Pending(source) = self.snap.units[i].state else {
            return;
        };
        if !ok {
            self.backoff(i);
            return;
        }
        if !self.eligible(i) || (matches!(i, S | B) && source != self.snap.units[G].version) {
            self.snap.units[i].state = State::Retiring;
            e.discarded += 1;
            return;
        }
        self.snap.units[i].state = State::Ready;
        self.snap.units[i].version += 1;
        e.installs += 1;
        self.snap.installs += 1;
    }
    fn lose(&mut self, i: usize, e: &mut Effects) {
        if matches!(self.snap.units[i].state, State::Ready | State::Interrupted) {
            self.snap.units[i].state = State::Retiring;
            e.retired[i] += 1;
            if i == S {
                self.drop_frame();
                self.revoke(true);
            }
        }
    }
    fn step(&mut self, a: Action) -> Effects {
        let mut e = Effects::default();
        let op = a.op;
        if self.snap.closed {
            if matches!(op, StaleSuccess) {
                e.discarded += 1;
            }
            return e;
        }
        if a.stale {
            if op == StaleSuccess {
                e.discarded += 1;
            }
            return e;
        }
        match op {
            Resume | Foreground => self.snap.active = true,
            Suspend | Background => {
                self.snap.active = false;
                self.drop_frame();
                self.revoke(true);
            }
            Resize | Scale | ResizeZero | Safe | Overlay | KeyboardResize => {
                let key = (op, a.value);
                if self.shape != key {
                    self.shape = key;
                    self.snap.zero = op == ResizeZero;
                    self.snap.geometry += 1;
                    self.drop_frame();
                    self.revoke(false);
                }
            }
            Focus => self.snap.focused = true,
            Blur => {
                self.snap.focused = false;
                self.revoke(true);
            }
            Occlude => {
                self.snap.hidden = true;
                self.drop_frame();
            }
            Unocclude => self.snap.hidden = false,
            Acquire => {
                let _ = self.acquire();
            }
            Present => {
                if let Some(identity) = self.held {
                    let _ = self.present(identity, self.snap.presents + 1);
                }
            }
            Discard => self.drop_frame(),
            StalePresent => (),
            SurfaceLost => self.lose(S, &mut e),
            DeviceLost => {
                self.lose(G, &mut e);
                self.lose(S, &mut e);
                self.lose(B, &mut e);
            }
            Interrupt if self.snap.units[A].state == State::Ready => {
                self.snap.units[A].state = State::Interrupted
            }
            AudioResume if self.snap.units[A].state == State::Interrupted => {
                self.snap.units[A].state = State::Ready
            }
            AudioLoss => self.lose(A, &mut e),
            Memory => e.trim += 1,
            Clock => self.tick(a.value, &mut e),
            Recover => {
                self.tick(1100, &mut e);
                for i in [S, G, B, A] {
                    self.finish(i, true, &mut e);
                }
                self.tick(0, &mut e);
                for i in [S, B] {
                    self.finish(i, true, &mut e);
                }
            }
            Success | Fail => {
                for i in 0..4 {
                    self.finish(i, op == Success, &mut e);
                }
            }
            StaleSuccess => e.discarded += 1,
            TouchStart if self.snap.focused && self.snap.active => {
                self.snap.contact = true;
                self.snap.pointer = true;
            }
            TouchCancel | Disconnect => self.revoke(false),
            ImeBegin if self.snap.focused && self.snap.active => self.snap.ime = true,
            ImeCommit if self.snap.ime => {
                self.snap.ime = false;
                self.snap.commits += 1;
            }
            Close => {
                self.drop_frame();
                self.revoke(true);
                self.snap.closed = true;
                self.snap.active = false;
                for i in 0..4 {
                    if matches!(i, S | B) && self.snap.units[i].state == State::Ready {
                        e.retired[i] += 1;
                    }
                    self.snap.units[i].state = State::Closed;
                }
            }
            _ => {}
        }
        e
    }
}

fn nz(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}
fn surface(id: WindowId, b: u64, g: u64) -> WindowSurfaceStamp {
    WindowSurfaceStamp::offscreen(id, b, g)
}
fn stamp(p: PresentationPermit, n: u64) -> WindowPresentationStamp {
    WindowPresentationStamp {
        surface: p.surface(),
        gpu_epoch: p.gpu_epoch(),
        frame_index: n,
        presentation_sequence: n,
        external_texture_revision: None,
    }
}
fn sample(op: Op, n: u64, g: u64) -> WindowViewportMetrics {
    let r = WindowResolution::new(
        if op == ResizeZero { 0 } else { 1280 },
        if op == KeyboardResize { 400 } else { 720 },
    );
    let mut m = WindowViewportMetrics::from_resolution(r, g).unwrap();
    m.visible_rect.min[1] = n as f64 / 100000.;
    match op {
        Scale => m.resolution.scale_factor = 2.,
        Safe => m.resolution.safe_area_insets.top = 20.,
        Overlay => {
            m.keyboard_mode = KeyboardOcclusionMode::Overlay;
            m.ime_occlusion = Some(WindowLogicalRect::new([0., 300.], [800., 600.]).unwrap());
        }
        KeyboardResize => m.keyboard_mode = KeyboardOcclusionMode::Resized,
        _ => (),
    };
    m
}
#[derive(Default)]
struct Sink(Vec<LifecycleEffect>);
impl LifecycleEffectSink for Sink {
    fn emit(&mut self, e: LifecycleEffect) -> Result<(), LifecycleError> {
        self.0.push(e);
        Ok(())
    }
}
struct Driver {
    machine: LifecycleStateMachine,
    incarnation: WindowGeneration,
    decisions: Vec<TransitionOutcome>,
    previous_ticket: Option<RecoveryTicket>,
    last_permit: Option<PresentationPermit>,
    now: u64,
    seq: u64,
    fx: Effects,
    input: WindowInputLifecycle,
    held: Option<PresentationPermit>,
    touch: Option<TouchCaptureToken>,
    ime: Option<ImeCompositionToken>,
    requests: [usize; 4],
    installs: usize,
    presents: u64,
    commits: u64,
    cancels: usize,
    acquired: u64,
    discarded: u64,
    #[cfg(feature = "runtime")]
    runtime: Option<nara_app::RuntimeInstance>,
}
impl Driver {
    fn new() -> Self {
        let incarnation = WindowGeneration::allocate().unwrap();
        let mut d = Self {
            machine: Default::default(),
            incarnation,
            decisions: Vec::new(),
            previous_ticket: None,
            last_permit: None,
            now: 0,
            seq: 0,
            fx: Default::default(),
            input: WindowInputLifecycle::new(W),
            held: None,
            touch: None,
            ime: None,
            requests: [0; 4],
            installs: 0,
            presents: 0,
            commits: 0,
            cancels: 0,
            acquired: 0,
            discarded: 0,
            #[cfg(feature = "runtime")]
            runtime: None,
        };
        d.send(Event::ApplicationResumed, false);
        d.send(Event::DeviceAvailable { epoch: nz(17) }, false);
        d.send(Event::AudioAvailable { epoch: nz(19) }, false);
        for window in [W, OTHER] {
            let incarnation = if window == W {
                incarnation
            } else {
                WindowGeneration::allocate().unwrap()
            };
            d.send(
                Event::WindowCreated {
                    window,
                    generation: incarnation,
                },
                false,
            );
            d.send(
                Event::ViewportChanged {
                    window,
                    generation: incarnation,
                    metrics: sample(Resize, 0, 1),
                },
                false,
            );
            d.send(
                Event::SurfaceBound {
                    stamp: surface(window, 1, 1),
                },
                false,
            );
        }
        d.send(
            Event::FocusChanged {
                window: W,
                focused: true,
            },
            false,
        );
        d.input.set_focused(true);
        d
    }
    fn send(&mut self, event: Event, stale: bool) -> TransitionOutcome {
        use LifecycleEffect as E;
        self.seq += 1;
        let generation = if stale {
            WindowGeneration::new(nz(u64::MAX))
        } else {
            match event {
                Event::WindowCreated { generation, .. }
                | Event::ViewportChanged { generation, .. } => generation,
                Event::SurfaceBound { stamp } => {
                    self.machine.window(stamp.window).unwrap().generation
                }
                Event::RetryDue { ticket } | Event::RecoveryFinished { ticket, .. } => ticket
                    .window_generation
                    .map(WindowGeneration::new)
                    .unwrap_or(self.incarnation),
                _ => self.incarnation,
            }
        };
        let mut sink = Sink::default();
        let outcome = self
            .machine
            .apply(
                LifecycleEnvelope {
                    sequence: self.seq,
                    observed_ms: self.now,
                    event,
                    window_generation: Some(generation),
                },
                &mut sink,
            )
            .unwrap();
        self.decisions.push(outcome);
        for effect in sink.0 {
            match effect {
                E::RevokeInput(id, plan) if id.is_none() || id == Some(W) => {
                    let captured = self.touch.is_some_and(|t| self.input.accepts_touch(t));
                    self.input.revoke(plan);
                    if captured && plan.release_touches {
                        self.cancels += 1;
                    }
                }
                E::InvalidatePresentation(id) if id == W => self.drop_frame(),
                E::TrimCaches(_) => self.fx.trim += 1,
                E::RequestDeviceRetirement => self.fx.retired[G] += 1,
                E::RequestAudioRetirement => self.fx.retired[A] += 1,
                E::RequestSurfaceRetirement(id) => {
                    self.fx.retired[if id == W { S } else { B }] += 1
                }
                E::RequestSurfaceBinding(t) | E::RequestDevice(t) | E::RequestAudioRecovery(t) => {
                    let i = (0..4)
                        .find(|&i| self.recovery(i).in_flight == Some(t))
                        .unwrap();
                    self.fx.requests[i] += 1;
                    self.requests[i] += 1;
                }
                E::InstallRecovery(..) => {
                    self.fx.installs += 1;
                    self.installs += 1;
                }
                E::RetireResult(..) => self.fx.discarded += 1,
                E::ResumeSimulation => {
                    #[cfg(feature = "runtime")]
                    {
                        let gap = std::time::Duration::from_secs(86400);
                        if let Some(runtime) = &mut self.runtime
                            && runtime.simulation_availability()
                                == nara_app::SimulationAvailability::Suspended
                        {
                            runtime.resume_simulation(gap).unwrap();
                            let status =
                                runtime.drive_elapsed(gap).unwrap().frame().unwrap().status;
                            assert!(
                                status.real_delta.is_zero()
                                    && status.virtual_delta.is_zero()
                                    && status.fixed_steps == 0,
                                "I16"
                            );
                        }
                    }
                    if self.machine.window(W).is_some_and(|w| w.focused) {
                        self.input.set_focused(true);
                    }
                }
                #[cfg(feature = "runtime")]
                E::SuspendSimulation => {
                    if let Some(runtime) = &mut self.runtime {
                        runtime.suspend_simulation().unwrap();
                    }
                }
                _ => {}
            }
        }
        outcome
    }
    fn recovery(&self, i: usize) -> &RecoveryState {
        match i {
            G => self.machine.gpu(),
            A => self.machine.audio(),
            _ => {
                &self
                    .machine
                    .window(if i == S { W } else { OTHER })
                    .unwrap()
                    .recovery
            }
        }
    }
    fn version(&self, i: usize) -> u64 {
        let g = self.machine.snapshot(Some(if i == S { W } else { OTHER }));
        match i {
            G => g.gpu_epoch.unwrap().get() / 17,
            A => g.audio_epoch.unwrap().get() / 19,
            _ => g.surface_generation.unwrap(),
        }
    }
    fn snapshot(&self) -> Snapshot {
        let w = self.machine.window(W).unwrap();
        let closed = matches!(
            self.machine.application(),
            ApplicationPhase::Closing | ApplicationPhase::Closed
        );
        let units = std::array::from_fn(|i| {
            let r = self.recovery(i);
            let state = match r.phase {
                RecoveryPhase::Available => State::Ready,
                RecoveryPhase::Invalidated => State::Interrupted,
                RecoveryPhase::WaitingForRetirement => State::Retiring,
                RecoveryPhase::Backoff => State::Timer(r.next_retry_ms.unwrap()),
                RecoveryPhase::Requesting => State::Pending(if matches!(i, S | B) {
                    r.in_flight.unwrap().source_epoch.unwrap().get() / 17
                } else {
                    0
                }),
                RecoveryPhase::Exhausted => State::Exhausted,
                RecoveryPhase::Closed => State::Closed,
                _ => panic!("unexpected phase"),
            };
            Unit {
                state,
                version: self.version(i),
                attempts: r.attempts,
            }
        });
        Snapshot {
            active: self.machine.application() == ApplicationPhase::Active,
            closed,
            hidden: w.occluded,
            zero: w.zero_extent,
            focused: w.focused,
            geometry: w.geometry_revision,
            units,
            contact: self.touch.is_some_and(|t| self.input.accepts_touch(t)),
            pointer: self.input.capture().is_some(),
            ime: self.input.composition().is_some(),
            requests: self.requests,
            installs: self.installs,
            presents: self.presents,
            commits: self.commits,
            cancels: self.cancels,
        }
    }
    fn drop_frame(&mut self) {
        if let Some(p) = self.held.take() {
            if !self.machine.discard(p) {
                assert!(
                    self.machine
                        .clone()
                        .present(p, stamp(p, self.presents + 1))
                        .is_err(),
                    "I06"
                );
            }
            assert!(!self.machine.discard(p));
            self.discarded += 1;
        }
    }
    fn tick(&mut self, ms: u64) {
        self.send(Event::RetirementFinished, false);
        self.now += ms;
        while let Some((due, ticket)) = self.machine.next_retry()
            && due <= self.now
        {
            assert_eq!(
                self.send(Event::RetryDue { ticket }, false),
                TransitionOutcome::Applied
            );
        }
    }
    fn finish(&mut self, i: usize, ok: bool) {
        if let Some(ticket) = self.recovery(i).in_flight {
            let result = if ok {
                RecoveryResult::Recovered(nz((self.version(i) + 1)
                    * match i {
                        G => 17,
                        A => 19,
                        _ => 1,
                    }))
            } else {
                RecoveryResult::Failed
            };
            self.send(Event::RecoveryFinished { ticket, result }, false);
            self.previous_ticket = Some(ticket);
            if !ok {
                assert!(
                    self.recovery(i)
                        .next_retry_ms
                        .is_none_or(|at| at > self.now),
                    "I17"
                );
            }
        }
    }
    fn step(&mut self, a: Action) -> Effects {
        self.decisions.clear();
        self.fx = Effects::default();
        let w = *self.machine.window(W).unwrap();
        let op = a.op;
        let active = self.machine.application() == ApplicationPhase::Active;
        if w.closing {
            assert_eq!(self.machine.acquire(W), Err(Reject::Closing));
        }
        match op {
            Resume | Foreground => {
                self.send(
                    if op == Resume {
                        Event::ApplicationResumed
                    } else {
                        Event::EnteringForeground
                    },
                    false,
                );
            }
            Suspend | Background => {
                self.send(
                    if op == Suspend {
                        Event::ApplicationSuspended
                    } else {
                        Event::EnteringBackground
                    },
                    false,
                );
            }
            Resize | ResizeZero | Safe | Overlay | Scale | KeyboardResize => {
                self.send(
                    Event::ViewportChanged {
                        window: W,
                        generation: self.incarnation,
                        metrics: sample(op, a.value, w.geometry_revision + 1),
                    },
                    a.stale,
                );
            }
            Focus | Blur => {
                self.send(
                    Event::FocusChanged {
                        window: W,
                        focused: op == Focus,
                    },
                    a.stale,
                );
                if !a.stale && active {
                    self.input.set_focused(op == Focus);
                }
            }
            Occlude | Unocclude => {
                self.send(
                    Event::OcclusionChanged {
                        window: W,
                        occluded: op == Occlude,
                    },
                    a.stale,
                );
            }
            DeviceLost => {
                self.send(
                    Event::DeviceLost {
                        epoch: nz(if a.stale { 1 } else { self.version(G) * 17 }),
                    },
                    false,
                );
            }
            SurfaceLost => {
                self.send(
                    Event::SurfaceLost {
                        stamp: surface(W, self.version(S), w.geometry_revision),
                    },
                    a.stale,
                );
            }
            Interrupt | AudioResume | AudioLoss => {
                let epoch = nz(if a.stale { 1 } else { self.version(A) * 19 });
                self.send(
                    match op {
                        Interrupt => Event::AudioInterrupted { epoch },
                        AudioLoss => Event::AudioClosed { epoch },
                        _ => Event::AudioResumed { epoch },
                    },
                    false,
                );
            }
            Memory => {
                self.send(
                    Event::MemoryPressure {
                        level: MemoryPressureLevel::Warning,
                    },
                    false,
                );
            }
            Acquire => {
                if let Ok(p) = self.machine.acquire(W) {
                    assert!(self.held.replace(p).is_none());
                    self.last_permit = Some(p);
                    self.acquired += 1;
                }
            }
            Discard => self.drop_frame(),
            Present | StalePresent => {
                if let Some(p) = self.held.or(self.last_permit) {
                    let mut s = stamp(p, self.presents + 1);
                    if op == StalePresent || a.stale {
                        s.gpu_epoch = nz(1);
                    }
                    if self.machine.present(p, s).is_ok() {
                        self.held = None;
                        self.presents += 1;
                        assert_eq!(self.machine.window(W).unwrap().last_presented, Some(s));
                    }
                }
            }
            Clock => self.tick(a.value),
            Recover => {
                self.tick(1100);
                for i in 0..4 {
                    self.finish(i, true);
                }
                self.tick(0);
                self.finish(S, true);
                self.finish(B, true);
            }
            Success | Fail => {
                for i in 0..4 {
                    self.finish(i, op == Success);
                }
            }
            StaleSuccess => {
                // Replay a real completed request when possible. Before the first
                // completion, inject an unsolicited future request serial.
                let ticket = self.previous_ticket.unwrap_or(RecoveryTicket {
                    domain: RecoveryDomain::Gpu,
                    source_epoch: Some(nz(1)),
                    source_binding: None,
                    request_serial: nz(u64::MAX - a.value),
                    window_generation: None,
                });
                assert_eq!(
                    self.send(
                        Event::RecoveryFinished {
                            ticket,
                            result: RecoveryResult::Recovered(nz(1000001))
                        },
                        false
                    ),
                    TransitionOutcome::Rejected
                );
            }
            TouchStart if active => {
                if let Some(t) = self.input.begin_touch(0) {
                    self.touch = Some(t);
                    self.input.begin_capture();
                }
            }
            TouchCancel | Disconnect => {
                if let Some(t) = self.touch
                    && self.input.release_touch(t)
                {
                    self.cancels += 1;
                }
                self.input.capture_lost();
            }
            ImeBegin if active => {
                if let Some(t) = self
                    .input
                    .ime_focus()
                    .and_then(ImeFocusToken::next_composition)
                {
                    assert!(self.input.begin_composition(t));
                    self.ime = Some(t);
                }
            }
            ImeCommit => {
                if let Some(t) = self.ime {
                    let valid = self.input.accepts_preedit(t);
                    let committed = self.input.commit_composition(t);
                    assert_eq!(valid, committed, "I13");
                    self.commits += u64::from(committed);
                }
            }
            Close => {
                self.send(Event::Close, false);
            }
            _ => {}
        }
        self.fx
    }
}
fn compare(r: &mut Reference, d: &mut Driver, replay: &mut Driver, a: Action) {
    let before = r.snap.clone();
    let expected = r.step(a);
    let actual = d.step(a);
    let s = d.snapshot();
    assert_eq!(
        (&r.snap, expected),
        (&s, actual),
        "before={before:?}, action={a:?}, expected effects={expected:?}, actual effects={actual:?}"
    );
    assert_eq!(replay.step(a), actual, "I20 effects");
    assert_eq!(replay.snapshot(), s, "I20 identities");
    assert_eq!(replay.decisions, d.decisions, "I20 transition outcomes");
    if s.closed {
        assert!(
            !d.machine.can_acquire(W)
                && d.machine.next_retry().is_none()
                && actual.requests == [0; 4]
                && actual.installs == 0,
            "I01"
        );
    }
    if s.presents > before.presents {
        let p = d.machine.window(W).unwrap().last_presented.unwrap();
        assert_eq!(
            d.last_permit.unwrap().window_generation(),
            d.incarnation,
            "I02"
        );
        assert_eq!(p.surface.window, W);
        assert_eq!(
            d.machine.window(W).unwrap().generation,
            d.incarnation,
            "I02"
        );
        assert_eq!(p.surface, surface(W, s.units[S].version, s.geometry), "I03");
        assert_eq!(p.gpu_epoch.get(), s.units[G].version * 17, "I04");
        assert!(p.presentation_sequence > before.presents, "I05");
    }
    assert_eq!(
        d.acquired,
        d.discarded + d.presents + u64::from(d.held.is_some()),
        "I06"
    );
    assert_eq!((d.acquired, d.discarded), (r.acquired, r.discarded));
    assert_eq!(d.machine.can_acquire(W), r.drawable().is_ok(), "I07");
    if a.stale || a.op == StaleSuccess {
        assert_eq!(s.installs, before.installs, "I08");
    }
    for i in 0..4 {
        let rec = d.recovery(i);
        assert!(actual.requests[i] <= 1 && actual.retired[i] <= 1, "I09");
        assert_eq!(
            rec.in_flight.is_some(),
            matches!(s.units[i].state, State::Pending(_)),
            "I10"
        );
        assert!(!(rec.scheduled.is_some() && rec.in_flight.is_some()), "I11");
        assert_eq!(
            rec.scheduled.is_some(),
            matches!(s.units[i].state, State::Retiring | State::Timer(_)),
            "I11"
        );
        if before.units[i].state == State::Retiring {
            assert_eq!(actual.retired[i], 0, "I11 overlapping retirement");
        }
        if actual.installs > 0 && s.units[i].version != before.units[i].version {
            assert!(
                matches!(before.units[i].state, State::Pending(_)) || a.op == Recover,
                "I08"
            );
        }
        if a.op == Fail && matches!(before.units[i].state, State::Pending(_)) {
            assert!(rec.next_retry_ms.is_none_or(|t| t > d.now), "I17");
        }
    }
    if !s.active || !s.focused {
        assert!(!s.pointer && !s.contact && !s.ime, "I12");
    }
    if !before.ime {
        assert_eq!(before.commits, s.commits, "I13");
    }
    if a.op == DeviceLost {
        assert_eq!(s.units[A], before.units[A], "I14");
    }
    if matches!(a.op, AudioLoss | AudioResume | Interrupt) {
        assert_eq!(s.units[G], before.units[G], "I15");
    }
    // I16 also drives a real Freeze boundary on every suspension in runtime builds.
    assert!(!(!s.active && s.presents > before.presents), "I16");
    assert!(d.machine.history().len() <= 128, "I18");
    assert_eq!(
        d.machine.can_acquire(OTHER),
        s.active && s.units[G].state == State::Ready && s.units[B].state == State::Ready,
        "I19"
    );
    let wake = (0..4)
        .filter(|&i| r.eligible(i))
        .filter_map(|i| {
            if let State::Timer(at) = r.snap.units[i].state {
                Some(at)
            } else {
                None
            }
        })
        .min();
    assert_eq!(d.machine.next_wake(), wake, "earliest eligible timer");
}
#[derive(Default)]
struct Probes {
    accepted: usize,
    counts: [usize; 12],
    prefixes: usize,
}
impl Probes {
    fn check(&mut self, actual: Result<(), Reject>, expected: Result<(), Reject>) {
        assert_eq!(actual, expected);
        match actual {
            Ok(()) => self.accepted += 1,
            Err(reason) => self.counts[reason as usize] += 1,
        }
    }
    fn prefix(&mut self, r: &Reference, d: &Driver) {
        self.prefixes += 1;
        let mut model = r.clone();
        let mut subject = d.machine.clone();
        let result = model.acquire();
        let actual = subject.acquire(W);
        assert_eq!(actual.as_ref().err(), result.as_ref().err());
        let id = model.id();
        let generation = d.incarnation;
        let make = |x: Identity| {
            PresentationOwner::default()
                .acquire(
                    if x.window == 1 {
                        generation
                    } else {
                        WindowGeneration::new(nz(u64::MAX))
                    },
                    surface(W, x.binding, x.geometry),
                    nz(x.gpu * 17),
                )
                .unwrap()
        };
        if matches!(actual, Err(Reject::Busy)) {
            self.check(Err(Reject::Busy), result.map(|_| ()));
        }
        let p = actual.ok().or(d.held).unwrap_or_else(|| make(id));
        let n = r.snap.presents + 1;
        let mut consumed = subject.clone();
        let current = consumed.present(p, stamp(p, n));
        let mut accepted = model.clone();
        self.check(current, accepted.present(id, n));
        for stale in [
            Identity { gpu: 0x1000, ..id },
            Identity {
                binding: 0x1000,
                ..id
            },
            Identity {
                geometry: 0x1000,
                ..id
            },
            Identity { window: 2, ..id },
        ] {
            let q = make(stale);
            self.check(
                subject.clone().present(q, stamp(q, n)),
                model.clone().present(stale, n),
            );
        }
        self.check(
            consumed.present(p, stamp(p, n + 1)),
            accepted.present(id, n + 1),
        );
        let next = consumed.acquire(W);
        let expected = accepted.acquire();
        assert_eq!(next.as_ref().err(), expected.as_ref().err());
        if let Ok(next) = next {
            self.check(
                consumed.present(next, stamp(next, n)),
                accepted.present(id, n),
            );
            assert!(consumed.discard(next));
        }
        assert_eq!(subject.discard(p), model.live);
        model.drop_frame();
        self.check(subject.present(p, stamp(p, n)), model.present(id, n));
    }
}
#[test]
fn exhaustive_37449_prefixes_actively_probe_present() {
    let mut probes = Probes::default();
    // Each distinct prefix is enumerated exactly once as a complete path
    // of its own length. Replaying shorter paths cannot mutate probe state.
    for len in 0..=5 {
        for code in 0..8usize.pow(len) {
            let mut r = Reference::new();
            let mut d = Driver::new();
            let mut replay = Driver::new();
            for i in 0..len {
                let op = OPS[(code >> (3 * i)) & 7];
                compare(
                    &mut r,
                    &mut d,
                    &mut replay,
                    Action::new(op, u64::from(i) + 1),
                );
            }
            probes.prefix(&r, &d);
            d.drop_frame();
            assert_eq!(d.acquired, d.discarded + d.presents);
        }
    }
    assert_eq!(probes.prefixes, 37_449);
    assert!(probes.accepted > 0);
    for reason in [
        Reject::Closing,
        Reject::Suspended,
        Reject::NotDrawable,
        Reject::Window,
        Reject::Binding,
        Reject::Geometry,
        Reject::Gpu,
        Reject::Duplicate,
        Reject::Discarded,
        Reject::Order,
        Reject::Busy,
    ] {
        assert!(probes.counts[reason as usize] > 0, "{reason:?}");
    }
}
fn trace(events: &[Action]) {
    let mut r = Reference::new();
    let mut d = Driver::new();
    let mut replay = Driver::new();
    #[cfg(feature = "runtime")]
    {
        d.runtime = Some(nara_app::RuntimeInstance::start(nara_app::App::new()).unwrap());
    }
    for &a in events {
        compare(&mut r, &mut d, &mut replay, a);
    }
    compare(&mut r, &mut d, &mut replay, Action::new(Close, 0));
    d.send(Event::RetirementFinished, false);
    assert_eq!(d.machine.application(), ApplicationPhase::Closed);
    assert_eq!(d.acquired, d.presents + d.discarded);
}
#[test]
fn hostile_512_by_256() {
    let mut coverage = [0usize; 36];
    let mut applied = 0;
    let mut closed_late = 0;
    for index in 0..SEQUENCES {
        let seed = BASE_SEED ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut rng = SequenceRng(seed);
        let mut events = Vec::new();
        let mut prev = Action::new(Resume, 0);
        for step in 0..EVENTS_PER_SEQUENCE {
            let mode = rng.choose(100);
            let val = rng.next() % 1024 + 1;
            let mut a = match mode {
                0..55 => {
                    let mut op = loop {
                        let candidate = OPS[rng.choose(OPS.len())];
                        if !matches!(candidate, Clock | Duplicate | StalePresent | StaleSuccess) {
                            break candidate;
                        }
                    };
                    if op == Close && index % 4 != 0 && step < 192 {
                        op = Resize;
                    }
                    Action::new(op, step as u64 + 1)
                }
                55..70 => Action::new(Duplicate, 0),
                70..85 => {
                    let candidates = [
                        Resize,
                        Scale,
                        Focus,
                        Blur,
                        DeviceLost,
                        SurfaceLost,
                        Occlude,
                        Interrupt,
                        AudioResume,
                        StalePresent,
                    ];
                    Action {
                        op: candidates[rng.choose(candidates.len())],
                        stale: true,
                        value: val,
                    }
                }
                85..95 => Action::new(Clock, val),
                _ => Action::new(StaleSuccess, val),
            };
            coverage[a.op as usize] += 1;
            if a.op == Duplicate {
                a = prev;
            }
            events.push(a);
            prev = a;
            applied += 1;
        }
        if events[..192].iter().all(|a| a.op != Close) {
            closed_late += 1;
        }
        if std::panic::catch_unwind(|| trace(&events)).is_err() {
            let first = (1..=events.len())
                .find(|&len| std::panic::catch_unwind(|| trace(&events[..len])).is_err())
                .unwrap();
            let mut reduced = events[..first].to_vec();
            let mut chunk = first / 2;
            while chunk != 0 {
                let mut at = 0;
                while at + chunk <= reduced.len() {
                    let mut trial = reduced.clone();
                    trial.drain(at..at + chunk);
                    if std::panic::catch_unwind(|| trace(&trial)).is_err() {
                        reduced = trial;
                    } else {
                        at += 1;
                    }
                }
                chunk /= 2;
            }
            panic!(
                "seed={seed:#x} sequence={index} event={} minimal failing prefix={reduced:?}",
                first - 1
            );
        }
    }
    assert_eq!(applied, 131072);
    assert!(closed_late >= 384);
    assert!(coverage.into_iter().all(|n| n > 0));
}

impl Driver {
    fn run(&mut self, ops: &[Op]) {
        for &op in ops {
            self.step(Action::new(op, self.seq));
        }
    }
}
#[test]
fn scenario_a_recover_across_suspension() {
    let mut d = Driver::new();
    d.run(&[Resume, Resize, Acquire]);
    let old = d.held.unwrap();
    d.run(&[Occlude, Suspend, SurfaceLost, DeviceLost, StaleSuccess]);
    assert_eq!(d.requests, [0; 4]);
    assert_eq!(d.machine.next_wake(), None);
    d.run(&[Resume, Unocclude, Recover, Acquire]);
    let fresh = d.held.unwrap();
    assert_eq!(d.requests[G], 1);
    assert_ne!(fresh.gpu_epoch(), old.gpu_epoch());
    assert_eq!(d.machine.present(old, stamp(old, 1)), Err(Reject::Gpu));
    d.run(&[Present]);
    assert_eq!(d.presents, 1);
    d.run(&[Close]);
    assert_eq!(d.machine.next_wake(), None);
}
#[test]
fn scenario_b_close_during_device_request() {
    let mut d = Driver::new();
    d.run(&[Acquire]);
    let old = d.held.unwrap();
    d.run(&[DeviceLost]);
    d.tick(100);
    let ticket = d.machine.gpu().in_flight.unwrap();
    d.run(&[Close]);
    let counts = (d.requests, d.installs, d.presents);
    for event in [
        Event::RecoveryFinished {
            ticket,
            result: RecoveryResult::Recovered(nz(34)),
        },
        Event::ApplicationResumed,
        Event::RetryDue { ticket },
    ] {
        assert_eq!(d.send(event, false), TransitionOutcome::Rejected);
    }
    assert_eq!(d.fx.discarded, 1);
    assert_eq!(d.machine.present(old, stamp(old, 1)), Err(Reject::Closing));
    assert!(d.machine.next_retry().is_none());
    assert_eq!(counts, (d.requests, d.installs, d.presents));
}
#[test]
fn scenario_c_keyboard_resize_during_cjk_composition() {
    let mut d = Driver::new();
    let client = WindowImeClient::allocate();
    d.input.set_ime_client(client);
    d.run(&[Focus, ImeBegin]);
    let token = d.ime.unwrap();
    assert!(d.input.accepts_preedit(token));
    assert!(
        d.input
            .set_candidate_rect(client, Some(WindowLogicalRect::default()))
    );
    d.run(&[TouchStart]);
    let finger = d.touch.unwrap();
    d.run(&[KeyboardResize]);
    assert_eq!(d.cancels, 1);
    assert!(!d.input.release_touch(finger));
    assert!(d.input.candidate_rect().is_none());
    assert_eq!(d.input.ime_client(), client);
    assert!(d.input.commit_composition(token));
    assert!(!d.input.commit_composition(token));
}
#[test]
fn scenario_d_stale_composition_cannot_commit() {
    let mut d = Driver::new();
    d.run(&[Focus, ImeBegin]);
    let old = d.ime.unwrap();
    d.run(&[Blur, Focus, ImeBegin]);
    let current = d.ime.unwrap();
    assert_ne!(old, current);
    assert!(!d.input.commit_composition(old));
    assert!(d.input.commit_composition(current));
    assert!(!d.input.commit_composition(current));
}
#[test]
fn scenario_e_audio_storm_does_not_replace_gpu() {
    let mut d = Driver::new();
    let gpu = d.version(G);
    let mut active = 1;
    for op in [Interrupt, Interrupt, AudioResume, Interrupt, AudioLoss] {
        d.run(&[op]);
        active -= d.fx.retired[A];
        assert_eq!(d.version(G), gpu);
        assert!(active <= 1);
    }
    d.tick(100);
    let ticket = d.machine.audio().in_flight.unwrap();
    assert_eq!(active, 0);
    assert_eq!(d.requests[A], 1);
    let late = RecoveryTicket {
        request_serial: nz(u64::MAX),
        ..ticket
    };
    assert_eq!(
        d.send(
            Event::RecoveryFinished {
                ticket: late,
                result: RecoveryResult::Recovered(nz(19))
            },
            false
        ),
        TransitionOutcome::Rejected
    );
    assert_eq!(d.machine.audio().in_flight, Some(ticket));
    d.finish(A, true);
    active += d.fx.installs;
    assert_eq!(active, 1);
    assert_eq!(d.version(A), 2);
    d.run(&[Close]);
    assert_eq!(
        d.send(Event::RetryDue { ticket }, false),
        TransitionOutcome::Rejected
    );
    assert_eq!(d.requests[A], 1);
    assert_eq!(d.version(G), gpu);
}
#[test]
fn scenario_f_permanent_failure_stops_timers_without_starving_sibling() {
    let mut d = Driver::new();
    d.run(&[SurfaceLost]);
    d.tick(0);
    for (i, delay) in [16, 32, 64, 128, 256, 512].into_iter().enumerate() {
        let deadline = d.now + delay;
        assert_eq!(d.machine.next_wake(), Some(deadline));
        for _ in 0..1000 {
            d.tick(0);
            assert_eq!(d.requests[S], i);
            assert_eq!(d.machine.next_wake(), Some(deadline));
        }
        d.tick(delay);
        d.finish(S, false);
        let p = d.machine.acquire(OTHER).unwrap();
        d.machine.present(p, stamp(p, i as u64 + 1)).unwrap();
    }
    for _ in 0..4000 {
        d.tick(0);
        assert_eq!(d.machine.next_wake(), None);
        assert!(d.machine.can_acquire(OTHER));
    }
    assert_eq!(d.requests[S], 6);
    assert_eq!(d.recovery(S).phase, RecoveryPhase::Exhausted);
}
