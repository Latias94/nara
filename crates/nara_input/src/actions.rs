use std::{
    borrow::Borrow,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::Arc,
    time::Duration,
};

use nara_core::Vec2;
use nara_ecs::Resource;

use crate::{
    ActionBinding, ActionContext, ActionId, ActionMap, ActionMaps, ActionPhase, ActionTransform,
    ActionTrigger, ActionValue, ActionValueKind, AxisValue, BindingRevision, InputBinding,
    InputSeatId, MAX_SEAT_ACTION_MAPS, PausePolicy,
    control::Control,
    fixed::{MAX_FIXED_EDGES, RecordedActions},
    trigger::TriggerTiming,
};

pub(crate) mod evaluation;
mod resolve;
mod routing;
mod seat;

use evaluation::relative_value;
pub(crate) use resolve::resolve_actions;
pub use seat::ActionSeat;

/// One change of an aggregate action value in the current frame.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    all(feature = "serde", feature = "replay"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct ActionEdge {
    pub seat: InputSeatId,
    pub action: ActionId,
    pub context: ActionContext,
    pub phase: ActionPhase,
    pub value: ActionValue,
    /// The physical binding for an individual change. Bulk loss and map changes have no binding.
    pub binding: Option<InputBinding>,
}

/// Frame-level action values and ordered changes. Frame cleanup clears the edges.
/// Use [`crate::FixedActionState`] for input in fixed-step gameplay.
#[derive(Debug, Default, Resource)]
pub struct ActionState {
    held: BTreeMap<ActionKey, HeldAction>,
    edges: ActionEdges,
    pressed_controls: BTreeSet<(InputSeatId, Control)>,
    paused_real_time: Duration,
    generations: BTreeMap<InputSeatId, BindingRevision>,
    last_barrier: u64,
    fixed_barrier: u64,
    // Standalone capture submits presses to a buffer owned by the rollback driver.
    submitted_seats: BTreeSet<InputSeatId>,
    restored: bool,
    pub(crate) buffer_discards: Vec<InputSeatId>,
    suppressed: BTreeSet<(InputSeatId, Control)>,
}

#[derive(Debug, Default)]
struct ActionEdges {
    frame: Vec<ActionEdge>,
    by_phase: HashMap<ActionPhase, HashSet<ActionKey>>,
    pending: Option<PendingFixedInput>,
    steady: Option<Arc<RecordedActions>>,
}

impl ActionEdges {
    fn push(&mut self, edge: ActionEdge) {
        self.by_phase
            .entry(edge.phase)
            .or_default()
            .insert(ActionKey {
                seat: edge.seat,
                context: edge.context.clone(),
                action: edge.action.clone(),
            });
        self.frame.push(edge);
    }

    fn record(
        &mut self,
        key: &ActionKey,
        before: ActionValue,
        value: ActionValue,
        binding: Option<InputBinding>,
    ) {
        if let Some(edge) = action_edge(key, before, value, binding) {
            self.push(edge);
        }
    }
}

#[derive(Debug, Default)]
struct PendingFixedInput {
    events: Vec<PendingEvent>,
    buffer_discards: BTreeSet<InputSeatId>,
    overflowed: bool,
    relative_tail_open: bool,
}

#[derive(Debug)]
enum PendingEvent {
    Look {
        key: ActionKey,
        control: crate::VirtualControlId,
        touch: crate::TouchKey,
        delta: Vec2,
    },
    #[cfg(feature = "replay")]
    Edge(ActionEdge),
    Continuous {
        key: ActionKey,
        kind: ActionValueKind,
        before: ActionTotals,
        after: ActionTotals,
        binding: Option<InputBinding>,
    },
    Relative {
        key: ActionKey,
        control: Control,
        binding: ActionBinding,
        delta: Vec2,
    },
    Pulse {
        sequence: u64,
        key: ActionKey,
        value: ActionValue,
        binding: Option<InputBinding>,
    },
}

impl PendingFixedInput {
    fn push(&mut self, event: PendingEvent) {
        self.relative_tail_open = matches!(event, PendingEvent::Relative { .. });
        if self.events.len() < MAX_FIXED_EDGES {
            self.events.push(event);
        } else {
            self.overflowed = true;
        }
    }

    fn record(
        &mut self,
        key: &ActionKey,
        kind: ActionValueKind,
        before: ActionTotals,
        after: ActionTotals,
        binding: Option<InputBinding>,
    ) {
        if before.sum != after.sum || before.active != after.active {
            self.push(PendingEvent::Continuous {
                key: key.clone(),
                kind,
                before,
                after,
                binding,
            });
        }
    }

    fn relative(&mut self, key: ActionKey, control: Control, binding: &ActionBinding, delta: Vec2) {
        if self.relative_tail_open {
            for event in self.events.iter_mut().rev() {
                match event {
                    PendingEvent::Relative {
                        key: existing,
                        control: source,
                        binding: previous,
                        delta: total,
                    } => {
                        if *existing == key && *source == control && previous == binding {
                            *total += delta;
                            return;
                        }
                    }
                    _ => break,
                }
            }
        }
        self.push(PendingEvent::Relative {
            key,
            control,
            binding: binding.clone(),
            delta,
        });
    }

    fn discard_paused(&mut self, maps: &ActionMaps) {
        self.events.retain(|event| {
            let (seat, context) = match event {
                #[cfg(feature = "replay")]
                PendingEvent::Edge(edge) => (edge.seat, &edge.context),
                PendingEvent::Continuous { key, .. }
                | PendingEvent::Look { key, .. }
                | PendingEvent::Relative { key, .. }
                | PendingEvent::Pulse { key, .. } => (key.seat, &key.context),
            };
            maps.get(seat).and_then(|map| map.pause_policy(context)) != Some(PausePolicy::Discard)
        });
        self.discard_buffers(maps.discarding_buffer_on_pause());
        self.relative_tail_open = false;
    }

    fn discard_buffers(&mut self, seats: impl IntoIterator<Item = InputSeatId>) {
        for seat in seats {
            if self.buffer_discards.len() == MAX_SEAT_ACTION_MAPS
                && !self.buffer_discards.contains(&seat)
            {
                self.overflowed = true;
                break;
            }
            self.buffer_discards.insert(seat);
        }
    }
}

/// A one-tick host action with no physical binding. Submit via [`ActionState::pulse`].
/// Pulses accumulate like tap triggers and never enter the prediction baseline.
#[derive(Debug, Clone, PartialEq)]
pub struct VirtualActionPulse {
    pub seat: InputSeatId,
    pub action: ActionId,
    pub context: Option<ActionContext>,
    pub value: ActionValue,
}

impl VirtualActionPulse {
    #[must_use]
    pub fn new(seat: InputSeatId, action: impl Into<ActionId>) -> Self {
        Self {
            seat,
            action: action.into(),
            context: None,
            value: ActionValue::pressed(),
        }
    }
    #[must_use]
    pub fn with_context(mut self, context: ActionContext) -> Self {
        self.context = Some(context);
        self
    }
    #[must_use]
    pub fn with_value(mut self, value: ActionValue) -> Self {
        self.value = value;
        self
    }
}

impl ActionState {
    /// Latches an action until the next live fixed capture. Overrides leave live input intact.
    /// Use the same value kind as the mapped action. Returns false for invalid or neutral pulses.
    pub fn pulse(&mut self, pulse: VirtualActionPulse) -> bool {
        let value = pulse.value.canonicalized();
        if !value.is_active() || !crate::fixed::valid_value(value) {
            return false;
        }
        let key = ActionKey {
            seat: pulse.seat,
            action: pulse.action,
            context: pulse.context.unwrap_or_default(),
        };
        self.edges
            .pending
            .get_or_insert_default()
            .push(PendingEvent::Pulse {
                sequence: crate::state::next_revision().0,
                key,
                value,
                binding: None,
            });
        true
    }

    pub(crate) fn recorded(&self) -> RecordedActions {
        RecordedActions {
            held: self
                .held
                .iter()
                .filter(|(_, held)| held.visible)
                .map(|(key, held)| {
                    (
                        key.seat,
                        key.action.clone(),
                        key.context.clone(),
                        held.value,
                    )
                })
                .collect(),
            progress: self
                .held
                .iter()
                .filter(|(_, held)| held.progress > 0.0)
                .map(|(key, held)| {
                    (
                        key.seat,
                        key.action.clone(),
                        key.context.clone(),
                        held.progress,
                    )
                })
                .collect(),
            edges: self.edges.frame.clone(),
            buffer_discards: self.buffer_discards.clone(),
            ..RecordedActions::default()
        }
    }

    pub(crate) fn load_recorded(&mut self, actions: &RecordedActions) {
        self.restored = true;
        self.buffer_discards.clone_from(&actions.buffer_discards);
        self.held.clear();
        self.held
            .extend(actions.held.iter().map(|(seat, action, context, value)| {
                let key = ActionKey {
                    seat: *seat,
                    action: action.clone(),
                    context: context.clone(),
                };
                (
                    key,
                    HeldAction {
                        visible: true,
                        ..HeldAction::recorded(*value)
                    },
                )
            }));
        for (seat, action, context, progress) in &actions.progress {
            let key = ActionKey {
                seat: *seat,
                action: action.clone(),
                context: context.clone(),
            };
            self.held
                .entry(key)
                .or_insert_with(|| HeldAction::recorded(ActionValue::released()))
                .progress = *progress;
        }
        self.clear_edges();
        for edge in &actions.edges {
            self.edges.push(edge.clone());
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn load_live_snapshot(&mut self, actions: &RecordedActions) {
        self.load_recorded(actions);
        let pending = self.edges.pending.insert(PendingFixedInput::default());
        pending
            .buffer_discards
            .extend(actions.buffer_discards.iter().copied());
        for edge in &actions.edges {
            pending.push(PendingEvent::Edge(edge.clone()));
        }
    }

    pub(crate) fn track_fixed_input(&mut self, live: bool) {
        self.restored = false;
        self.buffer_discards.clear();
        if live {
            self.edges.pending.get_or_insert_default();
        } else {
            self.edges.pending = None;
        }
    }

    pub(crate) fn clear_fixed_relative(&mut self, window: crate::InputWindowId, seat: InputSeatId) {
        if let Some(pending) = &mut self.edges.pending {
            pending.events.retain(|event| !matches!(event, PendingEvent::Relative { key, control, .. } if (control.window, key.seat) == (window, seat)));
            pending.relative_tail_open = false;
        }
    }

    pub(crate) fn take_fixed_input(&mut self) -> Option<Arc<RecordedActions>> {
        let pending = self.edges.pending.get_or_insert_default();
        if pending.overflowed {
            *pending = PendingFixedInput::default();
            return None;
        }
        if pending.events.is_empty() && pending.buffer_discards.is_empty() {
            return self.steady_fixed_input();
        }
        let mut edges = Vec::new();
        let events = std::mem::take(&mut pending.events);
        let buffer_discards = std::mem::take(&mut pending.buffer_discards)
            .into_iter()
            .collect();
        pending.relative_tail_open = false;
        let mut actions = BTreeMap::new();
        let mut continuous = Vec::new();
        for (key, held) in &self.held {
            let (totals, scripted_visible) = held.fixed_totals();
            if totals.is_visible() || scripted_visible {
                continuous.push((
                    key.seat,
                    key.action.clone(),
                    key.context.clone(),
                    totals.value(held.value.kind()),
                ));
            }
            actions.insert(key.clone(), (held.value.kind(), totals, scripted_visible));
        }
        // Restore the continuous sums from before the first event for each action.
        // Keep hold progress from the end of the tick.
        for event in events.iter().rev() {
            if let PendingEvent::Continuous {
                key, kind, before, ..
            } = event
            {
                let (kind_at_start, totals, _) = actions
                    .entry(key.clone())
                    .or_insert_with(|| (*kind, ActionTotals::default(), false));
                *kind_at_start = *kind;
                totals.sum = before.sum;
                totals.active = before.active;
            }
        }
        let mut relative = RelativeTotals::default();
        for event in &events {
            let (key, value, binding) = match event {
                #[cfg(feature = "replay")]
                PendingEvent::Edge(edge) => {
                    edges.push(edge.clone());
                    continue;
                }
                PendingEvent::Continuous {
                    key,
                    kind,
                    before,
                    after,
                    binding,
                } => {
                    let (current_kind, totals, _) =
                        actions.get_mut(key).expect("continuous baseline");
                    let previous = totals.value(*current_kind);
                    *current_kind = *kind;
                    totals.replace_totals(*before, *after);
                    record(&mut edges, key, previous, totals.value(*kind), *binding);
                    continue;
                }
                PendingEvent::Relative {
                    key,
                    control,
                    binding,
                    delta,
                } => {
                    let (prior, next) = relative.accumulate(key, *control, binding, *delta);
                    let (kind, totals, _) = actions
                        .entry(key.clone())
                        .or_insert_with(|| (next.kind(), ActionTotals::default(), false));
                    let before = totals.value(*kind);
                    totals.replace(prior, next);
                    record(
                        &mut edges,
                        key,
                        before,
                        totals.value(*kind),
                        Some(control.binding),
                    );
                    continue;
                }
                PendingEvent::Look { key, delta, .. } => (key, ActionValue::Axis2d(*delta), None),
                PendingEvent::Pulse {
                    key,
                    value,
                    binding,
                    ..
                } => (key, *value, *binding),
            };
            let (kind, totals, _) = actions
                .entry(key.clone())
                .or_insert_with(|| (value.kind(), ActionTotals::default(), false));
            let before = totals.value(*kind);
            totals.add(value, 0.0);
            record(&mut edges, key, before, totals.value(*kind), binding);
        }
        let mut snapshot = RecordedActions {
            edges,
            buffer_discards,
            ..RecordedActions::default()
        };
        for (key, (kind, totals, scripted_visible)) in actions {
            if totals.progress > 0.0 {
                snapshot.progress.push((
                    key.seat,
                    key.action.clone(),
                    key.context.clone(),
                    totals.progress,
                ));
            }
            if totals.is_visible() || scripted_visible {
                snapshot
                    .held
                    .push((key.seat, key.action, key.context, totals.value(kind)));
            }
        }
        snapshot.continuous = (continuous != snapshot.held).then_some(continuous);
        if !snapshot.within_limits() {
            if let Some(pending) = &mut self.edges.pending {
                *pending = PendingFixedInput::default();
            }
            return None;
        }
        Some(Arc::new(snapshot))
    }

    fn steady_fixed_input(&mut self) -> Option<Arc<RecordedActions>> {
        let held = || {
            self.held.iter().filter_map(|(key, held)| {
                let (totals, scripted_visible) = held.fixed_totals();
                (totals.is_visible() || scripted_visible).then(|| {
                    (
                        key.seat,
                        &key.action,
                        &key.context,
                        totals.value(held.value.kind()),
                    )
                })
            })
        };
        let progress = || {
            self.held.iter().filter_map(|(key, held)| {
                let (totals, _) = held.fixed_totals();
                (totals.progress > 0.0).then_some((
                    key.seat,
                    &key.action,
                    &key.context,
                    totals.progress,
                ))
            })
        };
        if let Some(cached) = &self.edges.steady
            && held().eq(cached
                .held
                .iter()
                .map(|(seat, action, context, value)| (*seat, action, context, *value)))
            && progress().eq(cached
                .progress
                .iter()
                .map(|(seat, action, context, value)| (*seat, action, context, *value)))
        {
            return Some(Arc::clone(cached));
        }
        let snapshot = RecordedActions {
            held: held()
                .map(|(seat, action, context, value)| {
                    (seat, action.clone(), context.clone(), value)
                })
                .collect(),
            progress: progress()
                .map(|(seat, action, context, value)| {
                    (seat, action.clone(), context.clone(), value)
                })
                .collect(),
            ..RecordedActions::default()
        };
        if !snapshot.within_limits() {
            return None;
        }
        Some(Arc::clone(self.edges.steady.insert(Arc::new(snapshot))))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RecordedActionKey<C, A> {
    pub(crate) seat: InputSeatId,
    pub(crate) context: C,
    pub(crate) action: A,
}
type ActionKey = RecordedActionKey<ActionContext, ActionId>;

// BTreeMap can compare a borrowed address in the same seat/context/action order as owned keys.
trait ActionAddress {
    fn parts(&self) -> (InputSeatId, &str, &str);
}

impl ActionAddress for ActionKey {
    fn parts(&self) -> (InputSeatId, &str, &str) {
        (self.seat, self.context.as_str(), self.action.as_str())
    }
}

impl ActionAddress for (InputSeatId, &str, &str) {
    fn parts(&self) -> (InputSeatId, &str, &str) {
        *self
    }
}

impl<'a> Borrow<dyn ActionAddress + 'a> for ActionKey {
    fn borrow(&self) -> &(dyn ActionAddress + 'a) {
        self
    }
}

impl PartialEq for dyn ActionAddress + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

// Use the same borrowed representation for hashing owned keys and seat lookups.
impl Hash for ActionKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl Hash for dyn ActionAddress + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl Eq for dyn ActionAddress + '_ {}

impl PartialOrd for dyn ActionAddress + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn ActionAddress + '_ {
    fn cmp(&self, other: &Self) -> Ordering {
        self.parts().cmp(&other.parts())
    }
}

type RelativeSources<'a> = Vec<(&'a ActionBinding, Vec2)>;

#[derive(Default)]
struct RelativeTotals<'a>(BTreeMap<(&'a ActionKey, Control), RelativeSources<'a>>);

impl<'a> RelativeTotals<'a> {
    fn accumulate(
        &mut self,
        key: &'a ActionKey,
        control: Control,
        binding: &'a ActionBinding,
        delta: Vec2,
    ) -> (ActionValue, ActionValue) {
        let sources = self.0.entry((key, control)).or_default();
        let index = sources
            .iter()
            .position(|(source, _)| *source == binding)
            .unwrap_or_else(|| {
                sources.push((binding, Vec2::ZERO));
                sources.len() - 1
            });
        let total = &mut sources[index].1;
        let prior = relative_value(control, binding, *total);
        *total += delta;
        let next = relative_value(control, binding, *total);
        (prior, next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ActionSource {
    Physical(Control),
    Virtual {
        control: crate::VirtualControlId,
        touch: crate::TouchKey,
    },
}
#[derive(Debug)]
struct HeldAction {
    value: ActionValue,
    visible: bool,
    progress: f32,
    map: BindingRevision,
    context: BindingRevision,
    contributions: BTreeMap<ActionSource, Contribution>,
    continuous: ActionTotals,
}

impl HeldAction {
    fn recorded(value: ActionValue) -> Self {
        // Live generations start at one. Replay has no live map or context.
        Self::new(
            value,
            BindingRevision::default(),
            BindingRevision::default(),
        )
    }

    fn new(value: ActionValue, map: BindingRevision, context: BindingRevision) -> Self {
        Self {
            value,
            visible: false,
            progress: 0.0,
            map,
            context,
            contributions: BTreeMap::new(),
            continuous: ActionTotals::default(),
        }
    }

    fn matches_map(&self, key: &ActionKey, map: &ActionMap, maps: &ActionMaps) -> bool {
        self.map == map.generation
            && maps.effective_token(key.seat, &key.context) == Some(self.context)
    }

    fn publish(&mut self, edges: &mut ActionEdges, key: &ActionKey, binding: Option<InputBinding>) {
        let kind = self.value.kind();
        let mut totals = ActionTotals::default();
        for contribution in self.contributions.values() {
            totals.add(contribution.value, contribution.progress);
        }
        let next = totals.value(kind);
        edges.record(key, self.value, next, binding);
        self.value = next;
        self.visible = totals.is_visible();
        self.progress = totals.progress;

        let continuous = self.continuous_totals();
        if let Some(pending) = &mut edges.pending {
            pending.record(key, kind, self.continuous, continuous, binding);
        }
        self.continuous = continuous;
    }

    fn continuous_totals(&self) -> ActionTotals {
        let mut totals = ActionTotals::default();
        for (control, contribution) in &self.contributions {
            if !matches!(control,ActionSource::Physical(c) if c.binding.is_relative())
                && !contribution.pulse
            {
                totals.add(contribution.value, contribution.progress);
            }
        }
        totals
    }

    fn fixed_totals(&self) -> (ActionTotals, bool) {
        if self.contributions.is_empty() {
            let mut totals = ActionTotals::default();
            totals.add(self.value, self.progress);
            (totals, self.visible)
        } else {
            (self.continuous, false)
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ActionTotals {
    sum: [f64; 2],
    active: usize,
    progress: f32,
}

impl ActionTotals {
    fn add(&mut self, value: ActionValue, progress: f32) {
        self.progress = self.progress.max(progress);
        self.active += usize::from(value.is_active());
        for (sum, axis) in self.sum.iter_mut().zip(Self::axes(value).to_array()) {
            *sum += f64::from(axis);
        }
    }

    fn replace(&mut self, prior: ActionValue, next: ActionValue) {
        self.active = self.active + usize::from(next.is_active()) - usize::from(prior.is_active());
        let prior = Self::axes(prior).to_array();
        let next = Self::axes(next).to_array();
        for (sum, (prior, next)) in self.sum.iter_mut().zip(prior.into_iter().zip(next)) {
            *sum += f64::from(next) - f64::from(prior);
        }
    }

    fn replace_totals(&mut self, prior: Self, next: Self) {
        self.active = self.active - prior.active + next.active;
        for (sum, (prior, next)) in self.sum.iter_mut().zip(prior.sum.into_iter().zip(next.sum)) {
            *sum += next - prior;
        }
    }

    fn axes(value: ActionValue) -> Vec2 {
        match value {
            ActionValue::Button(_) => Vec2::ZERO,
            ActionValue::Axis(value) => Vec2::new(value.get(), 0.0),
            ActionValue::Axis2d(value) => value,
        }
    }

    fn is_visible(&self) -> bool {
        self.active != 0
    }

    fn value(&self, kind: ActionValueKind) -> ActionValue {
        let [horizontal, vertical] = self.sum;
        match kind {
            ActionValueKind::Button => ActionValue::Button(self.is_visible()),
            ActionValueKind::Axis => ActionValue::Axis(
                AxisValue::new(horizontal.clamp(-1.0, 1.0) as f32).unwrap_or_default(),
            ),
            ActionValueKind::Axis2d => ActionValue::axis2d(
                Vec2::new(horizontal as f32, vertical as f32).clamp_length_max(1.0),
            ),
        }
    }
}

#[derive(Debug)]
struct Contribution {
    slot: usize,
    input: ActionValue,
    value: ActionValue,
    vector: Vec2,
    // The old slot can already be replaced when the mapping is invalidated.
    secondary_axis: Option<InputBinding>,
    timing: TriggerTiming,
    progress: f32,
    last_frame: u64,
    pulse: bool,
}

impl Contribution {
    fn new(slot: usize, neutral: ActionValue) -> Self {
        Self {
            slot,
            input: neutral,
            value: neutral,
            vector: Vec2::ZERO,
            secondary_axis: None,
            timing: TriggerTiming::default(),
            progress: 0.0,
            last_frame: 0,
            pulse: false,
        }
    }

    fn set_input(
        &mut self,
        trigger: &ActionTrigger,
        now: Duration,
        frame: u64,
        input: ActionValue,
        chord_held: bool,
    ) {
        self.pulse = matches!(
            trigger,
            ActionTrigger::Tap { .. } | ActionTrigger::DoubleTap { .. }
        );
        self.value = match trigger {
            ActionTrigger::Down => input,
            ActionTrigger::Chord { .. } => {
                if chord_held {
                    input
                } else {
                    ActionValue::neutral(input.kind())
                }
            }
            _ => self.timing.sample(trigger, now, self.input, input),
        };
        self.progress = self.timing.progress(trigger, now);
        self.input = input;
        self.last_frame = frame;
    }

    fn advance(&mut self, trigger: &ActionTrigger, now: Duration) {
        if trigger.is_timed() {
            self.value = self.timing.advance(trigger, now, self.input);
            self.progress = self.timing.progress(trigger, now);
        }
    }

    fn update_chord(&mut self, held: bool) {
        self.value = if held {
            self.input
        } else {
            ActionValue::neutral(self.input.kind())
        };
    }

    fn is_retained(&self) -> bool {
        self.input.is_active()
            || self.value.is_active()
            || self.vector != Vec2::ZERO
            || self.timing.waiting_for_second_tap()
    }
}

fn record(
    edges: &mut Vec<ActionEdge>,
    key: &ActionKey,
    before: ActionValue,
    value: ActionValue,
    binding: Option<InputBinding>,
) {
    if let Some(edge) = action_edge(key, before, value, binding) {
        edges.push(edge);
    }
}

fn action_edge(
    key: &ActionKey,
    before: ActionValue,
    value: ActionValue,
    binding: Option<InputBinding>,
) -> Option<ActionEdge> {
    let phase = match (before.is_active(), value.is_active()) {
        (false, true) => ActionPhase::Started,
        (true, false) => ActionPhase::Released,
        (true, true) if before != value => ActionPhase::Changed,
        _ => return None,
    };
    Some(ActionEdge {
        seat: key.seat,
        action: key.action.clone(),
        context: key.context.clone(),
        phase,
        value,
        binding,
    })
}
