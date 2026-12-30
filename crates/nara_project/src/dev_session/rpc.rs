use super::{
    CONTROL_TIMEOUT, DevSession, DevSessionError, RequestPolicy,
    events::{EventRecord, EventSpool, now_epoch_ms},
};
use nara_dev_protocol::{
    dev_channel::{DevChannelFrame, DevFrameKind, TOPIC_EVENTS, TOPIC_SESSION_RPC},
    session_rpc::*,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

const EVENT_CAPACITY: usize = 256;
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Inbox {
    events: VecDeque<DevEventEnvelope>,
    local_drops: u64,
    channel_drops: u64,
    reply: Option<io::Result<SessionRpcResponse>>,
}

impl Inbox {
    // The exclusive session borrow permits just one in-flight RPC. Late replies to
    // expired calls must never satisfy another call (including a control request).
    pub(super) fn accept(
        &mut self,
        frame: DevChannelFrame,
        waiting: Option<u64>,
        last_runtime_dropped: &mut u64,
    ) -> bool {
        match frame.topic.as_str() {
            TOPIC_SESSION_RPC if frame.kind == DevFrameKind::Ack => {
                let reply = wire::decode_response(&frame);
                // Late acknowledgements can still advance the cumulative loss counter.
                let drops = match &reply {
                    Ok(SessionRpcResponse::Observe(r)) => r.stamp.runtime_dropped_events,
                    Ok(SessionRpcResponse::Run(r)) => r.stamp.runtime_dropped_events,
                    Ok(SessionRpcResponse::Checkpoint(r)) => r.stamp.runtime_dropped_events,
                    Ok(SessionRpcResponse::Patch(r)) => r.stamp.runtime_dropped_events,
                    _ => 0,
                };
                if drops > *last_runtime_dropped {
                    self.local_drops = self
                        .local_drops
                        .saturating_add(drops - *last_runtime_dropped);
                    *last_runtime_dropped = drops;
                }
                if waiting == Some(frame.sequence) {
                    self.reply = Some(reply);
                    return true;
                }
            }
            TOPIC_EVENTS => match wire::decode_event(&frame) {
                Ok(mut event) => {
                    event.project_diagnostic();
                    if self.events.len() == EVENT_CAPACITY {
                        self.events.pop_front();
                        self.local_drops = self.local_drops.saturating_add(1);
                    }
                    self.events.push_back(event);
                }
                Err(_) => self.local_drops = self.local_drops.saturating_add(1),
            },
            _ => {}
        }
        false
    }
}

impl DevSession {
    #[cfg(feature = "replay")]
    pub(crate) fn poll_status(&mut self) -> Result<ObserveResponse, DevSessionError> {
        let request = ObserveRequest {
            view: ObserveView::Status,
            filter: ObserveFilter::default(),
            fence: None,
            max_bytes: None,
        };
        match self.rpc(
            SessionRpcRequest::Observe(request),
            Instant::now() + Duration::from_millis(150),
            || false,
        )? {
            SessionRpcResponse::Observe(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn observe_state(&mut self) -> Result<ObserveResponse, DevSessionError> {
        self.observe_state_cancellable(|| false)
    }

    pub fn observe_state_cancellable(
        &mut self,
        cancel: impl Fn() -> bool,
    ) -> Result<ObserveResponse, DevSessionError> {
        self.observe_state_until(Instant::now() + CONTROL_TIMEOUT, cancel)
    }
    pub(crate) fn observe_state_until(
        &mut self,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<ObserveResponse, DevSessionError> {
        self.observe_until(
            ObserveRequest {
                view: ObserveView::Status,
                filter: ObserveFilter::default(),
                fence: None,
                max_bytes: None,
            },
            deadline,
            cancel,
        )
    }

    fn lease(
        &mut self,
        deadline: Instant,
        cancel: &impl Fn() -> bool,
    ) -> Result<u64, DevSessionError> {
        self.reconcile_cancellable(deadline, cancel)?;
        self.lease_id.ok_or(DevSessionError::LeaseRequired)
    }

    fn rpc(
        &mut self,
        request: SessionRpcRequest,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<SessionRpcResponse, DevSessionError> {
        use SessionRpcRequest as Q;
        use SessionRpcResponse as R;
        let policy = match &request {
            Q::Observe(_)
            | Q::Checkpoint(CheckpointRequest {
                op: CheckpointOp::Capabilities,
                ..
            })
            | Q::Patch(PatchRequest {
                op: PatchOp::LookupOp { .. },
                ..
            }) => RequestPolicy::Observation,
            Q::Sync(_) => RequestPolicy::Replayable,
            // Even keyed writes require a receipt. Retire rather than assume replay succeeded.
            Q::Run(_) | Q::Patch(_) | Q::Checkpoint(_) => RequestPolicy::UncertainMutation,
        };
        let frame = wire::encode_request(&request)
            .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
        self.exchange(frame, policy, deadline, cancel, |session, seq| {
            session.receive(None, Some(seq))?;
            let Some(reply) = session.inbox.reply.take() else {
                return Ok(None);
            };
            let response = reply?;
            if let R::Error { code, message } = response {
                return Err(DevSessionError::RuntimeRejected { code, message });
            }
            if matches!(
                (&request, &response),
                (Q::Run(_), R::Run(_))
                    | (Q::Patch(_), R::Patch(_))
                    | (Q::Observe(_), R::Observe(_))
                    | (Q::Checkpoint(_), R::Checkpoint(_))
                    | (Q::Sync(_), R::Sync(_))
            ) {
                Ok(Some(response))
            } else {
                Err(wrong_reply())
            }
        })
    }

    pub fn observe(&mut self, request: ObserveRequest) -> Result<ObserveResponse, DevSessionError> {
        self.observe_cancellable(request, || false)
    }

    /// Late replies to cancelled observations are ignored by sequence number.
    pub fn observe_cancellable(
        &mut self,
        request: ObserveRequest,
        cancel: impl Fn() -> bool,
    ) -> Result<ObserveResponse, DevSessionError> {
        self.observe_until(request, Instant::now() + CONTROL_TIMEOUT, cancel)
    }
    fn observe_until(
        &mut self,
        request: ObserveRequest,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<ObserveResponse, DevSessionError> {
        let protected = request.filter.causal.is_some()
            || matches!(
                request.view,
                ObserveView::Ui
                    | ObserveView::Audio
                    | ObserveView::Perf
                    | ObserveView::Status
                    | ObserveView::Snapshot
            );
        match self.rpc(SessionRpcRequest::Observe(request), deadline, cancel)? {
            SessionRpcResponse::Observe(mut response) => {
                if response.view == ObserveView::Perf {
                    project_perf(&mut response.data);
                } else if protected {
                    project_causal(&mut response.data);
                }
                Ok(response)
            }
            _ => Err(wrong_reply()),
        }
    }

    pub fn run_op(&mut self, op: RunOp) -> Result<RunResponse, DevSessionError> {
        self.run_op_cancellable(op, || false)
    }

    pub fn run_op_cancellable(
        &mut self,
        op: RunOp,
        cancel: impl Fn() -> bool,
    ) -> Result<RunResponse, DevSessionError> {
        self.run_until(op, Instant::now() + RUN_TIMEOUT, cancel)
    }

    pub fn run_op_with_timeout(
        &mut self,
        op: RunOp,
        timeout: Duration,
    ) -> Result<RunResponse, DevSessionError> {
        self.run_until(op, super::deadline_after(timeout)?, || false)
    }

    fn run_until(
        &mut self,
        op: RunOp,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<RunResponse, DevSessionError> {
        let lease_id = self.lease(deadline, &cancel)?;
        match self.rpc(
            SessionRpcRequest::Run(RunRequest { lease_id, op }),
            deadline,
            cancel,
        )? {
            SessionRpcResponse::Run(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn patch(&mut self, op: PatchOp) -> Result<PatchResponse, DevSessionError> {
        self.patch_cancellable(op, || false)
    }

    pub fn patch_cancellable(
        &mut self,
        op: PatchOp,
        cancel: impl Fn() -> bool,
    ) -> Result<PatchResponse, DevSessionError> {
        self.patch_until(op, Instant::now() + CONTROL_TIMEOUT, cancel)
    }
    fn patch_until(
        &mut self,
        op: PatchOp,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<PatchResponse, DevSessionError> {
        let lease_id = self.lease(deadline, &cancel)?;
        match self.rpc(
            SessionRpcRequest::Patch(PatchRequest { lease_id, op }),
            deadline,
            cancel,
        )? {
            SessionRpcResponse::Patch(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn sync(
        &mut self,
        target_stage: ReloadSyncStage,
        paths: Vec<String>,
        timeout: Duration,
    ) -> Result<ReloadSyncReceipt, DevSessionError> {
        self.sync_cancellable(target_stage, paths, timeout, || false)
    }

    pub fn sync_cancellable(
        &mut self,
        target_stage: ReloadSyncStage,
        paths: Vec<String>,
        timeout: Duration,
        cancel: impl Fn() -> bool,
    ) -> Result<ReloadSyncReceipt, DevSessionError> {
        self.sync_until(
            target_stage,
            paths,
            timeout,
            super::deadline_after(timeout.saturating_add(CONTROL_TIMEOUT))?,
            cancel,
        )
    }
    fn sync_until(
        &mut self,
        target_stage: ReloadSyncStage,
        paths: Vec<String>,
        timeout: Duration,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<ReloadSyncReceipt, DevSessionError> {
        let lease_id = self.lease(deadline, &cancel)?;
        let timeout_ms = Some(timeout.as_millis().try_into().map_err(|_| {
            DevSessionError::InvalidSpec("timeout exceeds u64 milliseconds".into())
        })?);
        let req = SyncRequest {
            lease_id,
            target_stage,
            paths,
            timeout_ms,
        };
        // Give a runtime timeout receipt time to reach the client.
        match self.rpc(SessionRpcRequest::Sync(req), deadline, cancel)? {
            SessionRpcResponse::Sync(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn checkpoint(&mut self, op: CheckpointOp) -> Result<CheckpointResponse, DevSessionError> {
        self.checkpoint_cancellable(op, || false)
    }

    pub fn checkpoint_cancellable(
        &mut self,
        op: CheckpointOp,
        cancel: impl Fn() -> bool,
    ) -> Result<CheckpointResponse, DevSessionError> {
        self.checkpoint_until(op, Instant::now() + CONTROL_TIMEOUT, cancel)
    }
    fn checkpoint_until(
        &mut self,
        op: CheckpointOp,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<CheckpointResponse, DevSessionError> {
        let lease_id = if op == CheckpointOp::Capabilities {
            None
        } else {
            Some(self.lease(deadline, &cancel)?)
        };
        match self.rpc(
            SessionRpcRequest::Checkpoint(CheckpointRequest { lease_id, op }),
            deadline,
            cancel,
        )? {
            SessionRpcResponse::Checkpoint(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    /// Flush queued and immediately available events, including those preceding EOF.
    pub fn drain_events(&mut self, spool: &EventSpool) -> Result<usize, DevSessionError> {
        let mut records = Vec::new();
        let mut result = Ok(None);
        for _ in 0..=EVENT_CAPACITY / 16 {
            result = self.receive(None, None);
            let n = self.inbox.events.len();
            records.extend(self.inbox.events.drain(..).map(|event| EventRecord {
                seq: 0,
                timestamp_ms: now_epoch_ms(),
                truncated: false,
                session_epoch: event.session_epoch,
                fixed_tick: event.fixed_tick,
                frame_index: event.frame_index,
                scene_revision: event.scene_revision,
                channel: event.channel,
                level: event.level,
                code: event.code,
                message: event.message,
                data_json: event.data_json,
            }));
            if result.is_err() || n < 16 {
                break;
            }
        }
        let dropped = self.channel.dropped_non_control_frames();
        let losses = dropped
            .saturating_sub(self.inbox.channel_drops)
            .saturating_add(std::mem::take(&mut self.inbox.local_drops));
        self.inbox.channel_drops = dropped;
        spool.append_batch(&mut records, losses);
        result.map(|_| records.len())
    }
}
fn wrong_reply() -> DevSessionError {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected session RPC response kind",
    )
    .into()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncArgs {
    stage: ReloadSyncStage,
    #[serde(default)]
    paths: Vec<String>,
    timeout_ms: Option<u64>,
}

enum Command {
    Observe(Box<ObserveRequest>),
    Run(RunOp),
    Patch(PatchOp),
    Sync(SyncArgs),
    Checkpoint(CheckpointOp),
}

fn parse(method: &str, mut args: Value) -> Result<Command, DevSessionError> {
    let fields = args
        .as_object_mut()
        .ok_or_else(|| DevSessionError::InvalidSpec("expected an object".into()))?;
    let command = match method {
        "observe" => {
            fields.entry("view").or_insert(json!("status"));
            for (expected, key) in [
                ("expected_play_epoch", "session_epoch"),
                ("expected_control_gen", "control_gen"),
                ("expected_fixed_tick", "fixed_tick"),
                ("expected_sample_phase", "sample_phase"),
            ] {
                if let Some(value) = fields.remove(expected) {
                    let fence = fields
                        .entry("fence")
                        .or_insert(json!({}))
                        .as_object_mut()
                        .ok_or_else(|| {
                            DevSessionError::InvalidSpec("expected a fence object".into())
                        })?;
                    if fence.insert(key.into(), value).is_some() {
                        return Err(DevSessionError::InvalidSpec(format!(
                            "duplicate fence field {key}"
                        )));
                    }
                }
            }
            serde_json::from_value(args).map(Command::Observe)
        }
        "run" => {
            if fields.get("op").is_some_and(|op| op == "input")
                && !fields.contains_key("inputs")
                && let Some(input) = fields.remove("input")
            {
                fields.insert("inputs".into(), Value::Array(vec![input]));
            }
            if fields.get("op").is_some_and(|op| op == "action")
                && let Some(action) = fields.remove("action")
            {
                let Value::Object(action) = action else {
                    return Err(DevSessionError::InvalidSpec(
                        "expected an action object".into(),
                    ));
                };
                for (key, value) in action {
                    if fields.insert(key.clone(), value).is_some() {
                        return Err(DevSessionError::InvalidSpec(format!(
                            "conflicting action field {key}"
                        )));
                    }
                }
            }
            if fields.get("op").is_some_and(|op| op == "step_until")
                && !fields.contains_key("max_ticks")
                && let Some(ticks) = fields.remove("ticks")
            {
                fields.insert("max_ticks".into(), ticks);
            }
            serde_json::from_value(args)
                .map(Command::Run)
                .map_err(|_| serde::de::Error::custom("invalid run arguments"))
        }
        "patch" => {
            if fields.get("op").is_some_and(|op| op == "multi_mesh_write") {
                let epoch = fields
                    .get("key")
                    .and_then(|key| key.get("session_epoch"))
                    .cloned();
                if let Some(target) = fields.get_mut("target").and_then(Value::as_object_mut) {
                    if target
                        .remove("component")
                        .is_some_and(|id| id != "nara.MultiMesh3d")
                    {
                        return Err(DevSessionError::InvalidSpec(
                            "expected nara.MultiMesh3d".into(),
                        ));
                    }
                    if let Some(epoch) = epoch {
                        target.entry("session_epoch").or_insert(epoch);
                    }
                    if let Some(revision) = target.remove("expected_revision")
                        && target
                            .insert("instance_revision".into(), revision)
                            .is_some()
                    {
                        return Err(DevSessionError::InvalidSpec(
                            "duplicate instance revision".into(),
                        ));
                    }
                }
            }
            serde_json::from_value(args).map(Command::Patch)
        }
        "sync" => serde_json::from_value(args).map(Command::Sync),
        "checkpoint" => serde_json::from_value(args).map(Command::Checkpoint),
        _ => {
            return Err(DevSessionError::InvalidSpec(format!(
                "unknown session method {method}"
            )));
        }
    }
    .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
    if let Command::Run(op) = &command {
        validate_run(op)?;
    }
    Ok(command)
}

fn validate_run(op: &RunOp) -> Result<(), DevSessionError> {
    let (ticks, inputs, actions) = match op {
        RunOp::StepFixed {
            ticks,
            inputs,
            actions,
        }
        | RunOp::StepUntil {
            max_ticks: ticks,
            inputs,
            actions,
            ..
        } => (*ticks, inputs.len(), actions.len()),
        RunOp::HostFrame { inputs } | RunOp::Input { inputs } => (1, inputs.len(), 0),
        RunOp::Action { .. } => return Ok(()),
    };
    if !(1..=super::MAX_STEP_FIXED_TICKS).contains(&ticks) {
        return Err(DevSessionError::InvalidSpec(format!(
            "ticks must be in 1..={}",
            super::MAX_STEP_FIXED_TICKS
        )));
    }
    if inputs > MAX_SYNTHETIC_INPUTS_PER_BATCH || actions > MAX_ACTIONS_PER_BATCH {
        return Err(DevSessionError::InvalidSpec(
            "input or action batch exceeds session limits".into(),
        ));
    }
    Ok(())
}

impl DevSession {
    /// Check the same JSON arguments accepted by the foreground and MCP supervisors.
    pub fn validate_command(method: &str, args: Value) -> Result<(), DevSessionError> {
        parse(method, args).map(|_| ())
    }

    /// Dispatch a supervisor command. Only the session owner supplies the lease.
    pub fn command(
        &mut self,
        method: &str,
        args: Value,
    ) -> Result<CommandOutcome, DevSessionError> {
        self.command_cancellable(method, args, || false)
    }

    pub fn command_cancellable(
        &mut self,
        method: &str,
        args: Value,
        cancel: impl Fn() -> bool,
    ) -> Result<CommandOutcome, DevSessionError> {
        self.dispatch_command(method, args, None, cancel)
    }
    /// Share one absolute cutoff across lease reconciliation, submission and receipt.
    pub fn command_until(
        &mut self,
        method: &str,
        args: Value,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<CommandOutcome, DevSessionError> {
        self.dispatch_command(method, args, Some(deadline), cancel)
    }
    fn dispatch_command(
        &mut self,
        method: &str,
        args: Value,
        end: Option<Instant>,
        cancel: impl Fn() -> bool,
    ) -> Result<CommandOutcome, DevSessionError> {
        let limit = |duration| {
            super::deadline_after(duration)
                .map(|local| end.map_or(local, |external| local.min(external)))
        };
        let response = match parse(method, args)? {
            Command::Observe(req) => SessionRpcResponse::Observe(self.observe_until(
                *req,
                limit(CONTROL_TIMEOUT)?,
                cancel,
            )?),
            Command::Run(op) => {
                SessionRpcResponse::Run(self.run_until(op, limit(RUN_TIMEOUT)?, cancel)?)
            }
            Command::Patch(op) => {
                SessionRpcResponse::Patch(self.patch_until(op, limit(CONTROL_TIMEOUT)?, cancel)?)
            }
            Command::Sync(req) => {
                let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(5000));
                SessionRpcResponse::Sync(self.sync_until(
                    req.stage,
                    req.paths,
                    timeout,
                    limit(timeout.saturating_add(CONTROL_TIMEOUT))?,
                    cancel,
                )?)
            }
            Command::Checkpoint(op) => SessionRpcResponse::Checkpoint(self.checkpoint_until(
                op,
                limit(CONTROL_TIMEOUT)?,
                cancel,
            )?),
        };
        Ok(classify_response(&response))
    }
}

/// Business status is independent of successful transport and never replaces the receipt.
#[derive(Debug)]
pub struct CommandOutcome {
    pub execution: Option<crate::workflow::operation::Execution>,
    pub ok: bool,
    pub error_code: Option<&'static str>,
    pub message: Option<String>,
    pub value: Value,
}

pub fn classify_response(response: &SessionRpcResponse) -> CommandOutcome {
    use SessionRpcResponse::*;
    let (value, failure) = match response {
        Observe(r) => (json!(r), None),
        Run(r) => {
            let failure = if r.condition_met == Some(false) {
                Some((
                    "nara.run.condition_unmet",
                    format!("Condition unmet after {} ticks", r.ticks_executed),
                ))
            } else {
                r.action_receipts.iter().find(|a| !a.ok).map(|a| {
                    (
                        "nara.run.action_failed",
                        a.error
                            .clone()
                            .unwrap_or_else(|| format!("Action {} failed", a.action_id)),
                    )
                })
            };
            (json!(r), failure)
        }
        Patch(r) => {
            use PatchOutcomeStatus::*;
            let code = match r.status {
                Applied | Reverted | Recorded => None,
                Rejected => Some("nara.patch.rejected"),
                NotFoundOrExpired => Some("nara.patch.not_found_or_expired"),
                Expired => Some("nara.patch.expired"),
                AlreadyReverted => Some("nara.patch.already_reverted"),
                StaleRevision => Some("nara.patch.stale_revision"),
                DigestMismatch => Some("nara.patch.digest_mismatch"),
                SessionMismatch => Some("nara.patch.session_mismatch"),
            };
            (
                json!(r),
                code.map(|c| {
                    (
                        c,
                        r.error
                            .clone()
                            .unwrap_or_else(|| format!("Patch {:?}", r.status)),
                    )
                }),
            )
        }
        Checkpoint(r) => {
            use CheckpointOutcomeStatus::*;
            let failure = match r.status {
                Capabilities | Captured | Restored | Dropped => None,
                Rejected => Some((
                    "nara.checkpoint.rejected",
                    r.reason
                        .clone()
                        .unwrap_or_else(|| "Checkpoint rejected".into()),
                )),
            };
            (json!(r), failure)
        }
        Sync(r) => {
            let code = match r.status {
                ReloadSyncStatus::Ok => None,
                ReloadSyncStatus::Partial => Some("nara.sync.partial"),
                ReloadSyncStatus::Rejected => Some("nara.sync.rejected"),
                ReloadSyncStatus::TimedOut => Some("nara.sync.timed_out"),
            };
            (
                json!(r),
                code.map(|c| {
                    (
                        c,
                        format!(
                            "Sync {:?} for {:?} ({:?})",
                            r.status, r.target_stage, r.reason
                        ),
                    )
                }),
            )
        }
        Error { code, message } => (
            json!(response),
            Some(("nara.session.rejected", format!("{code}: {message}"))),
        ),
    };
    let (error_code, message) = failure.unzip();
    use crate::workflow::operation::Execution;
    let execution = match response {
        Run(run) => Some(Execution {
            ticks_executed: Some(run.ticks_executed.into()),
            ..Execution::known(run.ticks_executed > 0 || run.action_receipts.iter().any(|a| a.ok))
        }),
        Patch(patch) => Some(Execution {
            committed_prefix: Some(patch.committed_prefix.into()),
            ..Execution::known(patch.committed_prefix > 0 || error_code.is_none())
        }),
        Checkpoint(checkpoint) if checkpoint.status != CheckpointOutcomeStatus::Capabilities => {
            Some(Execution::known(error_code.is_none()))
        }
        _ => None,
    };
    CommandOutcome {
        execution,
        ok: error_code.is_none(),
        error_code,
        message,
        value,
    }
}

#[test]
fn partial_batch_and_unmet_run_condition_record_committed_work() {
    use nara_dev_protocol::session_rpc::{PatchResponse, RunResponse};
    for count in [0, 2] {
        for (response, key) in [
            (
                SessionRpcResponse::Patch(PatchResponse {
                    stamp: Default::default(),
                    status: PatchOutcomeStatus::Rejected,
                    committed_prefix: count,
                    failed_index: Some(count),
                    error: None,
                    field_versions: vec![],
                }),
                "committed_prefix",
            ),
            (
                SessionRpcResponse::Run(RunResponse {
                    stamp: Default::default(),
                    ticks_executed: count,
                    condition_met: Some(false),
                    input_receipts: vec![],
                    action_receipts: vec![],
                    replay_records: vec![],
                }),
                "ticks_executed",
            ),
        ] {
            let mut outcome = classify_response(&response);
            assert!(!outcome.ok);
            outcome
                .execution
                .unwrap()
                .attach(&mut outcome.value, true, None);
            let receipt = &outcome.value["receipt"];
            assert_eq!(receipt[key], count);
            assert_eq!(receipt["applied"], count > 0);
            assert_eq!(receipt["retry_safe"], count == 0);
        }
    }
}
