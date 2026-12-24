use super::{
    CONTROL_TIMEOUT, DevSession, DevSessionError,
    events::{EventSpool, EventStamp},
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
    reply: Option<DevChannelFrame>,
}

impl Inbox {
    // The exclusive session borrow permits just one in-flight RPC. Late replies to
    // expired calls must never satisfy another call (including a control request).
    pub(super) fn accept(&mut self, frame: DevChannelFrame, waiting: Option<u64>) -> bool {
        match frame.topic.as_str() {
            TOPIC_SESSION_RPC
                if frame.kind == DevFrameKind::Ack && waiting == Some(frame.sequence) =>
            {
                self.reply = Some(frame);
                return true;
            }
            TOPIC_EVENTS => match wire::decode_event(&frame) {
                Ok(event) => {
                    if self.events.len() == EVENT_CAPACITY {
                        self.events.pop_front();
                        self.local_drops += 1;
                    }
                    self.events.push_back(event);
                }
                Err(_) => self.local_drops += 1,
            },
            _ => {}
        }
        false
    }
}

impl DevSession {
    fn lease(&mut self) -> Result<u64, DevSessionError> {
        self.reconcile_lease(CONTROL_TIMEOUT)?;
        self.lease_id.ok_or(DevSessionError::LeaseRequired)
    }

    fn rpc(
        &mut self,
        request: SessionRpcRequest,
        timeout: Duration,
    ) -> Result<SessionRpcResponse, DevSessionError> {
        if self.process.is_none() {
            return Err(DevSessionError::Closed);
        }
        let start = Instant::now();
        let frame = wire::encode_request(&request)
            .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
        let seq = loop {
            match self.channel.send_frame(frame.clone()) {
                Ok(seq) => break seq,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.wait_control(start, timeout)?
                }
                Err(e) => return Err(e.into()),
            }
        };
        loop {
            self.receive(None, Some(seq))?;
            if let Some(reply) = self.inbox.reply.take() {
                return match wire::decode_response(&reply)? {
                    SessionRpcResponse::Error { code, message } => {
                        Err(DevSessionError::Rejected(format!("{code}: {message}")))
                    }
                    response => Ok(response),
                };
            }
            self.wait_control(start, timeout)?;
        }
    }

    pub fn observe(&mut self, request: ObserveRequest) -> Result<ObserveResponse, DevSessionError> {
        match self.rpc(SessionRpcRequest::Observe(request), CONTROL_TIMEOUT)? {
            SessionRpcResponse::Observe(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn run_op(&mut self, op: RunOp) -> Result<RunResponse, DevSessionError> {
        let lease_id = self.lease()?;
        match self.rpc(
            SessionRpcRequest::Run(RunRequest { lease_id, op }),
            RUN_TIMEOUT,
        )? {
            SessionRpcResponse::Run(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn patch(&mut self, op: PatchOp) -> Result<PatchResponse, DevSessionError> {
        let lease_id = self.lease()?;
        match self.rpc(
            SessionRpcRequest::Patch(PatchRequest { lease_id, op }),
            CONTROL_TIMEOUT,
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
        let lease_id = self.lease()?;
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
        match self.rpc(
            SessionRpcRequest::Sync(req),
            timeout.saturating_add(CONTROL_TIMEOUT),
        )? {
            SessionRpcResponse::Sync(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    pub fn checkpoint(&mut self, op: CheckpointOp) -> Result<CheckpointResponse, DevSessionError> {
        let lease_id = if op == CheckpointOp::Capabilities {
            None
        } else {
            Some(self.lease()?)
        };
        match self.rpc(
            SessionRpcRequest::Checkpoint(CheckpointRequest { lease_id, op }),
            CONTROL_TIMEOUT,
        )? {
            SessionRpcResponse::Checkpoint(response) => Ok(response),
            _ => Err(wrong_reply()),
        }
    }

    /// Flush queued and immediately available events, including those preceding EOF.
    pub fn drain_events(&mut self, spool: &EventSpool) -> Result<usize, DevSessionError> {
        let mut count = 0;
        for _ in 0..=EVENT_CAPACITY / 16 {
            let result = self.receive(None, None);
            let dropped = self.channel.dropped_non_control_frames();
            spool.record_external_drops(
                dropped
                    .saturating_sub(self.inbox.channel_drops)
                    .saturating_add(std::mem::take(&mut self.inbox.local_drops)),
            );
            self.inbox.channel_drops = dropped;
            let n = self.inbox.events.len();
            for event in self.inbox.events.drain(..) {
                let stamp = EventStamp {
                    session_epoch: event.session_epoch,
                    fixed_tick: event.fixed_tick,
                    frame_index: event.frame_index,
                    scene_revision: event.scene_revision,
                };
                spool.push(
                    event.channel,
                    event.level,
                    &stamp,
                    event.code,
                    event.message,
                    event.data_json,
                );
            }
            count += n;
            result?;
            if n < 16 {
                break;
            }
        }
        Ok(count)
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
            serde_json::from_value(args).map(Command::Run)
        }
        "patch" => serde_json::from_value(args).map(Command::Patch),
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
    if !(1..=crate::MAX_STEP_FIXED_TICKS).contains(&ticks) {
        return Err(DevSessionError::InvalidSpec(format!(
            "ticks must be in 1..={}",
            crate::MAX_STEP_FIXED_TICKS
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
    pub fn command(&mut self, method: &str, args: Value) -> Result<Value, DevSessionError> {
        Ok(match parse(method, args)? {
            Command::Observe(req) => json!(self.observe(*req)?),
            Command::Run(op) => json!(self.run_op(op)?),
            Command::Patch(op) => json!(self.patch(op)?),
            Command::Sync(req) => json!(self.sync(
                req.stage,
                req.paths,
                Duration::from_millis(req.timeout_ms.unwrap_or(5000))
            )?),
            Command::Checkpoint(op) => json!(self.checkpoint(op)?),
        })
    }
}
