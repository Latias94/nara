use crate::*;
use LifecycleEffect as Effect;
use LifecycleEvent::*;
use TransitionOutcome as Outcome;
use std::num::NonZeroU64;

const ID: WindowId = WindowId::PRIMARY;
const GEN: WindowGeneration = WindowGeneration::new(NonZeroU64::MIN);
fn epoch(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}
fn stamp(binding: u64, geometry: u64) -> WindowSurfaceStamp {
    WindowSurfaceStamp::offscreen(ID, binding, geometry)
}
fn viewport(width: u32, revision: u64) -> LifecycleEvent {
    ViewportChanged {
        window: ID,
        generation: GEN,
        metrics: WindowViewportMetrics::from_resolution(
            WindowResolution::new(width, 720),
            revision,
        )
        .unwrap(),
    }
}
#[derive(Default)]
struct Commands(Vec<Effect>);
impl LifecycleEffectSink for Commands {
    fn emit(&mut self, e: Effect) -> Result<(), LifecycleError> {
        self.0.push(e);
        Ok(())
    }
}
#[derive(Default)]
struct Model {
    machine: LifecycleStateMachine,
    seq: u64,
    now: u64,
    commands: Commands,
}
impl Model {
    fn send(&mut self, event: LifecycleEvent) -> Outcome {
        self.seq += 1;
        self.commands.0.clear();
        self.machine
            .apply(
                LifecycleEnvelope {
                    event,
                    sequence: self.seq,
                    observed_ms: self.now,
                    window_generation: Some(GEN),
                },
                &mut self.commands,
            )
            .unwrap()
    }
    fn active() -> Self {
        let mut m = Self::default();
        for event in [
            ApplicationResumed,
            WindowCreated {
                window: ID,
                generation: GEN,
            },
            viewport(1280, 1),
            DeviceAvailable { epoch: epoch(8) },
            AudioAvailable { epoch: epoch(4) },
            SurfaceBound { stamp: stamp(3, 1) },
        ] {
            assert_eq!(m.send(event), Outcome::Applied);
        }
        assert!(m.machine.can_acquire(ID));
        m
    }
    fn start(&mut self) -> RecoveryTicket {
        let (due, ticket) = self.machine.next_retry().unwrap();
        self.now = self.now.max(due);
        assert_eq!(self.send(RetryDue { ticket }), Outcome::Applied);
        let pending = self
            .commands
            .0
            .iter()
            .find_map(|e| match *e {
                Effect::RequestDevice(t)
                | Effect::RequestSurfaceBinding(t)
                | Effect::RequestAudioRecovery(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(self.send(RetryDue { ticket }), Outcome::Rejected);
        pending
    }
    fn finish(&mut self, ticket: RecoveryTicket, result: RecoveryResult) -> Outcome {
        self.send(RecoveryFinished { ticket, result })
    }
}
#[test]
fn all_recovery_budgets_exhaust_without_immediate_wakes() {
    for (loss, delays) in [
        (
            SurfaceLost { stamp: stamp(3, 1) },
            &[16, 32, 64, 128, 256, 512][..],
        ),
        (DeviceLost { epoch: epoch(8) }, &[100, 250, 500, 1000]),
        (AudioClosed { epoch: epoch(4) }, &[100, 250, 500]),
    ] {
        let mut m = Model::active();
        assert_eq!(m.send(loss), Outcome::Applied);
        assert_eq!(m.send(loss), Outcome::Ignored);
        assert!(m.commands.0.is_empty());
        assert_eq!(m.machine.next_wake(), None);
        m.send(RetirementFinished);
        for (i, delay) in delays.iter().enumerate() {
            let (due, ticket) = m.machine.next_retry().unwrap();
            assert_eq!(due, m.now + delay);
            assert_eq!(m.send(RetryDue { ticket }), Outcome::Deferred);
            let ticket = m.start();
            assert_eq!(m.machine.next_wake(), None);
            let outcome = m.finish(ticket, RecoveryResult::Failed);
            assert_eq!(
                outcome,
                if i + 1 == delays.len() {
                    Outcome::Exhausted
                } else {
                    Outcome::Deferred
                }
            );
        }
        assert_eq!(m.machine.next_wake(), None);
        m.send(loss);
        assert_eq!(m.machine.next_wake(), None);
    }
}
#[test]
fn device_recovery_waits_for_visibility_and_current_presentation() {
    let mut m = Model::active();
    m.send(ApplicationSuspended);
    assert_eq!(m.send(ApplicationSuspended), Outcome::Ignored);
    m.send(SurfaceLost { stamp: stamp(3, 1) });
    m.send(DeviceLost { epoch: epoch(8) });
    m.send(RetirementFinished);
    assert_eq!(m.machine.next_wake(), None);
    m.send(OcclusionChanged {
        window: ID,
        occluded: true,
    });
    m.send(ApplicationResumed);
    assert_eq!(m.machine.next_wake(), None);
    m.send(viewport(0, 2));
    m.send(OcclusionChanged {
        window: ID,
        occluded: false,
    });
    assert_eq!(m.machine.next_wake(), None);
    m.send(viewport(640, 3));
    let t = m.start();
    assert_eq!(t.domain, RecoveryDomain::Gpu);
    assert_eq!(
        m.finish(t, RecoveryResult::Recovered(epoch(31))),
        Outcome::Recovered
    );
    assert_eq!(m.machine.snapshot(None).audio_epoch, Some(epoch(4)));
    assert_eq!(m.machine.gpu().attempts, 1);
    let t = m.start();
    assert_eq!(t.source_epoch, Some(epoch(31)));
    m.finish(t, RecoveryResult::Recovered(epoch(9)));
    assert!(m.machine.can_acquire(ID));
    let present = |permit, gpu, seq| PresentationConfirmed {
        permit,
        stamp: WindowPresentationStamp {
            surface: stamp(9, 3),
            gpu_epoch: epoch(gpu),
            frame_index: seq,
            presentation_sequence: seq,
            external_texture_revision: None,
        },
    };
    let permit = m.machine.acquire(ID).unwrap();
    assert_eq!(m.send(present(permit, 8, 1)), Outcome::Rejected);
    assert_eq!(m.machine.gpu().attempts, 1);
    assert_eq!(m.send(present(permit, 31, 2)), Outcome::Applied);
    assert_eq!(m.machine.gpu().attempts, 0);
    assert_eq!(m.machine.window(ID).unwrap().recovery.attempts, 0);
    let len = m.machine.history().len();
    for seq in 3..500 {
        let permit = m.machine.acquire(ID).unwrap();
        assert_eq!(m.send(present(permit, 31, seq)), Outcome::Applied);
    }
    assert_eq!(m.machine.history().len(), len);
}
#[test]
fn interruption_and_recreation_are_distinct_and_do_not_change_gpu() {
    let mut m = Model::active();
    let before = m.machine.snapshot(Some(ID));
    m.send(AudioInterrupted { epoch: epoch(4) });
    assert_eq!(m.machine.snapshot(Some(ID)), before);
    assert_eq!(m.send(AudioResumed { epoch: epoch(5) }), Outcome::Rejected);
    m.send(AudioResumed { epoch: epoch(4) });
    assert_eq!(m.send(AudioResumed { epoch: epoch(4) }), Outcome::Ignored);
    m.send(AudioClosed { epoch: epoch(4) });
    let barrier = m.machine.audio().scheduled.unwrap();
    m.finish(barrier, RecoveryResult::Retired);
    let t = m.start();
    m.finish(t, RecoveryResult::AwaitingGesture);
    assert_eq!(m.machine.next_wake(), None);
    m.send(AudioResumed { epoch: epoch(4) });
    let next = m.start();
    assert_eq!(
        m.finish(t, RecoveryResult::Recovered(epoch(7))),
        Outcome::Rejected
    );
    assert_eq!(m.machine.audio().in_flight, Some(next));
    m.finish(next, RecoveryResult::Recovered(epoch(12)));
    assert_eq!(m.machine.audio().attempts, 2);
    m.send(AudioHealthy { epoch: epoch(12) });
    assert_eq!(m.machine.audio().attempts, 0);
    assert_eq!(
        m.machine.snapshot(Some(ID)),
        LifecycleGenerations {
            audio_epoch: Some(epoch(12)),
            ..before
        }
    );
}
#[test]
fn close_retires_late_completions_and_never_reopens() {
    let mut m = Model::active();
    m.send(DeviceLost { epoch: epoch(8) });
    m.send(RetirementFinished);
    let t = m.start();
    m.send(Close);
    assert!(!m.machine.can_acquire(ID));
    assert_eq!(
        m.finish(t, RecoveryResult::Recovered(epoch(19))),
        Outcome::Rejected
    );
    assert_eq!(m.commands.0, [Effect::RetireResult(t, epoch(19))]);
    m.send(RetirementFinished);
    assert_eq!(m.machine.application(), ApplicationPhase::Closed);
    for event in [
        ApplicationResumed,
        DeviceAvailable { epoch: epoch(20) },
        RetryDue { ticket: t },
        viewport(640, 2),
        Close,
    ] {
        assert_eq!(m.send(event), Outcome::Rejected);
        assert!(m.commands.0.is_empty());
    }
    assert_eq!(m.machine.next_wake(), None);
}
#[test]
fn closing_one_window_rejects_stale_owner_and_does_not_stop_application() {
    let mut m = Model::active();
    m.send(WindowCloseCommitted {
        window: ID,
        generation: GEN,
    });
    assert_eq!(m.machine.application(), ApplicationPhase::Active);
    assert!(!m.machine.can_acquire(ID));
    assert_eq!(
        m.send(SurfaceBound { stamp: stamp(7, 1) }),
        Outcome::Rejected
    );
    assert_eq!(
        m.send(WindowCreated {
            window: ID,
            generation: GEN
        }),
        Outcome::Rejected
    );
}
#[test]
fn duplicate_metrics_stale_callbacks_and_bounded_history() {
    let mut m = Model::active();
    assert_eq!(m.send(viewport(1280, 2)), Outcome::Ignored);
    assert_eq!(m.send(viewport(640, 1)), Outcome::Rejected);
    assert_eq!(m.send(DeviceLost { epoch: epoch(77) }), Outcome::Rejected);
    assert!(m.machine.can_acquire(ID));
    m.machine.set_frame_position(11, 22);
    let len = m.machine.history().len();
    for _ in 0..145 {
        m.send(MemoryPressure {
            level: MemoryPressureLevel::Warning,
        });
        assert_eq!(
            m.commands.0,
            [Effect::TrimCaches(MemoryPressureLevel::Warning)]
        );
    }
    let ring = m.machine.history();
    assert_eq!(ring.len(), 128);
    assert_eq!(ring.overwritten(), len as u64 + 17);
    assert!(ring.iter().map(|e| e.sequence).eq(m.seq - 127..=m.seq));
    assert!(
        ring.iter()
            .all(|e| e.frame_index == 11 && e.fixed_tick == 22)
    );
}
#[test]
fn ime_survives_geometry_but_never_blur_or_client_replacement() {
    let mut input = WindowInputLifecycle::new(ID);
    input.set_focused(true);
    let client = WindowImeClient::allocate();
    input.set_ime_client(client);
    let token = input.ime_focus().unwrap().next_composition().unwrap();
    assert!(input.begin_composition(token));
    for _ in 0..2 {
        input.set_candidate_rect(client, Some(WindowLogicalRect::default()));
        input.revoke(InputRevocation::new(
            InputRevocationReason::GeometryChanged,
            true,
        ));
        assert!(input.accepts_preedit(token));
        assert_eq!(input.candidate_rect(), None);
    }
    input.revoke(InputRevocation::new(
        InputRevocationReason::WindowBlur,
        true,
    ));
    input.set_focused(true);
    assert!(!input.commit_composition(token));
    let new = input.ime_focus().unwrap().next_composition().unwrap();
    input.begin_composition(new);
    input.set_ime_client(WindowImeClient::allocate());
    assert!(!input.commit_composition(new));
}

#[test]
fn failed_replacement_before_presentation_continues_the_same_episode() {
    let mut m = Model::active();
    for (i, delay) in [16, 32, 64, 128, 256, 512].into_iter().enumerate() {
        let binding = i as u64 + 3;
        m.send(SurfaceLost {
            stamp: stamp(binding, 1),
        });
        m.send(RetirementFinished);
        assert_eq!(m.machine.next_wake(), Some(m.now + delay));
        let t = m.start();
        assert_eq!(
            m.finish(t, RecoveryResult::Recovered(epoch(binding + 1))),
            Outcome::Recovered
        );
    }
    m.send(SurfaceLost { stamp: stamp(9, 1) });
    m.send(RetirementFinished);
    assert_eq!(m.machine.next_wake(), None);
    assert_eq!(
        m.machine.window(ID).unwrap().recovery.phase,
        RecoveryPhase::Exhausted
    );
}

#[test]
fn suspended_completion_cannot_install_or_overlap_retirement() {
    let mut m = Model::active();
    m.send(AudioClosed { epoch: epoch(4) });
    m.send(RetirementFinished);
    let t = m.start();
    m.send(EnteringBackground);
    assert_eq!(
        m.finish(t, RecoveryResult::Recovered(epoch(7))),
        Outcome::Deferred
    );
    assert_eq!(m.commands.0, [Effect::RetireResult(t, epoch(7))]);
    m.send(EnteringForeground);
    assert_eq!(m.machine.next_wake(), None);
    assert_eq!(m.machine.snapshot(None).audio_epoch, Some(epoch(4)));
    m.finish(t, RecoveryResult::Retired);
    assert_eq!(m.machine.next_wake(), Some(m.now + 250));
}

#[test]
fn window_retirement_barriers_are_independent() {
    let mut m = Model::active();
    let id = WindowId::new(37);
    m.send(WindowCreated {
        window: id,
        generation: GEN,
    });
    m.send(ViewportChanged {
        window: id,
        generation: GEN,
        metrics: WindowViewportMetrics::from_resolution(WindowResolution::default(), 1).unwrap(),
    });
    let second = WindowSurfaceStamp::offscreen(id, 5, 1);
    m.send(SurfaceBound { stamp: second });
    m.send(SurfaceLost { stamp: stamp(3, 1) });
    m.send(SurfaceLost { stamp: second });
    let t = m.machine.window(id).unwrap().recovery.scheduled.unwrap();
    m.finish(t, RecoveryResult::Retired);
    let request = m.start();
    assert_eq!(request.source_binding, Some(5));
    assert_eq!(
        m.machine.window(ID).unwrap().recovery.phase,
        RecoveryPhase::WaitingForRetirement
    );
    assert_eq!(m.machine.next_wake(), None);
}
