use super::*;
use crate::{DevSyncPoll, providers::pump_maintenance};
use SessionRpcResponse as Response;
use nara_app::{FixedTime, RuntimeTimeSettings};
use serde_json::{Value, json};

fn event_bytes(event: &DevEventEnvelope) -> usize {
    event.message.len()
        + event.data_json.as_ref().map_or(0, String::len)
        + event.scene_revision.as_ref().map_or(0, String::len)
        + event.code.as_ref().map_or(0, String::len)
}
fn valid_causal(q: &ObserveRequest, c: &CausalObserveQuery) -> bool {
    let f = &q.filter;
    let compatible = matches!(
        (c.domain, q.view),
        (CausalDomain::Audio, ObserveView::Audio)
            | (CausalDomain::Ui, ObserveView::Ui)
            | (
                CausalDomain::Input | CausalDomain::Lifecycle,
                ObserveView::Status | ObserveView::Perf
            )
    );
    if !compatible
        || f.ai.is_some()
        || f.entity_uuid.is_some()
        || f.component.is_some()
        || f.scene_instance.is_some()
        || f.name_prefix.is_some()
        || f.camera_name.is_some()
        || !f.why_targets.is_empty()
        || f.sightline.is_some()
        || f.route_clearance.is_some()
    {
        return false;
    }
    let pick = f.pick_screen_pos.is_some();
    if pick && (c.domain != CausalDomain::Ui || c.mode != CausalMode::Why) {
        return false;
    }
    match c.mode {
        CausalMode::Summary => c.target_id.is_none() && c.since.is_none(),
        CausalMode::Why => c.since.is_none() && (c.target_id.is_some() || pick),
        CausalMode::History => c.target_id.is_none() && matches!(f.limit, None | Some(1..=16)),
    }
}
const MAX_SESSION_CHECKPOINTS: usize = 16;
const MAX_PENDING_EVENTS: usize = 256;
const EVENT_BYTES: usize = 8 * 1024 * 1024;
const POLL_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn error(code: &str, message: impl ToString) -> Response {
    Response::Error {
        code: code.into(),
        message: message.to_string(),
    }
}
pub(super) fn scoped<R>(
    runtime: &mut impl DevRuntimeDriver,
    f: impl FnOnce(&mut World) -> R,
) -> Result<R, Box<Response>> {
    let outcome = runtime
        .with_driver_scope(|s| s.with_world_mut(f))
        .map_err(|e| error("runtime_scope", e))?;
    if outcome.post_operation_fault.is_some() {
        return Err(Box::new(error("runtime_fault", "runtime operation failed")));
    }
    Ok(outcome.output)
}
fn admission(a: RollbackAdmission) -> RollbackAdmissionReport {
    RollbackAdmissionReport {
        admitted: a.admitted,
        registered_checkpoints: a.registered_checkpoints,
        world_tainted: a.world_tainted,
        incompatible_plugins: a
            .incompatible_plugins
            .into_iter()
            .map(|(id, reason)| IncompatiblePluginInfo {
                plugin_id: id.as_str().into(),
                compatibility: "incompatible".into(),
                reason: Some(reason.into()),
            })
            .collect(),
        unknown_plugins: a
            .unknown_plugins
            .into_iter()
            .map(|id| id.as_str().into())
            .collect(),
        uncovered_checkpointable_plugins: a
            .uncovered_checkpointable_plugins
            .into_iter()
            .map(|id| id.as_str().into())
            .collect(),
    }
}
pub(super) fn paused(w: &World) -> bool {
    w.get_resource::<RuntimeTimeSettings>()
        .is_some_and(RuntimeTimeSettings::paused)
}
impl DevRuntimeHost {
    fn check_presentation(&self) -> Result<(), Box<Response>> {
        if self.presentation_failed {
            return Err(Box::new(error(
                "observe_failed",
                "presentation sampling failed",
            )));
        }
        Ok(())
    }
    pub(super) fn stamp(&self, w: &World) -> Result<SessionSampleStamp, Box<Response>> {
        self.check_presentation()?;
        let paused = paused(w);
        let scene_revision = observe_safely(|| {
            Ok(w.get_resource::<DevRuntimeProviders>()
                .and_then(|p| p.scene_revision.as_ref())
                .map_or(0, |f| f(w)))
        })
        .map_err(|_| error("observe_failed", "scene revision sampling failed"))?;
        Ok(SessionSampleStamp {
            session_epoch: self.session_epoch,
            control_gen: self.control_gen,
            fixed_tick: w.get_resource::<FixedTime>().map_or(0, FixedTime::tick),
            frame_index: w
                .get_resource::<RuntimeFrameStatus>()
                .map_or(0, |s| s.frame),
            paused,
            scene_revision,
            sample_phase: Some(if paused {
                SessionSamplePhase::Paused
            } else {
                SessionSamplePhase::PostFixed
            }),
            runtime_dropped_events: self.runtime_dropped_events,
        })
    }
    pub(super) fn respond(&mut self, seq: u64, r: Response) {
        let frame = wire::encode_response(seq, &r).unwrap_or_else(|_| {
            // Encoding the fixed error cannot fail for a valid request sequence.
            wire::encode_response(
                seq,
                &error("response_too_large", "response exceeds RPC byte budget"),
            )
            .expect("fixed error fits session response budget")
        });
        self.rpc_replies.push_back(frame);
    }
    pub(super) fn send_rpc(&mut self) -> io::Result<bool> {
        let Some(c) = &self.channel else {
            return Ok(true);
        };
        while let Some(frame) = self.rpc_replies.pop_front() {
            if let Err(frame) = c.sender().try_send_owned(frame)? {
                self.rpc_replies.push_front(frame);
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub(super) fn poll_rpc(&mut self, rt: &mut impl DevRuntimeDriver) -> io::Result<()> {
        if self.send_rpc()? {
            for _ in 0..8 {
                if !self.perf.detail_available() {
                    break;
                }
                let Some(frame) = self.connected_channel()?.try_recv_rpc()? else {
                    break;
                };
                use nara_dev_protocol::dev_channel::{
                    DETAIL_TOPIC, DevFrameEncoding, TOPIC_SESSION_RPC,
                };
                if frame.kind != DevFrameKind::Request {
                    continue;
                }
                match frame.topic.as_str() {
                    DETAIL_TOPIC => {
                        self.perf.request(&frame, || {
                            rt.world()
                                .get_resource::<nara_app::RuntimeTelemetry>()
                                .map(|t| t.capture())
                        });
                        continue;
                    }
                    TOPIC_SESSION_RPC => (),
                    _ => {
                        self.rpc_replies.push_back(DevChannelFrame::ack(
                            frame.sequence,
                            &frame.topic,
                            DevFrameEncoding::Json,
                            br#"{"error":"unsupported_topic"}"#.to_vec(),
                        ));
                        continue;
                    }
                }
                let seq = frame.sequence;
                let reply = match wire::decode_request(&frame) {
                    Ok(req) => self.dispatch(rt, seq, req),
                    Err(_) => Some(error("invalid_request", "invalid session request")),
                };
                if let Some(reply) = reply {
                    self.respond(seq, reply)
                }
            }
        }
        self.advance_run(rt);
        if let Some((seq, id)) = self.sync {
            let applicable = self.readiness.output_applicable;
            let result = self.sample_output(rt.world()).and_then(|output| {
                scoped(rt, |w| {
                    let poll = w.get_resource::<DevRuntimeProviders>()?.sync_poll.clone()?;
                    Some(poll(w, id, applicable, output))
                })
            });
            let reply = match result {
                Ok(Some(DevSyncPoll::Pending { needs_present })) => {
                    if needs_present && paused(rt.world()) && !self.sync_wake_sent {
                        self.sync_wake_sent = true;
                        rt.world()
                            .resource::<DevRuntimeProviders>()
                            .request_paused_present()
                    }
                    None
                }
                Ok(Some(DevSyncPoll::Complete(r))) => Some(Response::Sync(r)),
                Ok(None) => Some(error("unsupported_sync", "missing sync poll handler")),
                Err(e) => Some(*e),
            };
            if let Some(reply) = reply {
                self.sync = None;
                self.respond(seq, reply)
            }
        }
        self.send_rpc()?;
        let (total, drains) = rt
            .world()
            .get_resource::<DevRuntimeProviders>()
            .map(|p| {
                let all = &p.event_drains;
                let drains = (0..all.len().min(32))
                    .map(|offset| all[(self.drain_cursor + offset) % all.len()].clone())
                    .collect::<Vec<_>>();
                (all.len(), drains)
            })
            .unwrap_or_default();
        if !drains.is_empty()
            && let Ok(stamp) = self.stamp(rt.world())
        {
            let _ = scoped(rt, |w| {
                let mut remaining = POLL_BYTES;
                let mut work = 512usize;
                for drain in drains {
                    if work == 0 || remaining == 0 {
                        break;
                    }
                    self.drain_cursor = (self.drain_cursor + 1) % total;
                    let batch = drain(
                        w,
                        crate::EventBudget {
                            count: work,
                            bytes: remaining,
                        },
                    );
                    self.runtime_dropped_events = self
                        .runtime_dropped_events
                        .saturating_add(batch.dropped)
                        .saturating_add(batch.events.len().saturating_sub(work) as u64);
                    self.dropped_bytes = self.dropped_bytes.saturating_add(batch.dropped_bytes);
                    for mut event in batch.events.into_iter().take(work) {
                        let size = event_bytes(&event);
                        work -= 1;
                        if self.pending_events.len() >= MAX_PENDING_EVENTS
                            || size >= POLL_BYTES
                            || size > remaining
                            || event
                                .data_json
                                .as_ref()
                                .is_some_and(|s| s.len() > MAX_EVENT_DATA_BYTES)
                        {
                            self.drop_event(size);
                            continue;
                        }

                        remaining -= size;
                        event.project_diagnostic();
                        event.session_epoch = Some(self.session_epoch);
                        event.fixed_tick.get_or_insert(stamp.fixed_tick);
                        event.frame_index.get_or_insert(stamp.frame_index);
                        event
                            .scene_revision
                            .get_or_insert_with(|| stamp.scene_revision.to_string());
                        match wire::encode_event(&event) {
                            Ok(frame)
                                if frame.payload.len() <= POLL_BYTES
                                    && frame.payload.len() <= EVENT_BYTES - self.pending_bytes =>
                            {
                                self.pending_bytes += frame.payload.len();
                                self.pending_events.push_back(frame)
                            }
                            Ok(frame) => self.drop_event(frame.payload.len()),
                            Err(_) => self.drop_event(size),
                        }
                    }
                }
            });
        }
        self.send_events()
    }
    pub(super) fn send_events(&mut self) -> io::Result<()> {
        let Some(channel) = &self.channel else {
            self.discard_pending_events();
            return Ok(());
        };
        let sender = channel.sender();
        let mut budget = POLL_BYTES;
        for _ in 0..64 {
            let Some(frame) = self.pending_events.pop_front() else {
                break;
            };
            let size = frame.payload.len();
            if size > budget {
                self.pending_events.push_front(frame);
                break;
            }
            match sender.try_send_owned(frame) {
                Ok(Ok(_)) => {
                    self.pending_bytes -= size;
                    budget -= size;
                }
                Ok(Err(frame)) => {
                    self.pending_events.push_front(frame);
                    break;
                }
                Err(e) => {
                    self.drop_event(size);
                    self.pending_bytes -= size;
                    self.discard_pending_events();
                    return Err(e);
                }
            }
        }
        Ok(())
    }
    fn drop_event(&mut self, size: usize) {
        self.runtime_dropped_events = self.runtime_dropped_events.saturating_add(1);
        self.dropped_bytes = self.dropped_bytes.saturating_add(size as u64);
    }
    pub(super) fn discard_pending_events(&mut self) {
        self.runtime_dropped_events = self
            .runtime_dropped_events
            .saturating_add(self.pending_events.len() as u64);
        self.dropped_bytes = self.dropped_bytes.saturating_add(self.pending_bytes as u64);
        self.pending_bytes = 0;
        self.pending_events.clear();
    }
    fn dispatch(
        &mut self,
        rt: &mut impl DevRuntimeDriver,
        seq: u64,
        req: SessionRpcRequest,
    ) -> Option<Response> {
        use SessionRpcRequest as R;
        let lease = match &req {
            R::Observe(q) => return Some(self.observe_rpc(rt, q)),
            R::Checkpoint(q) if matches!(q.op, CheckpointOp::Capabilities) => {
                return Some(self.checkpoint(rt, &q.op));
            }
            R::Checkpoint(q) => q.lease_id,
            R::Patch(q) => Some(q.lease_id),
            R::Run(q) => Some(q.lease_id),
            R::Sync(q) => Some(q.lease_id),
        };
        if self.lease.as_ref().is_none_or(|l| Some(l.id) != lease) {
            return Some(error(
                "lease_required",
                "an active mutation lease is required",
            ));
        }
        if self.pending.is_some() || self.run.is_some() {
            return Some(error("busy", "control or run pending"));
        }
        let stamp = match self.stamp(rt.world()) {
            Ok(stamp) => stamp,
            Err(e) => return Some(*e),
        };
        Some(match req {
            R::Observe(_) => unreachable!(),
            R::Checkpoint(q) => self.checkpoint(rt, &q.op),
            R::Run(q) => match super::run::ActiveRun::new(seq, q.op, stamp) {
                Ok(mut r) => {
                    if let Err(code) = r.preflight(rt, &self.synthetic) {
                        return Some(error(code, "run preflight failed"));
                    }
                    self.run = Some(r);
                    return None;
                }
                Err(e) => error("invalid_run", e),
            },
            R::Patch(q) => {
                let Some(handler) = rt
                    .world()
                    .get_resource::<DevRuntimeProviders>()
                    .and_then(|p| p.patch_handler.clone())
                else {
                    return Some(error("unsupported_patch", "missing patch handler"));
                };
                match scoped(rt, |w| {
                    let r = handler(w, &q, stamp);
                    let changed = (r.status != PatchOutcomeStatus::Recorded
                        && r.committed_prefix > 0)
                        || matches!(
                            r.status,
                            PatchOutcomeStatus::Applied | PatchOutcomeStatus::Reverted
                        );
                    if changed && stamp.paused {
                        pump_maintenance(w);
                        w.resource::<DevRuntimeProviders>().request_paused_present();
                    }
                    (r, changed)
                }) {
                    Ok((mut r, changed)) => {
                        if changed {
                            self.control_gen += 1;
                        }
                        // Instance reverts replay their frozen versions without a second mutation.
                        if matches!(q.op, PatchOp::FieldRevert { .. })
                            && r.status == PatchOutcomeStatus::Recorded
                            && !r.field_versions.is_empty()
                        {
                            r.status = PatchOutcomeStatus::Reverted;
                        }
                        r.stamp = match self.stamp(rt.world()) {
                            Ok(stamp) => stamp,
                            Err(e) => return Some(*e),
                        };
                        Response::Patch(r)
                    }
                    Err(e) => *e,
                }
            }
            R::Sync(q) => {
                if self.sync.is_some() {
                    return Some(error("busy", "sync pending"));
                }
                let Some(p) = rt.world().get_resource::<DevRuntimeProviders>() else {
                    return Some(error("unsupported_sync", "missing providers"));
                };
                let (Some(begin), Some(_)) = (p.sync_begin.clone(), &p.sync_poll) else {
                    return Some(error("unsupported_sync", "missing sync handlers"));
                };
                let output = match self.sample_output(rt.world()) {
                    Ok(output) => output,
                    Err(e) => return Some(*e),
                };
                match scoped(rt, |w| begin(w, &q, output)) {
                    Ok(Ok(id)) => {
                        self.sync = Some((seq, id));
                        self.sync_wake_sent = false;
                        return None;
                    }
                    Ok(Err(r)) => Response::Sync(r),
                    Err(e) => *e,
                }
            }
        })
    }
    fn sample_output(&self, w: &World) -> Result<crate::DevOutputStatus, Box<Response>> {
        self.check_presentation()?;
        let p = w
            .get_resource::<DevRuntimeProviders>()
            .ok_or_else(|| error("unsupported_sync", "missing providers"))?;
        observe_safely(|| Ok(p.output_status(w)))
            .map_err(|_| Box::new(error("observe_failed", "output sampling failed")))
    }
    fn observe_rpc(&self, rt: &mut impl DevRuntimeDriver, q: &ObserveRequest) -> Response {
        if let Some(query) = &q.filter.causal
            && !valid_causal(q, query)
        {
            return error(
                "invalid_causal_query",
                "incompatible causal view, mode or selector",
            );
        }
        let w = rt.world();
        let stamp = match self.stamp(w) {
            Ok(stamp) => stamp,
            Err(e) => return *e,
        };
        if let Some(f) = q.fence
            && let Err(field) = f.matches(stamp)
        {
            return error("fence_mismatch", field);
        }
        let p = w.get_resource::<DevRuntimeProviders>();
        if let Some(query) = &q.filter.causal {
            let mut response =
                if let Some(handler) = p.and_then(|p| p.causal_views.get(&query.domain)) {
                    let mut request = q.clone();
                    if query.mode == CausalMode::History {
                        request.filter.limit.get_or_insert(8);
                    }
                    match observe_safely(|| handler(w, &request, stamp)) {
                        Ok(r) => r,
                        Err(_) => return error("observe_failed", "causal provider failed"),
                    }
                } else {
                    crate::bindings::view::unavailable(q, stamp)
                };
            response.view = q.view;
            response.stamp = stamp;
            project_causal(&mut response.data);
            let section = match query.domain {
                CausalDomain::Input => response.data.get_mut("input"),
                CausalDomain::Lifecycle => response.data.get_mut("lifecycle"),
                _ => Some(&mut response.data),
            };
            if let Some(section) = section.filter(|v| v.is_object()) {
                if query.mode == CausalMode::History
                    && let Some(history) = section.get_mut("history").and_then(Value::as_array_mut)
                {
                    if let Some(since) = query.since {
                        history
                            .retain(|row| row["sequence"].as_u64().is_none_or(|seq| seq > since));
                    }
                    let limit = q.filter.limit.unwrap_or(8);
                    response.truncated |= history.len() > limit;
                    history.truncate(limit);
                }
                if query.mode == CausalMode::Why && !section["why"].is_object() {
                    section["why"] = crate::bindings::view::missing_target();
                }
                if query.mode == CausalMode::History
                    && !section["history"].is_array()
                    && section["available"] == true
                {
                    section["history"] = json!([]);
                    section["reason"] = json!("history_unavailable");
                }
            }
            let limit = q
                .max_bytes
                .unwrap_or(DEFAULT_OBSERVE_SUMMARY_BYTES)
                .min(MAX_OBSERVE_FOCUSED_BYTES) as usize;
            let mut reply = Response::Observe(response);
            while serde_json::to_vec(&reply).map_or(usize::MAX, |v| v.len()) > limit {
                let Response::Observe(r) = &mut reply else {
                    unreachable!()
                };
                r.truncated = true;
                if !shrink_causal(&mut r.data) {
                    return error("budget_too_small", "causal envelope exceeds max_bytes");
                }
            }
            return reply;
        }
        let views = p
            .into_iter()
            .flat_map(|p| p.observe_views.keys().chain(p.scoped_views.keys()).copied())
            .chain([ObserveView::Status, ObserveView::Snapshot])
            .collect::<Vec<_>>();
        let mut r = ObserveResponse {
            stamp,
            view: q.view,
            truncated: false,
            total_items: 1,
            data: Value::Null,
        };
        match q.view {
            ObserveView::Status => {
                let a = rt.rollback_admission();
                r.data = json!({"readiness":self.readiness,"stamp":stamp,
                    "mode":self.readiness.active_mode,"paused":stamp.paused,"views":views,
                    "rollback":{"admitted":a.admitted,"registered_checkpoints":a.registered_checkpoints,"world_tainted":a.world_tainted,
                    "incompatible_plugins":a.incompatible_plugins.len(),"uncovered_checkpointable_plugins":a.uncovered_checkpointable_plugins.len(),"unknown_plugins":a.unknown_plugins.len()}});
                #[cfg(feature = "net")]
                if let Some(sample) = w.get_resource::<crate::ObservedNetworkTelemetry>() {
                    r.data["network"] = json!(sample.0.compact_summary());
                }
            }
            ObserveView::Snapshot => {
                r.data = json!({"entity_count":w.entities().len()});
                if let Some(observer) = p.and_then(|p| p.replay_observer) {
                    match observe_safely(|| observer(w)) {
                        Ok((digest, _)) => r.data["state_digest"] = json!(digest),
                        Err(_) => return error("observe_failed", "observation failed"),
                    }
                }
                for (view, key) in [
                    (ObserveView::Camera, "cameras"),
                    (ObserveView::Ui, "ui_surfaces"),
                    (ObserveView::Animation, "animation_warnings"),
                    (ObserveView::Perf, "perf"),
                ] {
                    if let Some(f) = p.and_then(|p| p.observe_views.get(&view)) {
                        let mut request = q.clone();
                        request.view = view;
                        // Snapshot only embeds the Perf summary, even when other views sample rows.
                        request.filter.limit = (view != ObserveView::Perf).then_some(3);
                        if let Ok(sample) = observe_safely(|| f(w, &request, stamp)) {
                            r.data[key] = match view {
                                ObserveView::Perf => {
                                    let mut data = sample.data;
                                    project_causal(&mut data);
                                    data
                                }
                                ObserveView::Animation => {
                                    json!(sample.data["warnings"].as_array().map_or(0, Vec::len))
                                }
                                _ => json!(sample.total_items),
                            }
                        }
                    }
                }
            }
            _ => {
                let sample = if let Some(f) = p.and_then(|p| p.scoped_views.get(&q.view)).copied() {
                    match scoped(rt, |w| f(w, q, stamp)) {
                        Ok(result) => result,
                        Err(e) => return *e,
                    }
                } else if let Some(f) = p.and_then(|p| p.observe_views.get(&q.view)) {
                    observe_safely(|| f(w, q, stamp))
                } else {
                    return error("unsupported_view", format!("{:?}", q.view));
                };
                r = match sample {
                    Ok(r) => r,
                    Err(_)
                        if matches!(
                            q.view,
                            ObserveView::Ui | ObserveView::Perf | ObserveView::Audio
                        ) =>
                    {
                        return error("observe_failed", "observation failed");
                    }
                    Err(e) => return error("observe_failed", e),
                };
                // Descriptors stay discoverable even when this session cannot invoke them.
                if matches!(q.view, ObserveView::Components | ObserveView::Entities)
                    && (self.lease.is_none() || self.pending.is_some() || self.run.is_some())
                    && let Some(ids) = r
                        .data
                        .get_mut("callable_actions")
                        .and_then(Value::as_array_mut)
                {
                    ids.clear();
                }
            }
        }
        if q.view == ObserveView::Perf {
            // Keep only typed, label-free health evidence from observation providers.
            let health = r
                .data
                .as_object_mut()
                .and_then(|o| o.remove("health"))
                .and_then(|v| {
                    serde_json::from_value::<nara_telemetry::EngineHealthSnapshot>(v)
                        .ok()
                        .filter(|h| h.validate().is_ok())
                });
            project_causal(&mut r.data);
            if let Some(t) = rt.world().get_resource::<nara_app::RuntimeTelemetry>() {
                let query = q.filter.perf.clone().unwrap_or_default();
                if query.budget.as_ref().is_some_and(|s| s.limits.len() > 64) {
                    return error("invalid_request", "too many budget limits");
                }
                let capture = t.capture();
                if query
                    .frame_sequence
                    .is_some_and(|n| !capture.frames.iter().any(|f| f.key.sequence == n))
                {
                    return error("history_unavailable", "Profiler frame expired");
                }
                if let Some(mut p) = PerfObservation::from_capture(&capture, &query) {
                    let limit = query.limit.unwrap_or(8).min(64);
                    match query.mode {
                        Some(PerfMode::Cpu) => {
                            if t.frame != Some(p.sample.key) {
                                return error("history_unavailable", "CPU spans rotated");
                            }
                            let mut spans = t
                                .spans
                                .iter()
                                .filter(|s| s.frame_sequence == p.sample.key.sequence);
                            p.spans.extend(spans.by_ref().take(limit).copied());
                            r.truncated |= spans.next().is_some();
                        }
                        Some(PerfMode::Gpu) => {
                            'trees: for tree in
                                t.gpu_details.iter().filter(|g| g.frame_key == p.sample.key)
                            {
                                // Even an empty tree may report lost timestamps.
                                p.gpu_trees.push(PerfGpuTree {
                                    ticket: tree.ticket,
                                    complete: tree.complete,
                                    dropped_scopes: tree.dropped_scopes,
                                });
                                for s in &tree.scopes {
                                    if p.gpu_scopes.len() == limit {
                                        r.truncated = true;
                                        break 'trees;
                                    }
                                    p.gpu_scopes.push(PerfGpuScope {
                                        ticket: tree.ticket,
                                        index: s.index,
                                        parent: s.parent,
                                        start_ns: s.start_ns,
                                        duration_ns: s.duration_ns,
                                        exclusive_ns: tree.exclusive_ns(s.index),
                                        has_missing_children: s.has_missing_children,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                    if p.report.hitches.len() > limit {
                        p.report.hitches.drain(..p.report.hitches.len() - limit);
                        r.truncated = true;
                    }
                    if !r.data.is_object() {
                        r.data = json!({});
                    }
                    r.data["profiler"] = json!(p);
                    project_perf(&mut r.data);
                }
            }
            if let Some(health) = health {
                r.data["health"] = json!(health);
            }
        } else if matches!(q.view, ObserveView::Ui | ObserveView::Audio) {
            project_causal(&mut r.data);
        }
        bounded(
            r,
            q.max_bytes
                .unwrap_or(DEFAULT_OBSERVE_SUMMARY_BYTES)
                .min(MAX_OBSERVE_FOCUSED_BYTES) as usize,
            #[cfg(feature = "net")]
            rt.world(),
        )
    }
    fn checkpoint(&mut self, rt: &mut impl DevRuntimeDriver, op: &CheckpointOp) -> Response {
        use CheckpointOutcomeStatus as S;
        let a = admission(rt.rollback_admission());
        let mut id = None;
        let result = match *op {
            CheckpointOp::Capabilities => Ok(S::Capabilities),
            CheckpointOp::Drop { checkpoint_id } => {
                id = Some(checkpoint_id);
                self.checkpoints
                    .remove(&checkpoint_id)
                    .map(|_| S::Dropped)
                    .ok_or_else(|| "unknown checkpoint".to_string())
            }
            _ if !a.admitted => Err(if a.world_tainted {
                FixedCheckpointError::TaintedWorld.to_string()
            } else {
                format!(
                    "rollback not admitted: {} checkpoints, incompatible plugins {:?}, unknown plugins {:?}, uncovered checkpointable plugins {:?}",
                    a.registered_checkpoints,
                    a.incompatible_plugins,
                    a.unknown_plugins,
                    a.uncovered_checkpointable_plugins
                )
            }),
            CheckpointOp::Capture { .. } if self.checkpoints.len() >= MAX_SESSION_CHECKPOINTS => {
                Err(format!(
                    "session checkpoint capacity ({MAX_SESSION_CHECKPOINTS}) reached; drop an existing checkpoint"
                ))
            }
            CheckpointOp::Capture {
                label: Some(ref label),
            } if label.len() > 128
                || label.trim().is_empty()
                || label.chars().any(char::is_control) =>
            {
                Err("invalid checkpoint label".into())
            }
            CheckpointOp::Capture { ref label } => rt
                .capture_fixed_timeline()
                .map(|snap| {
                    let key = self.next_checkpoint_id;
                    self.next_checkpoint_id += 1;
                    self.checkpoints.insert(
                        key,
                        SessionCheckpoint {
                            timeline: snap,
                            replay_order: self.replay_order,
                            label: label.clone(),
                        },
                    );
                    id = Some(key);
                    S::Captured
                })
                .map_err(|e| e.to_string()),
            CheckpointOp::Rollback { checkpoint_id } => {
                id = Some(checkpoint_id);
                self.checkpoints
                    .get(&checkpoint_id)
                    .ok_or_else(|| "unknown checkpoint".to_string())
                    .and_then(|snap| {
                        rt.restore_fixed_timeline(&snap.timeline)
                            .map(|()| self.replay_order = snap.replay_order)
                            .map_err(|e| e.to_string())
                    })
                    .map(|()| S::Restored)
            }
        };
        if matches!(result, Ok(S::Captured | S::Restored | S::Dropped)) {
            self.control_gen += 1;
        }
        if matches!(result, Ok(S::Restored)) {
            self.synthetic.revoke();
        }
        let admission = admission(rt.rollback_admission());
        Response::Checkpoint(CheckpointResponse {
            stamp: match self.stamp(rt.world()) {
                Ok(stamp) => stamp,
                Err(e) => return *e,
            },
            status: result.as_ref().copied().unwrap_or(S::Rejected),
            checkpoint_id: id,
            recommend_disposable_session: !admission.admitted || result.is_err(),
            reason: result.err(),
            admission,
        })
    }
}
// Reduce the largest lists first, keeping the summary and original item count intact.
fn shrink(v: &mut Value) -> bool {
    match v {
        Value::Array(a) if !a.is_empty() && !a.iter().all(|v| v.is_number() || v.is_null()) => {
            a.truncate(a.len() / 2);
            true
        }
        Value::Object(o) => {
            let mut lists = o
                .values_mut()
                .filter(|v| v.is_array() || v.is_object())
                .collect::<Vec<_>>();
            lists.sort_by_cached_key(|v| {
                std::cmp::Reverse(serde_json::to_vec(v).map_or(0, |b| b.len()))
            });
            lists.into_iter().any(shrink)
        }
        _ => false,
    }
}
#[test]
fn bounded_perf_preserves_breaker_or_fails_explicitly() {
    for network in [
        None,
        Some(Value::Null),
        Some(json!({"local_tick":2,"peers":[{"id":1}]})),
    ] {
        let mut data = json!({"health":{"gpu_breaker":{"measured":"open"}},"profiler":{"spans":vec![1;10000],"sample":vec![0;4096]}});
        if let Some(n) = network {
            data["network"] = n;
        }
        for limit in [128, 512, 4096, 16384] {
            let r = ObserveResponse {
                stamp: Default::default(),
                view: ObserveView::Perf,
                truncated: false,
                total_items: 1,
                data: data.clone(),
            };
            let response = bounded(
                r,
                limit,
                #[cfg(feature = "net")]
                &World::new(),
            );
            if limit == 128 {
                assert!(matches!(response,Response::Error{code,..} if code=="budget_too_small"));
            } else {
                assert!(serde_json::to_vec(&response).unwrap().len() <= limit);
                let Response::Observe(r) = response else {
                    panic!("missing summary")
                };
                assert_eq!(r.data["health"]["gpu_breaker"]["measured"], "open");
            }
        }
    }
}
fn bounded(r: ObserveResponse, limit: usize, #[cfg(feature = "net")] world: &World) -> Response {
    let mut response = Response::Observe(r);
    while serde_json::to_vec(&response).map_or(usize::MAX, |v| v.len()) > limit {
        let Response::Observe(r) = &mut response else {
            unreachable!()
        };
        r.truncated = true;
        if r.data.is_null() {
            return error("budget_too_small", "observe envelope exceeds max_bytes");
        }
        if r.view == ObserveView::Perf && shrink_perf(&mut r.data) {
            continue;
        }
        if !shrink(&mut r.data) {
            if r.view == ObserveView::Perf
                && (!r.data["network"].is_object()
                    || r.data["health"].as_object().is_some_and(|o| !o.is_empty()))
                && shrink_perf_summary(&mut r.data)
            {
                continue;
            }
            #[cfg(feature = "net")]
            if let Some(network) = match r.view {
                ObserveView::Status | ObserveView::Perf => r.data.get_mut("network"),
                ObserveView::Snapshot => r.data.pointer_mut("/perf/network"),
                _ => None,
            }
            .filter(|n| n.is_object())
            {
                // Keep the full Perf summary if removing just the empty rows suffices.
                if let Some(network) = network.as_object_mut()
                    && network.remove("peers").is_some()
                {
                    network.remove("components");
                    continue;
                }
                if network.get("total_replay_steps").is_some()
                    && let Some(sample) = world.get_resource::<crate::ObservedNetworkTelemetry>()
                {
                    *network = json!(sample.0.compact_summary());
                    continue;
                }
                return error("budget_too_small", "network summary exceeds max_bytes");
            }
            if r.view == ObserveView::Perf {
                return error("budget_too_small", "Perf summary exceeds max_bytes");
            }
            r.data = Value::Null;
        }
    }
    response
}

#[test]
fn a_panicking_observer_does_not_end_the_session_or_expose_its_payload() {
    let mut app = nara_app::App::new();
    let mut providers = DevRuntimeProviders::default();
    providers.register_observe_view(
        ObserveView::Camera,
        std::sync::Arc::new(|_, _, _| panic!("private detail")),
    );
    app.world_mut().unwrap().insert_resource(providers);
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let host = DevRuntimeHost::new(DevLaunchMode::Headless, None);
    let mut request = ObserveRequest {
        view: ObserveView::Camera,
        filter: Default::default(),
        fence: None,
        max_bytes: None,
    };
    assert!(
        matches!(host.observe_rpc(&mut runtime, &request), Response::Error { code, message }
        if code == "observe_failed" && message == "observation provider panicked")
    );
    request.view = ObserveView::Status;
    assert!(matches!(
        host.observe_rpc(&mut runtime, &request),
        Response::Observe(_)
    ));
    runtime.finish().unwrap();
}
