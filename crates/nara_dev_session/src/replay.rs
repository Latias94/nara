//! Paused, lease-controlled replay. Each StepFixed action acknowledges one resolved input
//! and returns its own post-step gameplay observation, including intermediate batch ticks.
mod input;
use crate::{DevSession, DevSessionError};
use nara_dev_protocol::{
    rebuild::{ReplayDriveMode, ReplayExecutionMode},
    session_rpc::*,
};
use nara_input::replay::{RecordedTick, ReplayLog, digest_hex};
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
fn events(entry: &RecordedTick) -> Vec<Event> {
    entry
        .sample
        .iter()
        .flat_map(|s| &s.events)
        .map(|e| (e.kind.clone(), e.actor, e.target, e.payload.clone()))
        .collect()
}
#[derive(Deserialize)]
struct Sample {
    digest: [u8; 32],
    events: Vec<Event>,
    delta: Duration,
}

/// The public RecordedTick::load_input projection omits per-seat buffer clears. Retain
/// them from the same bounded JSON bytes when loading a serialized recording.
#[derive(Default)]
pub struct Recording {
    log: ReplayLog,
    clears: Option<std::collections::BTreeMap<u64, Vec<u32>>>,
}
impl Recording {
    pub fn decode(
        bytes: &[u8],
        decode: impl FnOnce(&[u8]) -> std::io::Result<ReplayLog>,
    ) -> std::io::Result<Self> {
        #[derive(Deserialize)]
        struct Clears {
            #[serde(default)]
            buffer_discards: Vec<u32>,
        }
        #[derive(Deserialize)]
        struct Entry {
            tick: u64,
            actions: Clears,
        }
        #[derive(Deserialize)]
        struct Data {
            ticks: Vec<Entry>,
        }
        let log = decode(bytes)?;
        log.validate().map_err(std::io::Error::other)?;
        let data: Data = serde_json::from_slice(bytes)?;
        let clears = data
            .ticks
            .into_iter()
            .filter(|e| !e.actions.buffer_discards.is_empty())
            .map(|e| (e.tick, e.actions.buffer_discards))
            .collect();
        Ok(Self {
            log,
            clears: Some(clears),
        })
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
    ) -> Result<ResumableReplayReceipt, ReplayDriveError> {
        self.catch_up(session, target, mode, drive)?
            .continue_once(session)
    }
    pub(crate) fn catch_up(
        &self,
        session: &mut DevSession,
        target: u64,
        mode: ReplayExecutionMode,
        drive: ReplayDriveMode,
    ) -> Result<CaughtUp, ReplayDriveError> {
        catch_up(
            session,
            &self.log,
            self.clears.as_ref(),
            target,
            mode,
            drive,
        )
    }
}
impl From<ReplayLog> for Recording {
    fn from(log: ReplayLog) -> Self {
        Self {
            log,
            ..Default::default()
        }
    }
}

/// Drive a fresh paused session through the target prefix and a neutral continuation.
/// For inputs with per-seat buffer discards, use [Recording::decode] to retain those
/// commands, which are private in the in-memory log.
pub fn drive_resumable_replay(
    session: &mut DevSession,
    log: &ReplayLog,
    target: u64,
    mode: ReplayExecutionMode,
    drive: ReplayDriveMode,
) -> Result<ResumableReplayReceipt, ReplayDriveError> {
    catch_up(session, log, None, target, mode, drive)?.continue_once(session)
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
fn catch_up(
    session: &mut DevSession,
    log: &ReplayLog,
    clears: Option<&std::collections::BTreeMap<u64, Vec<u32>>>,
    target: u64,
    mode: ReplayExecutionMode,
    drive_mode: ReplayDriveMode,
) -> Result<CaughtUp, ReplayDriveError> {
    if !log.ticks().is_empty() || target != 0 {
        log.validate()
            .map_err(|e| ReplayDriveError::InvalidLog(e.to_string()))?;
    }
    if target > log.ticks().len() as u64 || log.ticks().first().is_some_and(|e| e.tick != 1) {
        return Err(invalid(target, "log must cover ticks 1 through target"));
    }
    if target != 0 && clears.is_none() {
        input::check_projection(log, target)?;
    }
    let start = session.observe_state()?.stamp;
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
                for _ in &first.preceding_empty_frames {
                    let r = session.run_op(RunOp::HostFrame { inputs: vec![] })?;
                    check(r.stamp, epoch, first.tick - 1)?;
                    if r.ticks_executed != 0 {
                        return Err(invalid(first.tick, "empty frame advanced simulation"));
                    }
                }
                1 + rest
                    .iter()
                    .skip(1)
                    .take_while(|t| t.same_frame_continuation)
                    .take(MAX_ACTIONS_PER_BATCH - 1)
                    .count()
            }
        };
        let mut actions = vec![];
        let mut size = 512;
        for (index, entry) in rest.iter().take(limit).enumerate() {
            let clears = clears
                .and_then(|r| r.get(&entry.tick))
                .map_or(&[][..], Vec::as_slice);
            let call = input::action(
                entry.tick,
                index as u32,
                Some(entry),
                clears,
                mode == ReplayExecutionMode::Regression,
            );
            size += serde_json::to_vec(&call)
                .map_err(|e| invalid(entry.tick, e))?
                .len()
                + 1;
            if size > MAX_SESSION_RPC_REQUEST_BYTES {
                if index == 0 {
                    return Err(invalid(entry.tick, "input exceeds RPC budget"));
                }
                break;
            }
            actions.push(call);
        }
        let count = actions.len();
        let r = session.run_op(RunOp::StepFixed {
            ticks: count as u32,
            inputs: vec![],
            actions,
        })?;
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
            let causal = sample.events != events(entry);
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
        if n != count {
            return Err(invalid(first.tick + n as u64, "short fixed batch"));
        }
        rest = &rest[n..];
    }
    let digest = observe_digest(session, epoch, target)?;
    if target != 0 && receipt.target_state_digest != digest {
        return Err(invalid(target, "state changed while paused"));
    }
    receipt.target_state_digest = digest;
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
) -> Result<String, ReplayDriveError> {
    let obs = session.observe(ObserveRequest {
        view: ObserveView::Snapshot,
        filter: Default::default(),
        fence: Some(SessionFence {
            session_epoch: Some(epoch),
            fixed_tick: Some(tick),
            ..Default::default()
        }),
        max_bytes: Some(MAX_OBSERVE_FOCUSED_BYTES),
    })?;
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
    ) -> Result<ResumableReplayReceipt, ReplayDriveError> {
        let tick = self.receipt.reached_tick + 1;
        let digest = continue_tick(session, self.epoch, tick)?;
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
) -> Result<String, ReplayDriveError> {
    let r = session.run_op(RunOp::StepFixed {
        ticks: 1,
        inputs: vec![],
        actions: vec![input::action(tick, 0, None, &[], false)],
    })?;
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
    let digest = observe_digest(session, epoch, tick)?;
    if digest != digest_hex(sample.digest) {
        return Err(invalid(tick, "unstable continuation digest"));
    }
    Ok(digest)
}
