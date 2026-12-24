use super::{
    rpc::{error, scoped},
    *,
};
use SessionRpcResponse as Response;
use nara_dev_protocol::dev_channel::MAX_STEP_FIXED_TICKS;

pub(super) struct ActiveRun {
    sequence: u64,
    control: Option<RuntimeControl>,
    ticket: Option<RuntimeControlTicket>,
    limit: u32,
    condition: Option<StepUntilCondition>,
    inputs: Vec<TickInputEvent>,
    actions: Vec<TickActionCall>,
    result: RunResponse,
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
        Ok(Self {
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
    fn condition_met(
        &self,
        w: &World,
        stamp: SessionSampleStamp,
        c: &StepUntilCondition,
    ) -> Result<bool, String> {
        let p = w.get_resource::<DevRuntimeProviders>();
        match c {
            StepUntilCondition::FixedTick { target } => Ok(stamp.fixed_tick >= *target),
            StepUntilCondition::ActionQueueIdle => Ok(self
                .actions
                .iter()
                .all(|a| a.tick_offset < self.result.ticks_executed)),
            StepUntilCondition::ReloadIdle => {
                Ok(p.and_then(|p| p.sync_idle.as_ref()).is_none_or(|f| f(w)))
            }
            _ => p
                .and_then(|p| p.condition_handler.as_ref())
                .ok_or("missing condition handler")?(w, c),
        }
    }
    fn inject(&mut self, w: &mut World, tick: u64, order: &mut (u64, u32)) {
        let p = w.get_resource::<DevRuntimeProviders>();
        let input = p.and_then(|p| p.input_handler.clone());
        let action = p.and_then(|p| p.action_handler.clone());
        let offset = self.result.ticks_executed;
        for (i, e) in self
            .inputs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.tick_offset == offset)
        {
            let receipt = if let Some(f) = &input {
                f(w, i, tick, e)
            } else {
                crate::bindings::input::inject(w, i, tick, e)
            };
            self.result.input_receipts.push(receipt);
        }
        for (index, a) in self
            .actions
            .iter()
            .enumerate()
            .filter(|(_, a)| a.tick_offset == offset)
        {
            let receipt = if let Some(f) = &action {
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
            if receipt.ok {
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
    pub(super) fn interrupt_run(&mut self) {
        if let Some(r) = self.run.take() {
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
        if let Some(ticket) = run.ticket {
            match rt.control_status(ticket) {
                Some(RuntimeControlStatus::Pending) => {
                    self.run = Some(run);
                    return;
                }
                Some(RuntimeControlStatus::Applied) => {
                    run.result.ticks_executed += 1;
                }
                other => return self.respond(seq, error("step_failed", format!("{other:?}"))),
            }
        }
        #[cfg(feature = "scene")]
        let queue_busy = if matches!(run.condition, Some(StepUntilCondition::ActionQueueIdle))
            && run.result.ticks_executed < run.limit
        {
            // The queue exposes a FIFO drain, but no read-only length. Calls scheduled by a
            // handler are intentionally left for the next boundary.
            match scoped(rt, nara_reflect::drain_runtime_action_queue) {
                Ok(results) => !results.is_empty(),
                Err(e) => return self.respond(seq, *e),
            }
        } else {
            false
        };
        #[cfg(not(feature = "scene"))]
        let queue_busy = false;
        if let Some(c) = &run.condition {
            match run.condition_met(rt.world(), stamp, c) {
                Ok(met) => run.result.condition_met = Some(met && !queue_busy),
                Err(e) => return self.respond(seq, error("condition_failed", e)),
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
        if let Some(control) = run.control {
            match rt.request_control(control) {
                RuntimeControlRequestResult::Accepted(ticket) => run.ticket = Some(ticket),
                RuntimeControlRequestResult::Rejected(e) => {
                    return self.respond(seq, error("step_rejected", format!("{e:?}")));
                }
            }
        }
        self.control_gen += 1;
        if let Err(e) = scoped(rt, |w| {
            run.inject(w, stamp.fixed_tick, &mut self.replay_order)
        }) {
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
