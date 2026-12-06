use nara_app::{App, AppRunError, PluginError};

use super::{
    FixedInput, FixedInputReplay, Mode, RecordedTick, ReplayError, ReplayLog, ReplayMetadata,
    ReplayObservation, ReplayVerification, ReplayVerificationReport, SimulationObserver,
};

#[derive(Debug, thiserror::Error)]
pub enum HeadlessReplayError<E> {
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error("headless simulation failed at tick {tick}: {error}")]
    Step { tick: u64, error: E },
}

/// Replays from an already initialized simulation using only in-memory inputs. The driver must
/// apply the recorded actions and delta, execute exactly one fixed step and observe its result.
/// The returned log can be compared under either verification tier on any supported target.
///
/// A `wasm32-unknown-unknown` replay probe can expose this driver to `nara replay run --wasm`.
/// Export `nara_replay_run(baseline: &[u8]) -> Result<Vec<u8>, wasm_bindgen::JsError>` with
/// `#[wasm_bindgen]`, decode the baseline JSON bytes and return the resulting log as JSON bytes.
pub fn run_headless_replay<E>(
    baseline: &ReplayLog,
    metadata: ReplayMetadata,
    mut step: impl FnMut(&RecordedTick) -> Result<ReplayObservation, E>,
) -> Result<ReplayLog, HeadlessReplayError<E>> {
    baseline.validate()?;
    let mut observed = ReplayLog::default()
        .with_metadata(metadata)
        .map_err(ReplayError::from)?;
    for entry in baseline.ticks() {
        let tick = entry.tick;
        let observation = step(entry).map_err(|error| HeadlessReplayError::Step { tick, error })?;
        observed.push_tick(tick, entry.delta, entry.actions.clone(), observation)?;
    }
    Ok(observed)
}

#[derive(Debug, thiserror::Error)]
pub enum ReplayAppError {
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error(transparent)]
    Plugin(#[from] PluginError),
    #[error(transparent)]
    Frame(#[from] AppRunError),
    #[error("fixed replay stopped after {steps} completed ticks: {source}", steps = completed.ticks().len())]
    FixedStep {
        completed: Box<ReplayLog>,
        #[source]
        source: ReplayError,
    },
    #[error("headless app replay requires FixedInputReplayPlugin and a live input session")]
    Unavailable,
}

impl ReplayAppError {
    /// Turns a fixed-step failure into a report using the completed observations.
    #[must_use]
    pub fn verification_report(
        &self,
        baseline: &ReplayLog,
        verification: &ReplayVerification,
    ) -> Option<ReplayVerificationReport> {
        if baseline.validate().is_err() {
            return Some(ReplayVerificationReport::invalid_expected(
                baseline,
                verification.tier(),
            ));
        }
        let Self::FixedStep { completed, source } = self else {
            return None;
        };
        ReplayVerificationReport::stopped(baseline, completed, verification, *source)
    }
}

/// Reproduces an entire log in a fresh app with the [`super::FixedInputReplayPlugin`] installed.
/// The normal fixed schedule supplies actions and observes the authoritative state once per
/// tick. This collects the full journal for comparisons that allow causal events to move
/// between ticks. Input returns to live mode when the run ends.
pub fn run_app_replay(
    app: &mut App,
    baseline: ReplayLog,
    metadata: ReplayMetadata,
    observe: SimulationObserver,
) -> Result<ReplayLog, ReplayAppError> {
    baseline.validate()?;
    let baseline = baseline
        .with_metadata(metadata)
        .map_err(ReplayError::from)?;
    let world = app.world_mut()?;
    if !world.contains_resource::<FixedInput>() {
        return Err(ReplayAppError::Unavailable);
    }
    let Some(mut replay) = world.get_resource_mut::<FixedInputReplay>() else {
        return Err(ReplayAppError::Unavailable);
    };
    if !matches!(replay.mode, Mode::Live) {
        return Err(ReplayAppError::Unavailable);
    }
    let ticks = baseline.ticks().len();
    let deltas = baseline
        .ticks()
        .iter()
        .map(|entry| entry.delta)
        .collect::<Vec<_>>();
    replay.mode = Mode::Reproducing {
        log: baseline,
        observe,
        cursor: 0,
    };
    replay.error = None;
    replay.causal_divergence = None;
    let steps = deltas
        .into_iter()
        .try_for_each(|delta| app.step_fixed(delta).map(|_| ()));
    let world = app.world_mut()?;
    let (error, mode) =
        world.resource_scope(|world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            let error = replay.error();
            let mode = std::mem::take(&mut replay.mode);
            replay.stop(&mut world.resource_mut::<FixedInput>());
            (error, mode)
        });
    let Mode::Reproducing {
        mut log, cursor, ..
    } = mode
    else {
        return Err(ReplayAppError::Unavailable);
    };
    if let Some(source) = error {
        log.ticks.truncate(cursor);
        return Err(ReplayAppError::FixedStep {
            completed: Box::new(log),
            source,
        });
    }
    steps?;
    if cursor != ticks {
        return Err(ReplayAppError::Unavailable);
    }
    Ok(log)
}
