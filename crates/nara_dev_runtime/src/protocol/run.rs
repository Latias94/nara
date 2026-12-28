use super::{
    rpc::{error, scoped},
    *,
};
use SessionRpcResponse as Response;
use nara_dev_protocol::dev_channel::MAX_STEP_FIXED_TICKS;

use crate::bindings::{
    faults::Fault,
    input::{Prepared, State},
};
use nara_input::{
    InputConsumptionOwner, InputCorrelationId, InputCorrelationLedger, InputDisposition,
    InputDispositionReason,
};

pub(super) struct ActiveRun {
    prepared: BTreeMap<usize, Prepared>,
    faults: BTreeMap<usize, Fault>,
    correlations: Vec<(usize, InputCorrelationId)>,
    sequence: u64,
    control: Option<RuntimeControl>,
    ticket: Option<RuntimeControlTicket>,
    limit: u32,
    condition: Option<StepUntilCondition>,
    inputs: Vec<TickInputEvent>,
    actions: Vec<TickActionCall>,
    replay: Vec<replay::StepInput>,
    result: RunResponse,
    receipt_bytes: usize,
    paused_boundary: bool,
    host_frame: bool,
}
impl ActiveRun {
    pub(super) fn fixed(&self) -> bool {
        self.control == Some(RuntimeControl::StepFixedTick)
    }
    pub(super) fn new(
        sequence: u64,
        op: RunOp,
        stamp: SessionSampleStamp,
    ) -> Result<Self, &'static str> {
        let mut paused_boundary = false;
        let fixed = Some(RuntimeControl::StepFixedTick);
        let (control, limit, condition, inputs, actions) = match op {
            RunOp::StepFixed {
                ticks,
                inputs,
                actions,
            } => (fixed, ticks, None, inputs, actions),
            RunOp::StepUntil {
                max_ticks,
                inputs,
                actions,
                condition,
            } => (fixed, max_ticks, Some(condition), inputs, actions),
            RunOp::HostFrame { inputs } => {
                (Some(RuntimeControl::StepHostFrame), 1, None, inputs, vec![])
            }
            RunOp::Input { inputs } => (None, 1, None, inputs, vec![]),
            RunOp::Action { action_id, args } if action_id == "nara.replay.boundary.v1" => {
                paused_boundary = args
                    .get("paused")
                    .and_then(|v| v.as_bool())
                    .ok_or("invalid display boundary")?;
                (Some(RuntimeControl::StepHostFrame), 1, None, vec![], vec![])
            }
            RunOp::Action { action_id, args } => (
                None,
                1,
                None,
                vec![],
                vec![TickActionCall {
                    tick_offset: 0,
                    action_id,
                    args,
                }],
            ),
        };
        if !(1..=MAX_STEP_FIXED_TICKS).contains(&limit)
            || inputs.len() > MAX_SYNTHETIC_INPUTS_PER_BATCH
            || actions.len() > MAX_ACTIONS_PER_BATCH
        {
            return Err("batch or tick limit exceeded");
        }
        if inputs.iter().any(|i| i.tick_offset >= limit)
            || actions.iter().any(|a| a.tick_offset >= limit)
        {
            return Err("tick_offset outside batch");
        }
        if control.is_some() && !stamp.paused {
            return Err("stepping requires a paused runtime");
        }
        let mut actions = actions;
        let mut replay = vec![];
        if actions.iter().any(|a| a.action_id == replay::ACTION) {
            if control != fixed
                || condition.is_some()
                || !inputs.is_empty()
                || actions.len() != limit as usize
            {
                return Err("replay requires one exclusive action per fixed tick");
            }
            for (i, call) in actions.drain(..).enumerate() {
                if call.tick_offset as usize != i {
                    return Err("invalid replay offset");
                }
                let tick = stamp
                    .fixed_tick
                    .checked_add(i as u64 + 1)
                    .ok_or("tick overflow")?;
                replay.push(
                    replay::StepInput::decode(call, tick)
                        .map_err(|_| "invalid resolved replay input")?,
                );
            }
        }
        let host_frame = replay.first().is_some_and(|s| s.host_frame);
        if replay.iter().any(|s| s.host_frame != host_frame) {
            return Err("mixed replay cadence");
        }
        Ok(Self {
            prepared: Default::default(),
            faults: Default::default(),
            correlations: vec![],
            receipt_bytes: 0,
            paused_boundary,
            host_frame,
            replay,
            sequence,
            control,
            limit,
            condition,
            inputs,
            actions,
            ticket: None,
            result: RunResponse {
                stamp,
                ticks_executed: 0,
                condition_met: None,
                input_receipts: vec![],
                action_receipts: vec![],
                replay_records: vec![],
            },
        })
    }
    // Plan in execution order. Only commit the prefix actually executed by StepUntil.
    pub(super) fn preflight(
        &mut self,
        rt: &mut impl DevRuntimeDriver,
        start: &State,
    ) -> Result<(), &'static str> {
        let simulation = rt.test_simulation().is_some();
        let w = rt.world();
        let custom = w
            .get_resource::<DevRuntimeProviders>()
            .is_some_and(|p| p.input_handler.is_some());
        for step in &self.replay {
            step.validate(w).map_err(|_| "replay_failed")?;
        }
        let mut state = start.clone();
        state.refresh_geometry();
        let mut suspended = w
            .get_resource::<crate::LifecycleTestHost>()
            .is_some_and(|h| {
                h.lifecycle().application() == nara_window::ApplicationPhase::Suspended
            });
        for (i, a) in self.actions.iter().enumerate() {
            if let Some(fault) = Fault::parse(w, a)? {
                if w.get_resource::<nara_app::SimulationAvailability>()
                    == Some(&nara_app::SimulationAvailability::Closing)
                    || (fault.simulation().is_some() && !simulation)
                {
                    return Err("fault_injection_unavailable");
                }
                if self.control.is_some()
                    && matches!(fault.simulation(), Some(Some(_)))
                    && w.get_resource::<nara_app::ResumeSimulationSettings>()
                        .is_some_and(|s| {
                            s.policy == nara_app::ResumeSimulationPolicy::ExternalAuthoritativeTime
                        })
                {
                    return Err("resume_requires_authority");
                }
                self.faults.insert(i, fault);
            }
        }
        let mut offsets = std::collections::BTreeSet::from([0]);
        offsets.extend(self.inputs.iter().map(|e| e.tick_offset));
        offsets.extend(self.actions.iter().map(|a| a.tick_offset));
        for offset in offsets {
            for (i, e) in self
                .inputs
                .iter()
                .enumerate()
                .filter(|(_, e)| e.tick_offset == offset)
            {
                if suspended {
                    return Err("application_suspended");
                }
                self.prepared.insert(i, state.prepare(w, e, custom, None)?);
            }
            for (i, _) in self
                .actions
                .iter()
                .enumerate()
                .filter(|(_, a)| a.tick_offset == offset)
            {
                if let Some(f) = self.faults.get(&i) {
                    f.preview(&mut suspended, &mut state)?;
                } else if suspended {
                    return Err("application_suspended");
                }
            }
            if suspended && self.control.is_some() {
                return Err("application_suspended");
            }
        }
        Ok(())
    }
    fn finalize(&mut self, w: &mut World) {
        let Some(mut ledger) = w.get_resource_mut::<InputCorrelationLedger>() else {
            return;
        };
        for (index, id) in self.correlations.drain(..) {
            let ui_consumed = |d: InputDisposition| {
                matches!(
                    d.owner,
                    InputConsumptionOwner::Ui | InputConsumptionOwner::WorldUi
                ) && d.reason == InputDispositionReason::Consumed
            };
            // A key and its text share one receipt. A later unbound text edge must
            // not hide a consumed key. Respect an explicit host decision first.
            let rejected = ledger
                .records(id)
                .filter(|r| {
                    r.contribution_id.is_none() && r.reason != InputDispositionReason::Pending
                })
                .map(|r| r.reason == InputDispositionReason::Rejected)
                .reduce(|a, b| a && b);
            if rejected == Some(true) {
                self.result.input_receipts[index].accepted = false;
                self.result.input_receipts[index].detail = Some("physical_input_rejected".into());
            }
            if ledger.disposition(id).is_none() {
                let routed = ledger
                    .records(id)
                    .filter(|r| r.reason != InputDispositionReason::Pending)
                    .map(|r| InputDisposition {
                        owner: r.owner,
                        reason: r.reason,
                    })
                    .max_by_key(|d| ui_consumed(*d));
                if let Some(d) = routed {
                    ledger.finalize(id, d);
                }
            }
            if let Some(d) = ledger.disposition(id) {
                self.result.input_receipts[index].consumed_by_ui = ui_consumed(d);
            }
        }
    }
    fn condition_met(
        &self,
        w: &World,
        stamp: SessionSampleStamp,
        c: &StepUntilCondition,
    ) -> Result<bool, String> {
        let p = w.get_resource::<DevRuntimeProviders>();
        match c {
            StepUntilCondition::FixedTick { target } => Ok(stamp.fixed_tick >= *target),
            StepUntilCondition::ActionQueueIdle => {
                #[cfg(feature = "scene")]
                if w.get_resource::<nara_reflect::RuntimeActionQueue>()
                    .is_some_and(|q| !q.is_empty())
                {
                    return Ok(false);
                }
                Ok(self
                    .actions
                    .iter()
                    .all(|a| a.tick_offset < self.result.ticks_executed))
            }
            StepUntilCondition::ReloadIdle => {
                Ok(p.and_then(|p| p.sync_idle.as_ref()).is_none_or(|f| f(w)))
            }
            _ => p
                .and_then(|p| p.condition_handler.as_ref())
                .ok_or("missing condition handler")?(w, c),
        }
    }
    fn inject(&mut self, w: &mut World, tick: u64, order: &mut (u64, u32), state: &mut State) {
        let p = w.get_resource::<DevRuntimeProviders>();
        let input = p.and_then(|p| p.input_handler.clone());
        let action = p.and_then(|p| p.action_handler.clone());
        let offset = self.result.ticks_executed;
        state.refresh_geometry();
        for (i, e) in self
            .inputs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.tick_offset == offset)
        {
            let planned = self
                .prepared
                .remove(&i)
                .expect("preflight prepared each input");
            // Rebuild against the accepted prefix. A rejected handler or a client
            // change between ticks invalidates only dependent events.
            state.reconcile_ime(w);
            let mut candidate = state.clone();
            let Ok(plan) = candidate
                .prepare(w, e, input.is_some(), Some(&planned))
                .and_then(|plan| {
                    plan.matches_plan(&planned)
                        .then_some(plan)
                        .ok_or("stale_input")
                })
            else {
                self.result.input_receipts.push(InputReceipt {
                    index: i,
                    tick,
                    accepted: false,
                    consumed_by_ui: false,
                    detail: Some("invalid_synthetic_input".into()),
                });
                continue;
            };
            let Some(id) = w
                .get_resource_or_init::<InputCorrelationLedger>()
                .allocate()
            else {
                self.result.input_receipts.push(InputReceipt {
                    index: i,
                    tick,
                    accepted: false,
                    consumed_by_ui: false,
                    detail: Some("correlation_exhausted".into()),
                });
                continue;
            };
            let receipt = if let Some(f) = &input {
                use crate::providers::SyntheticInputCorrelations;
                w.get_resource_or_init::<SyntheticInputCorrelations>()
                    .injecting = Some(id);
                let mut receipt = f(w, i, tick, e);
                w.get_resource_or_init::<SyntheticInputCorrelations>()
                    .injecting = None;
                receipt.index = i;
                receipt.tick = tick;
                receipt.detail = None;
                receipt.consumed_by_ui = false;
                receipt
            } else {
                let result = plan.send(w, e, id, state);
                InputReceipt {
                    index: i,
                    tick,
                    accepted: result.is_ok(),
                    consumed_by_ui: matches!(result, Ok(true)),
                    detail: result.err().map(str::to_owned),
                }
            };
            if receipt.accepted {
                *state = candidate;
            }
            self.correlations
                .push((self.result.input_receipts.len(), id));
            self.result.input_receipts.push(receipt);
        }
        for (index, a) in self
            .actions
            .iter()
            .enumerate()
            .filter(|(_, a)| a.tick_offset == offset)
        {
            let mut receipt = if let Some(f) = self.faults.get(&index) {
                let receipt = f.apply(w, index, tick, a);
                if receipt.ok {
                    f.commit_input(state);
                }
                receipt
            } else if let Some(f) = &action {
                f(w, index, tick, &a.action_id, &a.args)
            } else {
                ActionReceipt {
                    index,
                    tick,
                    action_id: a.action_id.clone(),
                    ok: false,
                    value: None,
                    error: Some("action provider unavailable".into()),
                }
            };
            receipt.action_id = a.action_id.clone();
            if !self.faults.contains_key(&index) {
                receipt.error = (!receipt.ok).then(|| "action_failed".into());
            }
            if let Some(value) = &mut receipt.value {
                if value.is_object() {
                    project_causal(value);
                } else if !value.is_number() && !value.is_boolean() {
                    receipt.value = None;
                }
            }
            if receipt.ok && classify_dev_action(&a.action_id) == DevelopmentActionClass::Gameplay {
                if order.0 != tick {
                    *order = (tick, 0)
                }
                self.result.replay_records.push(ReplayActionRecord {
                    tick,
                    order: order.1,
                    action_id: a.action_id.clone(),
                    args: a.args.clone(),
                });
                order.1 += 1;
            }
            self.result.action_receipts.push(receipt);
        }
    }
}
impl DevRuntimeHost {
    pub(super) fn interrupt_run(&mut self, rt: &mut impl DevRuntimeDriver) {
        if let Some(r) = self.run.take() {
            if r.host_frame {
                let _ = scoped(rt, replay::HostFrame::finish);
            } else if !r.replay.is_empty() {
                let _ = scoped(rt, |w| {
                    w.remove_resource::<nara_input::FixedInputOverride>()
                });
            }
            self.respond(
                r.sequence,
                error("interrupted", "run interrupted by control"),
            )
        }
    }
    pub(super) fn advance_run(&mut self, rt: &mut impl DevRuntimeDriver) {
        let Some(mut run) = self.run.take() else {
            return;
        };
        let seq = run.sequence;
        let stamp = self.stamp(rt.world());
        if run.paused_boundary {
            // A paused runner already executes the paused display schedules only.
            if stamp.frame_index == run.result.stamp.frame_index {
                self.run = Some(run);
                return;
            }
            run.result.stamp = stamp;
            return self.respond(seq, Response::Run(run.result));
        }
        if run.host_frame {
            if run.ticket.is_none() {
                match scoped(rt, |w| {
                    replay::HostFrame::begin(w, std::mem::take(&mut run.replay))
                }) {
                    Ok(Ok(())) => (),
                    Ok(Err(e)) => return self.respond(seq, error("replay_failed", e)),
                    Err(e) => return self.respond(seq, *e),
                }
                match rt.request_control(RuntimeControl::Resume) {
                    RuntimeControlRequestResult::Accepted(ticket) => {
                        run.ticket = Some(ticket);
                        self.control_gen += 1;
                        self.run = Some(run);
                    }
                    RuntimeControlRequestResult::Rejected(e) => {
                        let _ = scoped(rt, replay::HostFrame::finish);
                        self.respond(seq, error("step_rejected", format!("{e:?}")));
                    }
                }
                return;
            }
            // drive_elapsed settles the previous paused interval on Resume. Wait
            // for the active frame and then one paused poll to settle the control.
            if !stamp.paused
                || !rt
                    .world()
                    .resource::<RuntimeFrameStatus>()
                    .simulation_paused
            {
                self.run = Some(run);
                return;
            }
            let frame = match scoped(rt, replay::HostFrame::finish) {
                Ok(Some(frame)) => frame,
                _ => return self.respond(seq, error("replay_failed", "missing host frame")),
            };
            if let Some(e) = frame.failure {
                return self.respond(seq, error("replay_failed", e));
            }
            run.result.action_receipts = frame.receipts;
            run.result.ticks_executed = run.result.action_receipts.len() as u32;
            run.result.stamp = stamp;
            return self.respond(seq, Response::Run(run.result));
        }
        if let Some(ticket) = run.ticket {
            match rt.control_status(ticket) {
                Some(RuntimeControlStatus::Pending) => {
                    self.run = Some(run);
                    return;
                }
                Some(RuntimeControlStatus::Applied) => {
                    if !run.correlations.is_empty()
                        && let Err(e) = scoped(rt, |w| run.finalize(w))
                    {
                        return self.respond(seq, *e);
                    }
                    let index = run.result.ticks_executed as usize;
                    run.result.ticks_executed += 1;
                    if let Some(step) = run.replay.get(index) {
                        match scoped(rt, |w| step.complete(w, index)) {
                            Ok(Ok((receipt, stop))) => {
                                // Reserve room for one more bounded receipt and the RPC envelope.
                                run.receipt_bytes += serde_json::to_vec(&receipt)
                                    .map_or(MAX_SESSION_RPC_RESPONSE_BYTES, |v| v.len() + 1);
                                run.result.action_receipts.push(receipt);
                                if stop
                                    || run.receipt_bytes
                                        >= MAX_SESSION_RPC_RESPONSE_BYTES - 128 * 1024
                                {
                                    run.limit = run.result.ticks_executed;
                                }
                            }
                            Ok(Err(e)) => return self.respond(seq, error("replay_failed", e)),
                            Err(e) => return self.respond(seq, *e),
                        }
                    }
                }
                other => {
                    if !run.replay.is_empty() {
                        let _ = scoped(rt, |w| {
                            w.remove_resource::<nara_input::FixedInputOverride>()
                        });
                    }
                    return self.respond(seq, error("step_failed", format!("{other:?}")));
                }
            }
        }
        if let Some(c) = &run.condition {
            match run.condition_met(rt.world(), stamp, c) {
                Ok(met) => run.result.condition_met = Some(met),
                Err(_) => {
                    return self.respond(seq, error("condition_failed", "condition unavailable"));
                }
            }
        }
        if run.result.ticks_executed == run.limit || run.result.condition_met == Some(true) {
            if !run.fixed() {
                run.result.ticks_executed =
                    stamp.fixed_tick.saturating_sub(run.result.stamp.fixed_tick) as u32;
            }
            run.result.stamp = stamp;
            return self.respond(seq, Response::Run(run.result));
        }
        let replay = run.replay.get(run.result.ticks_executed as usize);
        if let Some(step) = replay {
            match scoped(rt, |w| step.install(w)) {
                Ok(Ok(())) => (),
                Ok(Err(e)) => return self.respond(seq, error("replay_failed", e)),
                Err(e) => return self.respond(seq, *e),
            }
        }
        if let Some(control) = run.control {
            match rt.request_control(control) {
                RuntimeControlRequestResult::Accepted(ticket) => run.ticket = Some(ticket),
                RuntimeControlRequestResult::Rejected(e) => {
                    if replay.is_some() {
                        let _ = scoped(rt, |w| {
                            w.remove_resource::<nara_input::FixedInputOverride>()
                        });
                    }
                    return self.respond(seq, error("step_rejected", format!("{e:?}")));
                }
            }
        }
        for (index, fault) in &run.faults {
            if run.actions[*index].tick_offset == run.result.ticks_executed
                && let Some(resume) = fault.simulation()
            {
                let Some(sim) = rt.test_simulation() else {
                    return self.respond(
                        seq,
                        error("fault_injection_unavailable", "missing test simulation"),
                    );
                };
                let transition = match resume {
                    None => sim.suspend_simulation(),
                    Some(elapsed) => sim.resume_simulation(elapsed),
                };
                if transition.is_err() {
                    return self.respond(
                        seq,
                        error(
                            "fault_injection_unavailable",
                            "simulation transition rejected",
                        ),
                    );
                }
            }
        }
        self.control_gen += 1;
        if replay.is_none()
            && let Err(e) = scoped(rt, |w| {
                run.inject(
                    w,
                    stamp.fixed_tick,
                    &mut self.replay_order,
                    &mut self.synthetic,
                )
            })
        {
            return self.respond(seq, *e);
        }
        if run.control.is_some() {
            self.run = Some(run)
        } else {
            run.result.stamp = self.stamp(rt.world());
            self.respond(seq, Response::Run(run.result))
        }
    }
}
