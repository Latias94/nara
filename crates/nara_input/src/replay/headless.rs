use std::{num::NonZeroU32, time::Duration};

use nara_app::{App, AppRunError, PluginError};

use super::{
    FixedActionState, FixedInputReplay, Mode, RecordedActions, RecordedTick, ReplayEmptyFrame,
    ReplayError, ReplayLog, ReplayMetadata, ReplayObservation, ReplayVerification,
    ReplayVerificationReport, SimulationObserver,
};

/// The actual clock, resolved input, and observation of a completed headless step.
#[derive(Debug)]
pub struct HeadlessReplayStep {
    pub tick: u64,
    pub delta: Duration,
    pub actions: RecordedActions,
    pub observation: ReplayObservation,
}

#[derive(Debug, thiserror::Error)]
pub enum HeadlessReplayError<E> {
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error("headless simulation failed at tick {tick}: {error}")]
    Step { tick: u64, error: E },
}

/// Replays from an already initialized simulation using only in-memory inputs. The driver must
/// apply the recorded actions and delta, execute exactly one fixed step and observe its result.
/// Return the clock and resolved actions from the simulation for that step.
/// The returned log can be compared under either verification tier on any supported target.
///
/// A `wasm32-unknown-unknown` replay probe can expose this driver to `nara replay run --wasm`.
/// Export `nara_replay_run(baseline: &[u8]) -> Result<Vec<u8>, wasm_bindgen::JsError>` with
/// `#[wasm_bindgen]`, decode the baseline JSON bytes and return the resulting log as JSON bytes.
pub fn run_headless_replay<E>(
    baseline: &ReplayLog,
    metadata: ReplayMetadata,
    mut step: impl FnMut(&RecordedTick) -> Result<HeadlessReplayStep, E>,
) -> Result<ReplayLog, HeadlessReplayError<E>> {
    baseline.validate()?;
    let mut observed = ReplayLog::default()
        .with_metadata(metadata)
        .map_err(ReplayError::from)?;
    for entry in baseline.ticks() {
        let HeadlessReplayStep {
            tick,
            delta,
            actions,
            observation,
        } = step(entry).map_err(|error| HeadlessReplayError::Step {
            tick: entry.tick,
            error,
        })?;
        entry.check_clock(tick, delta)?;
        observed.push_tick_in_frame(
            tick,
            delta,
            actions,
            observation,
            entry.same_frame_continuation,
            entry.preceding_empty_frames.clone(),
        )?;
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

/// Reproduces a log in an app with the same starting simulation and
/// [`super::FixedInputReplayPlugin`] installed. `FixedPreStep` publishes the recorded input and
/// `FixedUpdate` runs the simulation. Fixed states and fixed messages advance once per tick.
/// Recorded frame groups share one display state transition and cleanup. Empty display frames
/// run with zero elapsed time and their recorded pause status. Replay uses committed service
/// state and leaves asynchronous completions and saves for live updates.
///
/// For a suffix starting inside a frame, restore the checkpoint from the preceding tick of the
/// elapsed frame or exact batch. The checkpoint supplies the active cadence and remaining tick
/// budget. Its clocks are checked before entering replay mode. [`App::resume_fixed_frame`]
/// finishes that group and its cleanup. Later groups run as exact headless frames.
///
/// Gameplay that depends on display-frame [`nara_app::VirtualTime::delta`] or mutations in
/// `PreUpdate` and `Update` is outside the deterministic contract. Use
/// [`App::add_fixed_message`] and [`App::insert_fixed_state`] for cross-framerate or rollback
/// determinism. An exit request returns the completed prefix. Input returns to live mode when
/// the run ends.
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
    let world = app.world();
    if !world.contains_resource::<FixedActionState>()
        || !world
            .get_resource::<FixedInputReplay>()
            .is_some_and(|replay| matches!(replay.mode, Mode::Live))
    {
        return Err(ReplayAppError::Unavailable);
    }
    let frames = baseline
        .ticks()
        .chunk_by(|_, next| next.same_frame_continuation)
        .map(|frame| {
            let steps = u32::try_from(frame.len())
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or(ReplayError::InvalidLog)?;
            Ok((
                frame[0].same_frame_continuation,
                frame[0].preceding_empty_frames.clone(),
                frame[0].delta,
                steps,
            ))
        })
        .collect::<Result<Vec<_>, ReplayError>>()?;
    if let Some(&(true, _, delta, steps)) = frames.first() {
        let next_tick = app.validate_fixed_frame_resume(delta, steps)?;
        baseline.ticks()[0].check_clock(next_tick, delta)?;
    }
    let mut replay = app.world_mut()?.resource_mut::<FixedInputReplay>();
    replay.mode = Mode::Reproducing {
        log: baseline,
        observe,
        cursor: 0,
        empty_frames: Default::default(),
    };
    replay.error = None;
    replay.causal_divergence = None;
    let steps = (|| -> Result<bool, AppRunError> {
        for (resuming, empty_frames, delta, steps) in frames {
            for frame in empty_frames {
                if app
                    .advance_simulation_frame_boundary(frame == ReplayEmptyFrame::Paused)?
                    .exit
                    .is_some()
                {
                    return Ok(true);
                }
            }
            let outcome = if resuming {
                app.resume_fixed_frame(delta, steps)?
            } else {
                app.step_fixed_simulation_batch(delta, steps)?
            };
            if outcome.exit.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    let (mut log, cursor, error) = FixedInputReplay::finish_reproduction(app.world_mut()?)
        .ok_or(ReplayAppError::Unavailable)?;
    if let Some(source) = error {
        log.ticks.truncate(cursor);
        return Err(ReplayAppError::FixedStep {
            completed: Box::new(log),
            source,
        });
    }
    if steps? {
        log.ticks.truncate(cursor);
    } else if cursor != log.ticks.len() {
        return Err(ReplayAppError::Unavailable);
    }
    Ok(log)
}
