use CueConfirmationPolicy::*;
use CueReconcileAction::*;
use nara_app::presentation_cue::*;

#[derive(Clone, Copy, PartialEq)]
struct Intent(u64, u64, CueConfirmationPolicy, u8);
impl PresentationCue for Intent {
    fn key(&self) -> PresentationCueKey {
        PresentationCueKey {
            sim_tick: self.0,
            source: u128::MAX,
            cue: self.1,
        }
    }
    fn policy(&self) -> CueConfirmationPolicy {
        self.2
    }
}
#[derive(Default)]
struct Output {
    actions: Vec<(u64, CueReconcileAction)>,
    fail: Option<u64>,
}
impl CuePresenter<Intent, u8> for Output {
    type Error = u64;
    fn admit(&mut self, action: CueReconcileAction, cue: &Intent) -> Result<u8, u64> {
        if self.fail == Some(cue.1) {
            return Err(cue.1);
        }
        self.actions.push((cue.1, action));
        Ok(cue.3)
    }
    fn unstarted(&self, binding: &u8) -> bool {
        *binding == u8::MAX
    }
    fn correct(&mut self, action: CueReconcileAction, cue: &Intent, binding: Option<&mut u8>) {
        if let Some(binding) = binding {
            assert_eq!(*binding, cue.3);
        }
        self.actions.push((cue.1, action));
    }
}
type History = PresentationCueReconciler<Intent, u8>;
#[test]
fn empty_ticks_cancel_once_and_reappearance_does_not_restart() {
    let mut history = History::default();
    let mut out = Output::default();
    let a = Intent(2, 1, Speculative, 10);
    let b = Intent(3, 2, ConfirmedOnly, 20);
    for (generation, tick) in [
        vec![a],
        vec![],
        vec![],
        vec![a],
        vec![a],
        vec![Intent(2, 1, Speculative, 15)],
    ]
    .into_iter()
    .enumerate()
    {
        history.begin_replay_batch(2, 3, generation as u64).unwrap();
        history.record_tick_cues(2, &tick).unwrap();
        history.record_tick_cues(3, &[b]).unwrap();
        history.finish_replay_batch(&mut out).unwrap();
    }
    assert_eq!(history.physical_starts(a.key()), 2);
    assert_eq!(history.binding(a.key()), Some(&15));
    assert_eq!(history.pending(), 2);
    assert_eq!(
        out.actions
            .iter()
            .filter(|(id, _)| *id == 1)
            .map(|(_, action)| *action)
            .collect::<Vec<_>>(),
        [
            AdmitSpeculative,
            CancelGraceFade,
            RestoreFromFade,
            ReuseExisting,
            ReplacePayload,
            AdmitSpeculative
        ]
    );
    assert!(
        out.actions
            .iter()
            .filter(|(id, _)| *id == 2)
            .all(|(_, action)| *action == SuppressDuplicate)
    );
    history.settle_confirmed(3, &mut out).unwrap();
    assert_eq!(out.actions.last(), Some(&(2, AdmitConfirmed)));
    assert_eq!(history.pending(), 0);
}
#[test]
fn partial_settlement_locks_replay_and_retries_in_key_order() {
    let mut history = History::default();
    let mut out = Output {
        fail: Some(2),
        ..Default::default()
    };
    history.begin_replay_batch(0, 1, 4).unwrap();
    history.record_tick_cues(0, &[]).unwrap();
    history
        .record_tick_cues(1, &[3, 1, 2].map(|id| Intent(1, id, ConfirmedOnly, 0)))
        .unwrap();
    assert_eq!(
        history.settle_confirmed(1, &mut out),
        Err(CueError::InvalidBatch)
    );
    history.finish_replay_batch(&mut out).unwrap();
    assert_eq!(
        history.settle_confirmed(1, &mut out),
        Err(CueError::Publication(2))
    );
    assert_eq!(history.confirmed_tick(), None);
    assert_eq!(
        history.begin_replay_batch(1, 2, 5),
        Err(CueError::Rejected(ReportInvalidHorizon))
    );
    out.fail = None;
    for tick in [0, 1, 1, 0] {
        history.settle_confirmed(tick, &mut out).unwrap();
    }
    assert_eq!(history.confirmed_tick(), Some(1));
    assert_eq!(out.actions, [1, 2, 3].map(|id| (id, AdmitConfirmed)));
}
#[test]
fn invalid_input_does_not_commit_generation_or_cancel_live_bindings() {
    let mut h = History::default();
    let mut out = Output::default();
    let a = Intent(4, 9, Speculative, 5);
    h.begin_replay_batch(4, 4, 2).unwrap();
    h.record_tick_cues(4, &[a]).unwrap();
    h.finish_replay_batch(&mut out).unwrap();
    for (first, last, generation) in [(5, 4, 2), (4, 4, 1), (4, u64::MAX, 2)] {
        assert!(h.begin_replay_batch(first, last, generation).is_err());
    }
    for (tick, cues) in [
        (5, vec![]),
        (4, vec![a, a]),
        (4, vec![Intent(5, 9, Speculative, 5)]),
        (4, vec![a; 257]),
    ] {
        h.begin_replay_batch(4, 5, 9).unwrap();
        assert!(h.record_tick_cues(tick, &cues).is_err());
        assert!(h.finish_replay_batch(&mut out).is_err());
    }
    h.begin_replay_batch(4, 5, 2).unwrap();
    h.record_tick_cues(4, &[]).unwrap();
    assert!(h.finish_replay_batch(&mut out).is_err());
    assert_eq!(out.actions, [(9, AdmitSpeculative)]);
    assert_eq!(h.pending(), 1);
}
#[test]
fn pressure_preflight_keeps_confirmed_tombstones_on_failed_eviction() {
    let mut h = History::default();
    let mut out = Output::default();
    let cues = |tick| {
        (0..256)
            .map(|i| Intent(tick, i, ConfirmedOnly, 1))
            .collect::<Vec<_>>()
    };
    h.begin_replay_batch(1, 64, 0).unwrap();
    for tick in 1..=64 {
        h.record_tick_cues(tick, &cues(tick)).unwrap();
    }
    h.finish_replay_batch(&mut out).unwrap();
    h.settle_confirmed(1, &mut out).unwrap();
    h.begin_replay_batch(65, 66, 1).unwrap();
    for tick in 65..=66 {
        h.record_tick_cues(tick, &cues(tick)).unwrap();
    }
    assert_eq!(
        h.finish_replay_batch(&mut out),
        Err(CueError::CueLedgerPressure)
    );
    let oldest = cues(1)[0].key();
    assert_eq!(h.binding(oldest), Some(&1));
    h.begin_replay_batch(65, 65, 0).unwrap();
    h.record_tick_cues(65, &cues(65)).unwrap();
    h.finish_replay_batch(&mut out).unwrap();
    assert_eq!(h.binding(oldest), None);
    assert_eq!(h.pending(), MAX_PRESENTATION_CUES);
}
#[test]
fn direct_journal_never_evicts_or_publishes_under_pressure() {
    let mut ledger = PresentationCueLedger::default();
    let ok = || Ok::<_, ()>(());
    for id in 0..MAX_PRESENTATION_CUES {
        assert_eq!(ledger.submit_confirmed(id, ok), Ok(AdmitConfirmed));
    }
    assert_eq!(
        ledger.submit_confirmed(0, || -> Result<(), ()> { panic!() }),
        Ok(SuppressDuplicate)
    );
    assert_eq!(
        ledger.submit_confirmed(usize::MAX, || -> Result<(), ()> { panic!() }),
        Err(CueError::CueLedgerPressure)
    );
    ledger.retire_where(|id| *id == 0);
    assert_eq!(ledger.submit_confirmed(usize::MAX, ok), Ok(AdmitConfirmed));
}

#[test]
fn revoking_an_unstarted_binding_allows_fresh_admission() {
    let mut h = History::default();
    let mut out = Output::default();
    let a = Intent(1, 1, Speculative, u8::MAX);
    for (batch, expected) in [(vec![a], 1), (vec![], 0), (vec![a], 1)] {
        h.begin_replay_batch(1, 1, 0).unwrap();
        h.record_tick_cues(1, &batch).unwrap();
        h.finish_replay_batch(&mut out).unwrap();
        assert_eq!(h.physical_starts(a.key()), expected);
    }
    assert_eq!(out.actions.last(), Some(&(1, AdmitSpeculative)));
}
