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

/// Reproduces an entire log in an initialized or fresh app with the same starting simulation and
/// the [`super::FixedInputReplayPlugin`] installed.
/// The normal fixed schedule supplies actions and observes the authoritative state once per
/// tick. Recorded frame groups share one display state transition and cleanup. Empty display
/// boundaries run with zero elapsed time and their recorded pause status. An exit request
/// returns the completed prefix. Input returns to live mode when the run ends.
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
    if !world.contains_resource::<FixedActionState>() {
        return Err(ReplayAppError::Unavailable);
    }
    let Some(mut replay) = world.get_resource_mut::<FixedInputReplay>() else {
        return Err(ReplayAppError::Unavailable);
    };
    if !matches!(replay.mode, Mode::Live) {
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
                frame[0].preceding_empty_frames.clone(),
                frame[0].delta,
                steps,
            ))
        })
        .collect::<Result<Vec<_>, ReplayError>>()?;
    replay.mode = Mode::Reproducing {
        log: baseline,
        observe,
        cursor: 0,
    };
    replay.error = None;
    replay.causal_divergence = None;
    let steps = (|| -> Result<bool, AppRunError> {
        for (empty_frames, delta, steps) in frames {
            for frame in empty_frames {
                if app
                    .update_display_boundary(frame == ReplayEmptyFrame::Paused)?
                    .exit
                    .is_some()
                {
                    return Ok(true);
                }
            }
            if app.step_fixed_batch(delta, steps)?.exit.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    let world = app.world_mut()?;
    let (error, mode) =
        world.resource_scope(|world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            let error = replay.error();
            let mode = std::mem::take(&mut replay.mode);
            replay.stop(&mut world.resource_mut::<FixedActionState>());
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
    if steps? {
        log.ticks.truncate(cursor);
    } else if cursor != log.ticks.len() {
        return Err(ReplayAppError::Unavailable);
    }
    Ok(log)
}
