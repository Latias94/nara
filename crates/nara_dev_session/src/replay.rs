//! Paused, lease-controlled replay. Each StepFixed action acknowledges one resolved input
//! and returns its own post-step gameplay observation, including intermediate batch ticks.
mod input;
use crate::{DevSession, DevSessionError};
use nara_dev_protocol::{
    rebuild::{ReplayDriveMode, ReplayExecutionMode},
    session_rpc::*,
};
use nara_input::replay::{RecordedTick, ReplayEmptyFrame, ReplayLog, digest_hex};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplayDivergence {
    pub tick: u64,
    pub expected: String,
    pub actual: String,
    pub detail: String,
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResumableReplayReceipt {
    pub reached_tick: u64,
    pub continuation_tick: u64,
    pub mode: ReplayExecutionMode,
    pub drive_mode: ReplayDriveMode,
    pub diverged_ticks: Vec<u64>,
    pub matched_ticks: u64,
    pub t_plus_one_verified: bool,
    pub target_state_digest: String,
    pub final_state_digest: String,
    pub divergences: Vec<ReplayDivergence>,
}
#[derive(Debug, thiserror::Error)]
pub enum ReplayDriveError {
    #[error("invalid replay log: {0}")]
    InvalidLog(String),
    #[error("tick {tick}: {detail}")]
    InvalidStep { tick: u64, detail: String },
    #[error("regression diverged at tick {tick}: {detail} (expected {expected}, got {actual})")]
    Diverged {
        tick: u64,
        detail: String,
        expected: String,
        actual: String,
    },
    #[error(transparent)]
    Session(#[from] DevSessionError),
}
fn invalid(tick: u64, detail: impl ToString) -> ReplayDriveError {
    ReplayDriveError::InvalidStep {
        tick,
        detail: detail.to_string(),
    }
}

type Event = (String, Option<u64>, Option<u64>, Vec<i64>);
fn events(entry: &RecordedTick) -> Option<Vec<Event>> {
    entry.sample.as_ref()?;
    Some(
        entry
            .sample
            .iter()
            .flat_map(|s| &s.events)
            .map(|e| (e.kind.clone(), e.actor, e.target, e.payload.clone()))
            .collect(),
    )
}
#[derive(Deserialize)]
struct Sample {
    digest: [u8; 32],
    events: Vec<Event>,
    events_match: Option<bool>,
    delta: Duration,
}

#[derive(Default)]
pub struct Recording {
    log: ReplayLog,
}
impl Recording {
    pub fn decode(
        bytes: &[u8],
        decode: impl FnOnce(&[u8]) -> std::io::Result<ReplayLog>,
    ) -> std::io::Result<Self> {
        let log = decode(bytes)?;
        log.validate()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(Self { log })
    }
    pub(crate) fn validate_target(&self, target: u64) -> Result<(), ReplayDriveError> {
        validate_target(&self.log, target)
    }
    pub fn last_tick(&self) -> u64 {
        self.log.ticks().last().map_or(0, |t| t.tick)
    }
    pub fn drive(
        &self,
        session: &mut DevSession,
        target: u64,
        mode: ReplayExecutionMode,
        drive: ReplayDriveMode,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<ResumableReplayReceipt, ReplayDriveError> {
        self.catch_up(session, target, mode, drive, stop)?
            .continue_once(session, stop)
    }
    pub(crate) fn catch_up(
        &self,
        session: &mut DevSession,
        target: u64,
        mode: ReplayExecutionMode,
        drive: ReplayDriveMode,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<CaughtUp, ReplayDriveError> {
        catch_up(session, &self.log, target, mode, drive, stop)
    }
}
impl From<ReplayLog> for Recording {
    fn from(log: ReplayLog) -> Self {
        Self { log }
    }
}

/// Drive a fresh paused session through the target prefix and a neutral continuation.
pub fn drive_resumable_replay(
    session: &mut DevSession,
    log: &ReplayLog,
    target: u64,
    mode: ReplayExecutionMode,
    drive: ReplayDriveMode,
) -> Result<ResumableReplayReceipt, ReplayDriveError> {
    catch_up(session, log, target, mode, drive, &mut || false)?
        .continue_once(session, &mut || false)
}

pub(crate) struct CaughtUp {
    receipt: ResumableReplayReceipt,
    epoch: u64,
}
fn check(stamp: SessionSampleStamp, epoch: u64, tick: u64) -> Result<(), ReplayDriveError> {
    if stamp.session_epoch != epoch || stamp.fixed_tick != tick || !stamp.paused {
        return Err(invalid(
            tick,
            format!("expected paused session {epoch}, got {stamp:?}"),
        ));
    }
    Ok(())
}
fn validate_target(log: &ReplayLog, target: u64) -> Result<(), ReplayDriveError> {
    if target == 0 {
        return Ok(());
    }
    if target > log.ticks().len() as u64
        || log
            .ticks()
            .iter()
            .take(target as usize)
            .enumerate()
            .any(|(i, t)| t.tick != i as u64 + 1)
    {
        return Err(invalid(
            target,
            "supply --replay covering ticks 1 through target, or explicitly reset with --target-tick 0",
        ));
    }
    log.validate()
        .map_err(|e| ReplayDriveError::InvalidLog(e.to_string()))
}
fn cancellable(stop: &mut dyn FnMut() -> bool) -> impl Fn() -> bool + '_ {
    let stop = std::cell::RefCell::new(stop);
    move || stop.borrow_mut()()
}
fn catch_up(
    session: &mut DevSession,
    log: &ReplayLog,
    target: u64,
    mode: ReplayExecutionMode,
    drive_mode: ReplayDriveMode,
    stop: &mut dyn FnMut() -> bool,
) -> Result<CaughtUp, ReplayDriveError> {
    validate_target(log, target)?;
    let start = session
        .observe_cancellable(
            ObserveRequest {
                view: ObserveView::Status,
                filter: Default::default(),
                fence: None,
                max_bytes: None,
            },
            cancellable(stop),
        )?
        .stamp;
    let epoch = start.session_epoch;
    check(start, epoch, 0)?;
    let mut receipt = ResumableReplayReceipt {
        reached_tick: 0,
        continuation_tick: 0,
        mode,
        drive_mode,
        diverged_ticks: vec![],
        matched_ticks: 0,
        t_plus_one_verified: false,
        target_state_digest: String::new(),
        final_state_digest: String::new(),
        divergences: vec![],
    };
    let mut rest = &log.ticks()[..target as usize];
    while let Some(first) = rest.first() {
        let limit = match drive_mode {
            ReplayDriveMode::Batch => MAX_ACTIONS_PER_BATCH,
            ReplayDriveMode::PerTick => 1,
            ReplayDriveMode::HostFrame => {
                for frame in &first.preceding_empty_frames {
                    let r = session.run_op_cancellable(
                        RunOp::Action {
                            action_id: "nara.replay.boundary.v1".into(),
                            args: [(
                                "paused".into(),
                                matches!(frame, ReplayEmptyFrame::Paused).into(),
                            )]
                            .into_iter()
                            .collect(),
                        },
                        cancellable(stop),
                    )?;
                    check(r.stamp, epoch, first.tick - 1)?;
                    if r.ticks_executed != 0 {
                        return Err(invalid(first.tick, "empty frame advanced simulation"));
                    }
                }
                1 + rest
                    .iter()
                    .skip(1)
                    .take_while(|t| t.same_frame_continuation)
                    .count()
            }
        };
        if limit > MAX_ACTIONS_PER_BATCH {
            return Err(invalid(first.tick, "recorded frame exceeds RPC tick limit"));
        }
        let mut actions = vec![];
        let mut size = 512;
        for (index, entry) in rest.iter().take(limit).enumerate() {
            let call = input::action(
                entry.tick,
                index as u32,
                Some(entry),
                false,
                drive_mode == ReplayDriveMode::HostFrame,
                mode == ReplayExecutionMode::Regression,
            );
            size += serde_json::to_vec(&call)
                .map_err(|e| invalid(entry.tick, e))?
                .len()
                + 1;
            if size > MAX_SESSION_RPC_REQUEST_BYTES {
                if index == 0 || drive_mode == ReplayDriveMode::HostFrame {
                    return Err(invalid(entry.tick, "input exceeds RPC budget"));
                }
                break;
            }
            actions.push(call);
        }
        let count = actions.len();
        let r = session.run_op_cancellable(
            RunOp::StepFixed {
                ticks: count as u32,
                inputs: vec![],
                actions,
            },
            cancellable(stop),
        )?;
        let n = r.ticks_executed as usize;
        if n == 0 || n > count || r.action_receipts.len() != n {
            return Err(invalid(first.tick, "incomplete batch receipts"));
        }
        check(r.stamp, epoch, receipt.reached_tick + n as u64)?;
        for (i, ack) in r.action_receipts.into_iter().enumerate() {
            let entry = &rest[i];
            let tick = entry.tick;
            let sample = verified_sample(ack, i, tick)?;
            if sample.delta != entry.delta {
                return Err(invalid(tick, "fixed delta changed"));
            }
            let actual = digest_hex(sample.digest);
            let causal = sample.events_match.map_or_else(
                || events(entry).is_some_and(|expected| sample.events != expected),
                |matched| !matched,
            );
            if causal || sample.digest != entry.digest {
                let detail = if causal {
                    "ordered causal events differ"
                } else {
                    "state digest differs"
                }
                .to_string();
                let expected = digest_hex(entry.digest);
                if mode == ReplayExecutionMode::Regression {
                    return Err(ReplayDriveError::Diverged {
                        tick,
                        detail,
                        expected,
                        actual,
                    });
                }
                receipt.diverged_ticks.push(tick);
                receipt.divergences.push(ReplayDivergence {
                    tick,
                    expected,
                    actual: actual.clone(),
                    detail,
                });
            } else {
                receipt.matched_ticks += 1;
            }
            receipt.reached_tick = tick;
            receipt.target_state_digest = actual;
        }
        if n != count && drive_mode != ReplayDriveMode::Batch {
            return Err(invalid(first.tick + n as u64, "short fixed batch"));
        }
        rest = &rest[n..];
    }
    let digest = observe_digest(session, epoch, target, stop)?;
    if drive_mode != ReplayDriveMode::HostFrame
        && target != 0
        && receipt.target_state_digest != digest
    {
        return Err(invalid(target, "state changed while paused"));
    }
    if target == 0 {
        receipt.target_state_digest = digest;
    }
    Ok(CaughtUp { receipt, epoch })
}
fn verified_sample(
    ack: ActionReceipt,
    index: usize,
    tick: u64,
) -> Result<Sample, ReplayDriveError> {
    if !ack.ok || ack.tick != tick || ack.index != index || ack.action_id != input::ACTION {
        return Err(invalid(
            tick,
            ack.error
                .unwrap_or_else(|| "invalid input acknowledgment".into()),
        ));
    }
    serde_json::from_value(ack.value.unwrap_or_default()).map_err(|e| invalid(tick, e))
}
fn observe_digest(
    session: &mut DevSession,
    epoch: u64,
    tick: u64,
    stop: &mut dyn FnMut() -> bool,
) -> Result<String, ReplayDriveError> {
    let obs = session.observe_cancellable(
        ObserveRequest {
            view: ObserveView::Snapshot,
            filter: Default::default(),
            fence: Some(SessionFence {
                session_epoch: Some(epoch),
                fixed_tick: Some(tick),
                ..Default::default()
            }),
            max_bytes: Some(MAX_OBSERVE_FOCUSED_BYTES),
        },
        cancellable(stop),
    )?;
    check(obs.stamp, epoch, tick)?;
    serde_json::from_value(obs.data["state_digest"].clone())
        .map(digest_hex)
        .map_err(|_| {
            invalid(
                tick,
                "missing gameplay state digest, register DevRuntimeProviders::set_replay_observer",
            )
        })
}
impl CaughtUp {
    pub(crate) fn continue_once(
        mut self,
        session: &mut DevSession,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<ResumableReplayReceipt, ReplayDriveError> {
        let tick = self.receipt.reached_tick + 1;
        let digest = continue_tick(session, self.epoch, tick, true, stop)?;
        self.receipt.continuation_tick = tick;
        self.receipt.final_state_digest = digest;
        self.receipt.t_plus_one_verified = true;
        Ok(self.receipt)
    }
}
/// Apply a fresh neutral action snapshot, never the next baseline entry.
pub fn continue_tick(
    session: &mut DevSession,
    epoch: u64,
    tick: u64,
    clear_buffer: bool,
    stop: &mut dyn FnMut() -> bool,
) -> Result<String, ReplayDriveError> {
    let r = session.run_op_cancellable(
        RunOp::StepFixed {
            ticks: 1,
            inputs: vec![],
            actions: vec![input::action(tick, 0, None, clear_buffer, false, false)],
        },
        cancellable(stop),
    )?;
    check(r.stamp, epoch, tick)?;
    if r.ticks_executed != 1 || r.action_receipts.len() != 1 {
        return Err(invalid(tick, "missing continuation receipt"));
    }
    let sample = verified_sample(
        r.action_receipts
            .into_iter()
            .next()
            .ok_or_else(|| invalid(tick, "missing input"))?,
        0,
        tick,
    )?;
    let digest = observe_digest(session, epoch, tick, stop)?;
    if digest != digest_hex(sample.digest) {
        return Err(invalid(tick, "unstable continuation digest"));
    }
    Ok(digest)
}
