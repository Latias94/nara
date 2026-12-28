//! Numeric diagnostics only. Never retain input events, text, composition or labels.
use crate::*;
use crate::{
    calibration::pipeline::CalibratedSample,
    control::{Control, ControlLoss, Sample},
};
use nara_ecs::{ResMut, Resource, SystemParam};
use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq)]
pub struct InputTraceRecord {
    pub event_id: u64,
    pub parents: Vec<u64>,
    pub seat: InputSeatId,
    pub window: InputWindowId,
    pub binding_revision: BindingRevision,
    pub stage: InputTraceStage,
    pub reason: InputTraceReason,
    pub fixed_tick: Option<u64>,
    pub contribution_id: Option<u64>,
    pub binding_id: Option<u64>,
    pub action_id: Option<u64>,
}
#[derive(Resource, Default)]
pub struct InputTrace {
    capacity: usize,
    records: VecDeque<InputTraceRecord>,
    dropped: u64,
}
impl InputTrace {
    pub const DEFAULT_CAPACITY: usize = 2048;
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            ..Default::default()
        }
    }
    pub fn enable(&mut self, capacity: usize) {
        *self = Self::with_capacity(capacity);
    }
    pub fn disable(&mut self) {
        *self = Self::default();
    }
    pub fn records(&self) -> impl DoubleEndedIterator<Item = &InputTraceRecord> {
        self.records.iter()
    }
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
    pub fn is_enabled(&self) -> bool {
        self.capacity != 0
    }
    fn push(&mut self, record: InputTraceRecord) {
        if self.capacity == 0 {
            return;
        }
        if self.records.len() == self.capacity {
            self.records.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.records.push_back(record);
    }
}
fn identifier(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325, |v, b| {
        (v ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}
#[derive(Clone, Copy)]
struct Parent {
    owner: InputConsumptionOwner,
    event: u64,
    seat: InputSeatId,
    window: InputWindowId,
    action: u64,
    context: u64,
    revision: BindingRevision,
    contribution: u64,
    phase: Option<ActionPhase>,
}
#[derive(Resource, Default)]
pub(crate) struct InputParents(VecDeque<Parent>);
#[derive(SystemParam)]
pub(crate) struct Diagnostics<'w> {
    active: nara_ecs::Res<'w, ActiveInputDevice>,
    trace: ResMut<'w, InputTrace>,
    causal: ResMut<'w, InputCausalState>,
    ledger: ResMut<'w, InputCorrelationLedger>,
    parents: ResMut<'w, InputParents>,
}
const CAP: usize = InputCorrelationLedger::CAPACITY;
#[derive(Default)]
pub(crate) struct Observation<'a> {
    pub sample: Option<CalibratedSample>,
    pub matches: &'a [usize],
    pub emitted: &'a [ActionEdge],
    pub suppressed: bool,
}
impl Diagnostics<'_> {
    pub(crate) fn observe(
        &mut self,
        frame: &InputFrame,
        maps: &ActionMaps,
        index: usize,
        observation: Observation<'_>,
    ) {
        let Observation {
            sample,
            matches,
            emitted,
            suppressed,
        } = observation;
        use InputConsumptionOwner as Owner;
        use InputDispositionReason as Status;
        use InputTraceReason as Reason;
        use InputTraceStage as Stage;
        let edge = &frame.edges()[index];
        let seat = edge.seat;
        let window = edge.window;
        let event_id = frame.event_ids[index];
        let revision = maps.evaluator().revision(seat);
        let mut owner = frame.owners[index];
        let cancelled = ControlLoss::from_edge(edge).is_some();
        let blocked = maps.blocked(seat, &ActionContext::gameplay());
        let status = if cancelled {
            owner = Owner::System;
            Status::Cancelled
        } else if frame.is_consumed(index) {
            Status::Consumed
        } else if !matches.is_empty() {
            owner = Owner::Gameplay;
            Status::Delivered
        } else if blocked || suppressed {
            owner = Owner::System;
            Status::Blocked
        } else {
            Status::Unbound
        };
        let correlation = edge.correlation;
        let mut disposition = |contribution_id| {
            if let Some(correlation) = correlation {
                self.ledger.record(InputDispositionRecord {
                    correlation,
                    edge_id: event_id,
                    contribution_id,
                    owner,
                    reason: status,
                });
            }
        };
        // One final disposition for each projected edge, followed by all contributions.
        disposition(None);
        if matches!(edge.kind, InputEdgeKind::Text(_) | InputEdgeKind::Ime(_)) {
            return;
        }
        self.causal.snapshot.window = window;
        self.causal.snapshot.seat = seat;
        let (source_device, device) = match edge.kind {
            InputEdgeKind::Touch { .. } => (InputEventDevice::Touch, self.active.for_seat(seat)),
            InputEdgeKind::Gamepad { gamepad, .. } => (
                InputEventDevice::Gamepad(gamepad),
                InputDeviceKind::Gamepad(gamepad),
            ),
            _ => (
                InputEventDevice::KeyboardMouse,
                InputDeviceKind::KeyboardMouse,
            ),
        };
        let (control, raw_value) = Control::sample(edge).map_or((0, None), |(c, s)| {
            let code = match c.binding {
                // A numeric key discriminant would still disclose typed keys.
                InputBinding::Key(_) => 0,
                InputBinding::GamepadButton(b) => 0x10000 + u32::from(b),
                InputBinding::GamepadAxis(a) => 0x20000 + u32::from(a),
                InputBinding::Mouse(b) => {
                    0x30000
                        + match b {
                            MouseButton::Left => 0,
                            MouseButton::Right => 1,
                            MouseButton::Middle => 2,
                            MouseButton::Other(n) => 3 + u32::from(n),
                        }
                }
                _ => 0,
            };
            (
                code,
                Some(match s {
                    Sample::Axis(v) => v.get(),
                    Sample::Button(p) => u8::from(p == ButtonTransitionPhase::Pressed) as f32,
                }),
            )
        });
        let calibrated_value = match sample {
            Some(CalibratedSample::Axis(v, _)) => Some(v.get()),
            _ => raw_value,
        };
        let mut decision = InputWhyDecision {
            source_device,
            event_id,
            device,
            control,
            raw_value,
            calibrated_value,
            binding_id: None,
            winning_context_id: None,
            consumed_by: owner,
            trigger_phase: None,
            fixed_tick: None,
            fixed_action_emitted: false,
            stage: Stage::Physical,
            reason: Reason::Unbound,
        };
        let mut record = InputTraceRecord {
            event_id,
            parents: vec![],
            seat,
            window,
            binding_revision: revision,
            stage: Stage::Physical,
            reason: Reason::Matched,
            fixed_tick: None,
            contribution_id: None,
            binding_id: None,
            action_id: None,
        };
        self.trace.push(record.clone());
        if sample.is_some() {
            record.stage = Stage::Calibrated;
            self.trace.push(record.clone());
            decision.stage = record.stage;
        }
        let nav = frame
            .navigation
            .get(index)
            .copied()
            .flatten()
            .filter(|_| matches!(owner, Owner::Ui | Owner::WorldUi));
        let map = if nav.is_some() {
            Some(maps.navigation_map(seat))
        } else {
            maps.get(seat)
        };
        if let Some(map) = map {
            for slot in matches.iter().copied().chain(nav.map(|v| v.1)) {
                let Some(binding) = map.binding_at(slot) else {
                    continue;
                };
                let action = identifier(binding.action.as_str());
                let context = identifier(binding.context.as_str());
                let contribution = crate::state::next_revision().0;
                disposition(Some(contribution));
                record.contribution_id = Some(contribution);
                record.action_id = Some(action);
                record.binding_id = map
                    .definition()
                    .binding_id(slot)
                    .map(|id| identifier(id.as_str()))
                    .or(Some(slot as u64));
                record.stage = Stage::BindingMatched;
                self.trace.push(record.clone());
                record.stage = Stage::ContextSelected;
                self.trace.push(record.clone());
                if decision.binding_id.is_none() {
                    decision.binding_id = record.binding_id;
                    decision.winning_context_id = Some(context);
                    decision.stage = record.stage;
                    decision.reason = Reason::Matched;
                }
                if nav.is_some() {
                    self.causal.snapshot.last_action = Some(InputLastActionSummary {
                        event_id,
                        action_id: action,
                        phase: ActionPhase::Started,
                        consumed_by: owner,
                        scope_id: Some(context),
                    });
                }
                if owner == Owner::Gameplay {
                    if self.parents.0.len() == CAP {
                        self.parents.0.pop_front();
                    }
                    self.parents.0.push_back(Parent {
                        owner,
                        event: event_id,
                        seat,
                        window,
                        action,
                        context,
                        revision,
                        contribution,
                        phase: emitted
                            .iter()
                            .find(|e| e.action == binding.action && e.context == binding.context)
                            .map(|e| e.phase),
                    });
                }
            }
        }
        if owner == Owner::VirtualControls {
            for edge in emitted {
                let action = identifier(edge.action.as_str());
                let context = identifier(edge.context.as_str());
                let contribution = crate::state::next_revision().0;
                disposition(Some(contribution));
                record.action_id = Some(action);
                record.contribution_id = Some(contribution);
                record.stage = Stage::ContextSelected;
                self.trace.push(record.clone());
                decision.winning_context_id = Some(context);
                if self.parents.0.len() == CAP {
                    self.parents.0.pop_front();
                }
                self.parents.0.push_back(Parent {
                    owner,
                    event: event_id,
                    seat,
                    window,
                    action,
                    context,
                    revision,
                    contribution,
                    phase: Some(edge.phase),
                });
            }
        }
        if let Some(last) = emitted.last() {
            decision.trigger_phase = Some(last.phase);
            decision.stage = Stage::Triggered;
            decision.reason = Reason::Triggered;
            self.causal.snapshot.last_action = Some(InputLastActionSummary {
                event_id,
                action_id: identifier(last.action.as_str()),
                phase: last.phase,
                consumed_by: owner,
                scope_id: Some(identifier(last.context.as_str())),
            });
        }
        match status {
            Status::Consumed => {
                decision.stage = Stage::Consumed;
                decision.reason = Reason::Consumed;
            }
            Status::Cancelled => {
                decision.stage = Stage::Cancelled;
                decision.reason = Reason::DeviceLost;
            }
            Status::Blocked => {
                decision.stage = Stage::Cancelled;
                decision.reason = if suppressed {
                    Reason::StaleBinding
                } else {
                    Reason::Blocked
                };
            }
            _ if calibrated_value == Some(0.) && raw_value != Some(0.) && emitted.is_empty() => {
                decision.reason = Reason::DeadZone
            }
            _ => {}
        }
        record.stage = decision.stage;
        record.reason = decision.reason;
        self.trace.push(record);
        if self.causal.decisions.len() == CAP {
            self.causal.decisions.pop_front();
        }
        self.causal.decisions.push_back(decision);
    }
    pub(crate) fn cancel_stale(&mut self, maps: &ActionMaps) {
        self.parents.0.retain(|p| {
            let reason = if p.context == identifier(ActionContext::GAMEPLAY_NAME)
                && maps
                    .barriers
                    .get(&p.seat)
                    .is_some_and(|b| b.sequence >= p.event)
            {
                InputTraceReason::ModalConsumed
            } else if maps
                .get(p.seat)
                .is_none_or(|map| map.generation.0 > p.event)
            {
                InputTraceReason::StaleBinding
            } else {
                return true;
            };
            let Some(d) = self
                .causal
                .decisions
                .iter_mut()
                .rev()
                .find(|d| d.event_id == p.event)
            else {
                return false;
            };
            d.stage = InputTraceStage::Cancelled;
            d.reason = reason;
            d.consumed_by = InputConsumptionOwner::System;
            self.trace.push(InputTraceRecord {
                event_id: p.event,
                parents: vec![],
                seat: p.seat,
                window: p.window,
                binding_revision: p.revision,
                stage: d.stage,
                reason,
                fixed_tick: None,
                contribution_id: Some(p.contribution),
                binding_id: d.binding_id,
                action_id: Some(p.action),
            });
            false
        });
    }
    pub(crate) fn fixed(
        &mut self,
        tick: u64,
        fixed: &FixedActionState,
        buffer: &ActionBuffer,
        maps: &ActionMaps,
    ) {
        self.cancel_stale(maps);
        if self.parents.0.is_empty() {
            return;
        }
        for edge in fixed.edges() {
            let action = identifier(edge.action.as_str());
            let context = identifier(edge.context.as_str());
            let mut sources = self.parents.0.iter().filter(|p| {
                p.seat == edge.seat
                    && p.action == action
                    && p.context == context
                    && p.phase.is_none_or(|phase| phase == edge.phase)
            });
            let Some(parent) = sources.next_back().copied() else {
                continue;
            };
            let mut parents = Vec::new();
            for p in std::iter::once(&parent).chain(sources.rev()).take(32) {
                if self.trace.is_enabled() {
                    parents.push(p.event);
                }
                if let Some(d) = self
                    .causal
                    .decisions
                    .iter_mut()
                    .rev()
                    .find(|d| d.event_id == p.event)
                {
                    d.fixed_tick = Some(tick);
                    d.fixed_action_emitted = true;
                    if d.trigger_phase.is_none() {
                        d.trigger_phase = Some(edge.phase);
                    }
                    d.stage = InputTraceStage::FixedPublished;
                    d.reason = InputTraceReason::Published;
                }
            }
            let mut record = InputTraceRecord {
                event_id: parent.event,
                parents,
                seat: edge.seat,
                window: parent.window,
                binding_revision: parent.revision,
                stage: InputTraceStage::FixedPublished,
                reason: InputTraceReason::Published,
                fixed_tick: Some(tick),
                contribution_id: Some(parent.contribution),
                binding_id: None,
                action_id: Some(action),
            };
            self.trace.push(record.clone());
            if buffer.buffers(edge) {
                record.stage = InputTraceStage::Buffered;
                record.reason = InputTraceReason::Buffered;
                self.trace.push(record);
            }
            self.causal.snapshot.last_action = Some(InputLastActionSummary {
                event_id: parent.event,
                action_id: action,
                phase: edge.phase,
                consumed_by: parent.owner,
                scope_id: Some(context),
            });
        }
        self.parents.0.retain(|p| {
            !fixed.edges().iter().any(|e| {
                e.seat == p.seat
                    && identifier(e.action.as_str()) == p.action
                    && identifier(e.context.as_str()) == p.context
            })
        });
    }
}
pub(crate) fn summarize(
    (controls, mixer): (
        nara_ecs::Res<crate::VirtualControls>,
        nara_ecs::Res<crate::HapticsMixer>,
    ),
    mut diagnostics: Diagnostics,
    maps: nara_ecs::Res<ActionMaps>,
    active: nara_ecs::Res<ActiveInputDevice>,
    capture: nara_ecs::Res<InputCapture>,
    buffer: nara_ecs::Res<ActionBuffer>,
    #[cfg(feature = "gamepad")] devices: Option<nara_ecs::Res<crate::GamepadDevices>>,
) {
    diagnostics.cancel_stale(&maps);
    let s = &mut diagnostics.causal.snapshot;
    let seat = s.seat;
    s.available = true;
    s.active_device = active.for_seat(seat);
    s.binding_revision = maps.evaluator().revision(seat);
    s.confirm = Some(maps.confirm_convention(seat));
    let resolver = PromptResolver::new(&maps, &active);
    #[cfg(feature = "gamepad")]
    let resolver = if let Some(devices) = devices {
        resolver.with_gamepads(&devices)
    } else {
        resolver
    };
    s.layout = Some(resolver.family(seat));
    s.buffers = buffer.summary();
    s.haptics = Some(mixer.summary(seat));
    s.capture.touches = controls.contact_count(s.window, seat);
    s.capture.remapping = capture.is_active(seat);
    s.contexts.clear();
    if let Some(map) = maps.get(seat) {
        for c in map
            .definition()
            .contexts()
            .iter()
            .filter(|c| map.is_context_enabled(&c.context))
        {
            s.contexts.push(InputContextSummary {
                context_id: identifier(c.context.as_str()),
                priority: 0,
                policy: ModalPolicy::PassThrough,
            });
        }
    }
    if maps
        .navigation_map(seat)
        .is_context_enabled(&ActionContext::navigation())
        && !s
            .contexts
            .iter()
            .any(|c| c.context_id == identifier(NAVIGATION_CONTEXT))
    {
        s.contexts.push(InputContextSummary {
            context_id: identifier(NAVIGATION_CONTEXT),
            priority: 0,
            policy: ModalPolicy::PassThrough,
        });
    }
    for (_, layer) in maps
        .context_stack()
        .layers()
        .filter(|(_, layer)| layer.seat.is_none_or(|v| v == seat))
    {
        let context_id = identifier(layer.context.as_str());
        s.contexts.retain(|c| c.context_id != context_id);
        s.contexts.push(InputContextSummary {
            context_id,
            priority: layer.priority,
            policy: layer.policy,
        });
    }
    s.contexts.sort_by_key(|c| std::cmp::Reverse(c.priority));
}
