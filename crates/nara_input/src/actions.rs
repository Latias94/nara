use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::Duration,
};

use nara_app::{RealTime, VirtualTime};
use nara_core::Vec2;
use nara_ecs::{Res, ResMut, Resource};

use crate::{
    ActionBinding, ActionBuffer, ActionContext, ActionId, ActionMap, ActionMaps, ActionPhase,
    ActionTransform, ActionTrigger, ActionValue, ActionValueKind, AxisValue, ButtonTransitionPhase,
    InputBinding, InputFrame, InputSeatId, RadialDeadZone,
    calibration::pipeline::{CalibratedEdge, CalibratedInput, CalibratedSample},
    control::Control,
    trigger::TriggerTiming,
};

#[cfg(feature = "replay")]
use crate::replay::{FixedInputReplay, RecordedActions};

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
#[cfg_attr(
    feature = "replay",
    doc = "[`crate::replay::FixedInput`] provides the simulation's tick snapshot."
)]
#[derive(Debug, Default, Resource)]
pub struct ActionState {
    held: BTreeMap<ActionKey, HeldAction>,
    edges: ActionEdges,
    pressed_controls: BTreeSet<(InputSeatId, Control)>,
}

#[derive(Debug, Default)]
struct ActionEdges {
    frame: Vec<ActionEdge>,
    #[cfg(feature = "replay")]
    pending: Option<PendingFixedInput>,
}

#[cfg(feature = "replay")]
#[derive(Debug, Default)]
struct PendingFixedInput {
    events: Vec<PendingEvent>,
    overflowed: bool,
    relative_tail_open: bool,
}

#[cfg(feature = "replay")]
#[derive(Debug)]
enum PendingEvent {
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
        key: ActionKey,
        value: ActionValue,
        binding: InputBinding,
    },
}

#[cfg(feature = "replay")]
impl PendingFixedInput {
    fn push(&mut self, event: PendingEvent) {
        self.relative_tail_open = matches!(event, PendingEvent::Relative { .. });
        if self.events.len() < crate::replay::ReplayLog::MAX_EDGES_PER_TICK {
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
        if self.relative_tail_open
            && let Some(PendingEvent::Relative {
                key: existing,
                control: source,
                binding: previous,
                delta: total,
            }) = self.events.last_mut()
            && *existing == key
            && *source == control
            && previous == binding
        {
            *total += delta;
            return;
        }
        self.push(PendingEvent::Relative {
            key,
            control,
            binding: binding.clone(),
            delta,
        });
    }
}

impl ActionState {
    #[cfg(feature = "replay")]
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
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn load_recorded(&mut self, actions: &RecordedActions) {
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
                        ..HeldAction::new(*value, Weak::new(), Weak::new())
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
                .or_insert_with(|| {
                    HeldAction::new(ActionValue::released(), Weak::new(), Weak::new())
                })
                .progress = *progress;
        }
        self.edges.frame.clone_from(&actions.edges);
        if let Some(pending) = &mut self.edges.pending {
            *pending = PendingFixedInput::default();
            for edge in &actions.edges {
                pending.push(PendingEvent::Edge(edge.clone()));
            }
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn track_fixed_input(&mut self, live: bool) {
        if live {
            self.edges.pending.get_or_insert_default();
        } else {
            self.edges.pending = None;
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn clear_fixed_relative(&mut self, window: crate::InputWindowId, seat: InputSeatId) {
        if let Some(pending) = &mut self.edges.pending {
            pending.events.retain(|event| !matches!(event, PendingEvent::Relative { key, control, .. } if (control.window, key.seat) == (window, seat)));
            pending.relative_tail_open = false;
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn take_fixed_input(&mut self) -> Option<RecordedActions> {
        let pending = self.edges.pending.get_or_insert_default();
        if pending.overflowed {
            return None;
        }
        let mut edges = Vec::new();
        let events = std::mem::take(&mut pending.events);
        let mut actions = BTreeMap::new();
        for (key, held) in &self.held {
            let scripted = held.contributions.is_empty();
            let mut totals = held.continuous_totals();
            if scripted {
                totals.add(held.value, held.progress);
            }
            actions.insert(
                key.clone(),
                (held.value.kind(), totals, scripted && held.visible),
            );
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
                PendingEvent::Pulse {
                    key,
                    value,
                    binding,
                } => (key, *value, *binding),
            };
            let (kind, totals, _) = actions
                .entry(key.clone())
                .or_insert_with(|| (value.kind(), ActionTotals::default(), false));
            let before = totals.value(*kind);
            totals.add(value, 0.0);
            record(&mut edges, key, before, totals.value(*kind), Some(binding));
        }
        let mut snapshot = RecordedActions {
            edges,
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
        Some(snapshot)
    }

    #[must_use]
    pub fn button(&self, action: &str) -> bool {
        self.pressed(action)
    }

    #[must_use]
    pub fn pressed(&self, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY).pressed(action)
    }

    #[must_use]
    pub fn pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY)
            .pressed_in(context, action)
    }

    #[must_use]
    pub fn axis(&self, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY).axis(action)
    }

    #[must_use]
    pub fn axis_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY).axis_in(context, action)
    }

    #[must_use]
    pub fn axis_2d(&self, action: &str) -> Vec2 {
        self.for_seat(InputSeatId::PRIMARY).axis_2d(action)
    }

    #[must_use]
    pub fn axis_2d_in(&self, context: &ActionContext, action: &str) -> Vec2 {
        self.for_seat(InputSeatId::PRIMARY)
            .axis_2d_in(context, action)
    }

    #[must_use]
    pub fn axis_2d_with_deadzone(&self, action: &str, dead_zone: RadialDeadZone) -> Vec2 {
        self.for_seat(InputSeatId::PRIMARY)
            .axis_2d_with_deadzone(action, dead_zone)
    }

    #[must_use]
    pub fn just_pressed(&self, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY).just_pressed(action)
    }

    #[must_use]
    pub fn just_pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY)
            .just_pressed_in(context, action)
    }

    #[must_use]
    pub fn just_released(&self, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY).just_released(action)
    }

    /// The furthest hold progress, from zero to one, for this action's primary-seat bindings.
    #[must_use]
    pub fn trigger_progress(&self, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY).trigger_progress(action)
    }

    #[must_use]
    pub fn trigger_progress_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY)
            .trigger_progress_in(context, action)
    }

    #[must_use]
    pub const fn for_seat(&self, seat: InputSeatId) -> ActionSeat<'_> {
        ActionSeat { state: self, seat }
    }

    #[must_use]
    pub fn edges(&self) -> &[ActionEdge] {
        &self.edges.frame
    }

    pub(crate) fn clear_edges(&mut self) {
        self.edges.frame.clear();
    }
}

/// Reads actions for a selected seat. Unqualified names use its `gameplay` context.
#[derive(Debug, Clone, Copy)]
pub struct ActionSeat<'a> {
    state: &'a ActionState,
    seat: InputSeatId,
}

impl ActionSeat<'_> {
    #[must_use]
    pub fn button(&self, action: &str) -> bool {
        self.pressed(action)
    }

    #[must_use]
    pub fn pressed(&self, action: &str) -> bool {
        self.is_pressed(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.is_pressed(context.as_str(), action)
    }

    #[must_use]
    pub fn axis(&self, action: &str) -> f32 {
        self.scalar(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn axis_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.scalar(context.as_str(), action)
    }

    /// Reads a native 2D value with independent `<action>.x` and `<action>.y` scalar fallback.
    #[must_use]
    pub fn axis_2d(&self, action: &str) -> Vec2 {
        self.vector(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn axis_2d_in(&self, context: &ActionContext, action: &str) -> Vec2 {
        self.vector(context.as_str(), action)
    }

    #[must_use]
    pub fn axis_2d_with_deadzone(&self, action: &str, dead_zone: RadialDeadZone) -> Vec2 {
        dead_zone.apply(self.axis_2d(action))
    }

    /// Reports a gameplay action starting in the current frame.
    #[must_use]
    pub fn just_pressed(&self, action: &str) -> bool {
        self.has_edge(ActionContext::GAMEPLAY_NAME, action, ActionPhase::Started)
    }

    #[must_use]
    pub fn just_pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.has_edge(context.as_str(), action, ActionPhase::Started)
    }

    /// Reports a gameplay action ending in the current frame.
    #[must_use]
    pub fn just_released(&self, action: &str) -> bool {
        self.has_edge(ActionContext::GAMEPLAY_NAME, action, ActionPhase::Released)
    }

    #[must_use]
    pub fn trigger_progress(&self, action: &str) -> f32 {
        self.progress(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn trigger_progress_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.progress(context.as_str(), action)
    }

    #[must_use]
    pub fn value(&self, action: &ActionId, context: &ActionContext) -> Option<ActionValue> {
        self.held(context.as_str(), action.as_str())
            .filter(|held| held.visible)
            .map(|held| held.value)
    }

    pub fn edges(&self) -> impl Iterator<Item = &ActionEdge> + '_ {
        self.state
            .edges()
            .iter()
            .filter(|edge| edge.seat == self.seat)
    }

    fn has_edge(&self, context: &str, action: &str, phase: ActionPhase) -> bool {
        self.edges().any(|edge| {
            edge.phase == phase
                && edge.action.as_str() == action
                && edge.context.as_str() == context
        })
    }

    fn is_pressed(&self, context: &str, action: &str) -> bool {
        self.held(context, action)
            .is_some_and(|held| held.value == ActionValue::pressed())
    }

    fn scalar(&self, context: &str, action: &str) -> f32 {
        match self.held(context, action).map(|held| held.value) {
            Some(ActionValue::Axis(value)) => value.get(),
            _ => 0.0,
        }
    }

    fn vector(&self, context: &str, action: &str) -> Vec2 {
        if let Some(ActionValue::Axis2d(value)) = self.held(context, action).map(|held| held.value)
        {
            return value;
        }
        let mut axes = Vec2::ZERO;
        for (name, held) in self.context_actions(context) {
            let ActionValue::Axis(value) = held.value else {
                continue;
            };
            match name.strip_prefix(action) {
                Some(".x") => axes.x = value.get(),
                Some(".y") => axes.y = value.get(),
                _ => {}
            }
        }
        axes
    }

    fn progress(&self, context: &str, action: &str) -> f32 {
        self.held(context, action).map_or(0.0, |held| held.progress)
    }

    fn held(&self, context: &str, action: &str) -> Option<&HeldAction> {
        self.state.held.iter().find_map(|(key, held)| {
            (key.seat == self.seat
                && key.context.as_str() == context
                && key.action.as_str() == action)
                .then_some(held)
        })
    }

    fn context_actions<'a>(
        &'a self,
        context: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a HeldAction)> + 'a {
        self.state.held.iter().filter_map(move |(key, held)| {
            (key.seat == self.seat && key.context.as_str() == context)
                .then_some((key.action.as_str(), held))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ActionKey {
    seat: InputSeatId,
    context: ActionContext,
    action: ActionId,
}

#[cfg(feature = "replay")]
type RelativeSources<'a> = Vec<(&'a ActionBinding, Vec2)>;

#[cfg(feature = "replay")]
#[derive(Default)]
struct RelativeTotals<'a>(BTreeMap<(&'a ActionKey, Control), RelativeSources<'a>>);

#[cfg(feature = "replay")]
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

#[derive(Debug)]
struct HeldAction {
    value: ActionValue,
    visible: bool,
    progress: f32,
    map: Weak<()>,
    context: Weak<()>,
    contributions: BTreeMap<Control, Contribution>,
    #[cfg(feature = "replay")]
    continuous: ActionTotals,
}

impl HeldAction {
    fn new(value: ActionValue, map: Weak<()>, context: Weak<()>) -> Self {
        Self {
            value,
            visible: false,
            progress: 0.0,
            map,
            context,
            contributions: BTreeMap::new(),
            #[cfg(feature = "replay")]
            continuous: ActionTotals::default(),
        }
    }

    fn matches_map(&self, key: &ActionKey, map: &ActionMap) -> bool {
        matches_token(&self.map, &map.revision)
            && map
                .context_token(&key.context)
                .is_some_and(|context| matches_token(&self.context, context))
    }

    fn publish(&mut self, edges: &mut ActionEdges, key: &ActionKey, binding: Option<InputBinding>) {
        let kind = self.value.kind();
        let mut totals = ActionTotals::default();
        for contribution in self.contributions.values() {
            totals.add(contribution.value, contribution.progress);
        }
        let next = totals.value(kind);
        record(&mut edges.frame, key, self.value, next, binding);
        self.value = next;
        self.visible = totals.is_visible();
        self.progress = totals.progress;

        #[cfg(feature = "replay")]
        {
            let continuous = self.continuous_totals();
            if let Some(pending) = &mut edges.pending {
                pending.record(key, kind, self.continuous, continuous, binding);
            }
            self.continuous = continuous;
        }
    }

    #[cfg(feature = "replay")]
    fn continuous_totals(&self) -> ActionTotals {
        let mut totals = ActionTotals::default();
        for (control, contribution) in &self.contributions {
            if !control.binding.is_relative() && !contribution.pulse {
                totals.add(contribution.value, contribution.progress);
            }
        }
        totals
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

    #[cfg(feature = "replay")]
    fn replace(&mut self, prior: ActionValue, next: ActionValue) {
        self.active = self.active + usize::from(next.is_active()) - usize::from(prior.is_active());
        let prior = Self::axes(prior).to_array();
        let next = Self::axes(next).to_array();
        for (sum, (prior, next)) in self.sum.iter_mut().zip(prior.into_iter().zip(next)) {
            *sum += f64::from(next) - f64::from(prior);
        }
    }

    #[cfg(feature = "replay")]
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
            ActionValueKind::Axis2d => ActionValue::Axis2d(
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
    timing: TriggerTiming,
    progress: f32,
    last_frame: u64,
    #[cfg(feature = "replay")]
    pulse: bool,
}

impl Contribution {
    fn new(slot: usize, neutral: ActionValue) -> Self {
        Self {
            slot,
            input: neutral,
            value: neutral,
            vector: Vec2::ZERO,
            timing: TriggerTiming::default(),
            progress: 0.0,
            last_frame: 0,
            #[cfg(feature = "replay")]
            pulse: false,
        }
    }

    fn set_input(
        &mut self,
        trigger: &ActionTrigger,
        clock: &RealTime,
        input: ActionValue,
        chord_held: bool,
    ) {
        #[cfg(feature = "replay")]
        {
            self.pulse = matches!(
                trigger,
                ActionTrigger::Tap { .. } | ActionTrigger::DoubleTap { .. }
            );
        }
        self.value = match trigger {
            ActionTrigger::Down => input,
            ActionTrigger::Chord { .. } => {
                if chord_held {
                    input
                } else {
                    ActionValue::neutral(input.kind())
                }
            }
            _ => self
                .timing
                .sample(trigger, clock.elapsed, self.input, input),
        };
        self.progress = self.timing.progress(trigger, clock.elapsed);
        self.input = input;
        self.last_frame = clock.frame;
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

fn matches_token(weak: &Weak<()>, live: &Arc<()>) -> bool {
    std::ptr::eq(weak.as_ptr(), Arc::as_ptr(live))
}

type PressedControls = BTreeSet<(InputSeatId, Control)>;

fn chord_held(
    pressed: &PressedControls,
    binding: &ActionBinding,
    seat: InputSeatId,
    source: Control,
) -> bool {
    binding.trigger().modifiers().iter().all(|modifier| {
        pressed.iter().any(|&(owner, control)| {
            (seat, source.window, *modifier) == (owner, control.window, control.binding)
        })
    })
}

fn relative_value(control: Control, binding: &ActionBinding, delta: Vec2) -> ActionValue {
    if delta.is_finite()
        && let Some((value, _)) =
            CalibratedSample::Relative(delta).value(control, binding, Vec2::ZERO)
    {
        return value;
    }
    ActionValue::neutral(binding.value_kind())
}

impl CalibratedSample {
    fn value(
        &self,
        control: Control,
        binding: &ActionBinding,
        vector: Vec2,
    ) -> Option<(ActionValue, Vec2)> {
        if let ActionTransform::Axis2d { y, dead_zone } = *binding.base_transform() {
            let vector = match *self {
                Self::Axis(value, companion) => {
                    let primary = control.binding == binding.input;
                    let other_input = if primary { y } else { binding.input };
                    let previous = if primary { vector.y } else { vector.x };
                    let other = match companion.filter(|axis| axis.input == other_input) {
                        Some(axis) if axis.secondary => return None,
                        Some(axis) => axis.value.get(),
                        None => previous,
                    };
                    if primary {
                        Vec2::new(value.get(), other)
                    } else {
                        Vec2::new(other, value.get())
                    }
                }
                Self::Relative(delta) if control.binding == binding.input => Vec2::new(
                    binding.input.relative_component(delta)?,
                    y.relative_component(delta)?,
                ),
                _ => return None,
            };
            // Relative pairs receive both components in this sample. Only gamepad pairs need a
            // cache for the next single-component update.
            let retained = if matches!(self, Self::Relative(_)) {
                Vec2::ZERO
            } else {
                vector
            };
            return Some((ActionValue::Axis2d(dead_zone.apply(vector)), retained));
        }
        let value = match *self {
            Self::Button(phase) => binding.value_for_button(phase)?,
            Self::Axis(value, _) => binding.value_for_axis(value)?,
            Self::Relative(delta) => {
                let value = control.binding.relative_component(delta)?;
                binding.value_for_axis(AxisValue::new(value.clamp(-1.0, 1.0)).ok()?)?
            }
        };
        Some((value, Vec2::ZERO))
    }
}

impl ActionState {
    fn publish_relative(
        &mut self,
        map: &ActionMap,
        seat: InputSeatId,
        control: Control,
        slot: usize,
        delta: Vec2,
        clock: &RealTime,
    ) {
        let binding = &map.bindings()[slot];
        let value = relative_value(control, binding, delta);
        if !value.is_active() {
            return;
        }
        let Some(context) = map.binding_context_token(slot) else {
            return;
        };
        let key = ActionKey {
            seat,
            context: binding.context.clone(),
            action: binding.action.clone(),
        };
        let held = self.held.entry(key.clone()).or_insert_with(|| {
            HeldAction::new(
                ActionValue::neutral(value.kind()),
                Arc::downgrade(&map.revision),
                Arc::downgrade(context),
            )
        });
        let contribution = held
            .contributions
            .entry(control)
            .or_insert_with(|| Contribution::new(slot, ActionValue::neutral(value.kind())));
        contribution.set_input(binding.trigger(), clock, value, true);
        held.publish(&mut self.edges, &key, Some(control.binding));
    }

    fn advance(&mut self, maps: &ActionMaps, now: Duration) {
        self.held.retain(|key, held| {
            let Some(map) = maps.get(key.seat).filter(|map| held.matches_map(key, map)) else {
                let neutral = ActionValue::neutral(held.value.kind());
                record(&mut self.edges.frame, key, held.value, neutral, None);
                #[cfg(feature = "replay")]
                if let Some(pending) = &mut self.edges.pending {
                    pending.record(
                        key,
                        neutral.kind(),
                        held.continuous,
                        ActionTotals::default(),
                        None,
                    );
                }
                return false;
            };
            held.contributions.retain(|_, contribution| {
                if let Some(binding) = map.binding_at(contribution.slot) {
                    contribution.advance(binding.trigger(), now);
                }
                contribution.is_retained()
            });
            held.publish(&mut self.edges, key, None);
            !held.contributions.is_empty()
        });
    }

    pub(crate) fn release(
        &mut self,
        maps: &ActionMaps,
        matches: impl Fn(InputSeatId, Control) -> bool,
    ) {
        self.pressed_controls
            .retain(|&(seat, control)| !matches(seat, control));
        self.held.retain(|key, held| {
            let map = maps.get(key.seat).filter(|map| held.matches_map(key, map));
            held.contributions.retain(|&control, contribution| {
                if matches(key.seat, control) {
                    return false;
                }
                if let Some(binding) = map.and_then(|map| map.binding_at(contribution.slot))
                    && matches!(binding.trigger(), ActionTrigger::Chord { .. })
                    && !control.binding.is_relative()
                {
                    contribution.update_chord(chord_held(
                        &self.pressed_controls,
                        binding,
                        key.seat,
                        control,
                    ));
                }
                true
            });
            held.publish(&mut self.edges, key, None);
            !held.contributions.is_empty()
        });
    }

    fn apply(
        &mut self,
        maps: &ActionMaps,
        seat: InputSeatId,
        control: Control,
        sample: CalibratedSample,
        consumed: bool,
        clock: &RealTime,
    ) {
        match sample {
            CalibratedSample::Button(ButtonTransitionPhase::Pressed) if !consumed => {
                self.pressed_controls.insert((seat, control));
            }
            CalibratedSample::Button(ButtonTransitionPhase::Released) => {
                self.pressed_controls.remove(&(seat, control));
            }
            _ => {}
        }
        let Some(map) = maps.get(seat) else { return };
        for slot in map.definition().affected_by_input(control.binding) {
            let Some(context) = map.binding_context_token(slot) else {
                continue;
            };
            let binding = &map.bindings()[slot];
            let key = ActionKey {
                seat,
                context: binding.context.clone(),
                action: binding.action.clone(),
            };
            if binding.trigger().modifiers().contains(&control.binding) {
                if !binding.input.is_relative()
                    && let Some(held) = self.held.get_mut(&key)
                {
                    // Modifiers can change after the primary input is held, including across devices.
                    for (&source, contribution) in &mut held.contributions {
                        if contribution.slot == slot && source.window == control.window {
                            contribution.update_chord(chord_held(
                                &self.pressed_controls,
                                binding,
                                seat,
                                source,
                            ));
                        }
                    }
                    held.publish(&mut self.edges, &key, Some(control.binding));
                }
                continue;
            }

            let source = Control {
                binding: binding.input,
                ..control
            };
            let vector = self
                .held
                .get(&key)
                .and_then(|held| held.contributions.get(&source))
                .map_or(Vec2::ZERO, |contribution| contribution.vector);
            let Some((value, vector)) = sample.value(control, binding, vector) else {
                continue;
            };
            if consumed {
                let clear_axis_component = matches!(
                    binding.base_transform(),
                    ActionTransform::Axis2d { .. }
                ) && matches!(sample, CalibratedSample::Axis(value, _) if value == AxisValue::ZERO);
                if !clear_axis_component && (value.is_active() || vector != Vec2::ZERO) {
                    continue;
                }
            }
            let neutral = ActionValue::neutral(binding.value_kind());
            let held = if value.is_active() || vector != Vec2::ZERO {
                self.held.entry(key.clone()).or_insert_with(|| {
                    HeldAction::new(
                        neutral,
                        Arc::downgrade(&map.revision),
                        Arc::downgrade(context),
                    )
                })
            } else if let Some(held) = self.held.get_mut(&key) {
                held
            } else {
                continue;
            };
            let contribution = held
                .contributions
                .entry(source)
                .or_insert_with(|| Contribution::new(slot, neutral));
            contribution.vector = vector;
            if consumed && !value.is_active() {
                // A routed release clears gameplay state without activating a tap.
                contribution.timing = TriggerTiming::default();
            }
            contribution.set_input(
                binding.trigger(),
                clock,
                value,
                chord_held(&self.pressed_controls, binding, seat, source),
            );
            #[cfg(feature = "replay")]
            if contribution.pulse
                && contribution.value.is_active()
                && let Some(pending) = &mut self.edges.pending
            {
                pending.push(PendingEvent::Pulse {
                    key: key.clone(),
                    value: contribution.value,
                    binding: source.binding,
                });
            }
            if !contribution.is_retained() {
                held.contributions.remove(&source);
            }
            held.publish(&mut self.edges, &key, Some(control.binding));
            if held.contributions.is_empty() {
                self.held.remove(&key);
            }
        }
    }

    fn expire_relative(&mut self, frame: u64) {
        self.held.retain(|key, held| {
            let count = held.contributions.len();
            held.contributions.retain(|control, contribution| {
                !control.binding.is_relative() || contribution.last_frame == frame
            });
            if held.contributions.len() != count {
                held.publish(&mut self.edges, key, None);
            }
            !held.contributions.is_empty()
        });
    }
}

pub(crate) fn resolve_actions(
    mut frame: ResMut<InputFrame>,
    maps: Res<ActionMaps>,
    mut state: ResMut<ActionState>,
    calibrated: Res<CalibratedInput>,
    (clock, virtual_time): (Res<RealTime>, Res<VirtualTime>),
    mut buffer: ResMut<ActionBuffer>,
    #[cfg(feature = "replay")] replay: Option<Res<FixedInputReplay>>,
) {
    if frame.resolved {
        return;
    }
    frame.resolved = true;
    buffer.tick(virtual_time.delta);
    #[cfg(feature = "replay")]
    state.track_fixed_input(replay.is_some_and(|replay| replay.accepts_live_input()));
    state.advance(&maps, clock.elapsed);
    let mut relative = BTreeMap::<(InputSeatId, Control, usize), Vec2>::new();
    for edge in &calibrated.edges {
        #[cfg(feature = "replay")]
        if !matches!(edge, CalibratedEdge::Relative(..))
            && let Some(pending) = &mut state.edges.pending
        {
            pending.relative_tail_open = false;
        }
        match *edge {
            CalibratedEdge::Control {
                seat,
                control,
                sample,
                consumed,
            } => {
                state.apply(&maps, seat, control, sample, consumed, &clock);
            }
            CalibratedEdge::Loss(loss) => {
                state.release(&maps, |seat, control| loss.affects(seat, control));
                relative.retain(|&(seat, control, _), _| !loss.affects(seat, control));
                #[cfg(feature = "replay")]
                if let Some(pending) = &mut state.edges.pending {
                    pending.events.retain(|event| !matches!(event, PendingEvent::Relative { key, control, .. } if loss.affects(key.seat, *control)));
                }
            }
            CalibratedEdge::Relative(seat, control, delta) => {
                let state = &mut *state;
                let Some(map) = maps.get(seat) else {
                    continue;
                };
                for slot in map.binding_indices_for_input(control.binding) {
                    if map.binding_context_token(slot).is_none() {
                        continue;
                    }
                    let binding = &map.bindings()[slot];
                    if delta == Vec2::ZERO
                        || !chord_held(&state.pressed_controls, binding, seat, control)
                    {
                        continue;
                    }
                    *relative.entry((seat, control, slot)).or_default() += delta;
                    #[cfg(feature = "replay")]
                    if let Some(pending) = &mut state.edges.pending {
                        pending.relative(
                            ActionKey {
                                seat,
                                context: binding.context.clone(),
                                action: binding.action.clone(),
                            },
                            control,
                            binding,
                            delta,
                        );
                    }
                }
            }
        }
    }
    for ((seat, control, slot), delta) in relative {
        if let Some(map) = maps.get(seat) {
            state.publish_relative(map, seat, control, slot, delta, &clock);
        }
    }
    state.expire_relative(clock.frame);
}
