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
    InputBinding, InputFrame, InputSeatId, MouseAxis, PointerState, RadialDeadZone,
    control::{Control, ControlLoss, Device, Sample},
    relative::RelativeInput,
    trigger::TriggerTiming,
};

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

/// Held actions and ordered changes. Held values are stable across every fixed tick in a frame.
/// Frame edges remain visible through `FixedUpdate` and are cleared at frame cleanup.
#[derive(Debug, Default, Resource)]
pub struct ActionState {
    held: BTreeMap<ActionKey, HeldAction>,
    edges: Vec<ActionEdge>,
    pressed_controls: BTreeSet<(InputSeatId, Control)>,
}

impl ActionState {
    #[cfg(feature = "replay")]
    pub(crate) fn recorded(&self, include_edges: bool) -> crate::replay::RecordedActions {
        crate::replay::RecordedActions {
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
            edges: if include_edges {
                self.edges.clone()
            } else {
                Vec::new()
            },
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn load_recorded(&mut self, actions: &crate::replay::RecordedActions) {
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
        self.edges.clone_from(&actions.edges);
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
        &self.edges
    }

    pub(crate) fn clear_edges(&mut self) {
        self.edges.clear();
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
            .edges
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

#[derive(Debug)]
struct HeldAction {
    value: ActionValue,
    visible: bool,
    progress: f32,
    map: Weak<()>,
    context: Weak<()>,
    contributions: BTreeMap<Control, Contribution>,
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
        }
    }

    fn matches_map(&self, key: &ActionKey, map: &ActionMap) -> bool {
        matches_token(&self.map, &map.revision)
            && map
                .context_token(&key.context)
                .is_some_and(|context| matches_token(&self.context, context))
    }

    fn publish(
        &mut self,
        edges: &mut Vec<ActionEdge>,
        key: &ActionKey,
        binding: Option<InputBinding>,
    ) {
        self.visible = false;
        self.progress = 0.0;
        let mut sum = Vec2::ZERO;
        for contribution in self.contributions.values() {
            self.progress = self.progress.max(contribution.progress);
            self.visible |= contribution.value.is_active();
            match contribution.value {
                ActionValue::Button(_) => {}
                ActionValue::Axis(value) => sum.x += value.get(),
                ActionValue::Axis2d(value) => sum += value,
            }
        }
        let next = match self.value.kind() {
            ActionValueKind::Button => ActionValue::Button(self.visible),
            ActionValueKind::Axis => {
                ActionValue::Axis(AxisValue::new(sum.x.clamp(-1.0, 1.0)).unwrap_or_default())
            }
            ActionValueKind::Axis2d => ActionValue::Axis2d(sum.clamp_length_max(1.0)),
        };
        record(edges, key, self.value, next, binding);
        self.value = next;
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
        }
    }

    fn set_input(
        &mut self,
        trigger: &ActionTrigger,
        clock: &RealTime,
        input: ActionValue,
        chord_held: bool,
    ) {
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
    let phase = match (before.is_active(), value.is_active()) {
        (false, true) => ActionPhase::Started,
        (true, false) => ActionPhase::Released,
        (true, true) if before != value => ActionPhase::Changed,
        _ => return,
    };
    edges.push(ActionEdge {
        seat: key.seat,
        action: key.action.clone(),
        context: key.context.clone(),
        phase,
        value,
        binding,
    });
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

enum ActionSample {
    Physical(Sample),
    Relative(Vec2),
}

impl ActionSample {
    fn value(
        &self,
        control: Control,
        binding: &ActionBinding,
        vector: Vec2,
    ) -> Option<(ActionValue, Vec2)> {
        if let ActionTransform::Axis2d { y, dead_zone } = *binding.base_transform() {
            let vector = match *self {
                Self::Physical(Sample::Axis(value)) if control.binding == binding.input => {
                    Vec2::new(value.get(), vector.y)
                }
                Self::Physical(Sample::Axis(value)) => Vec2::new(vector.x, value.get()),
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
            Self::Physical(Sample::Button(phase)) => binding.value_for_button(phase)?,
            Self::Physical(Sample::Axis(value)) => binding.value_for_axis(value)?,
            Self::Relative(delta) => {
                let value = control.binding.relative_component(delta)?;
                binding.value_for_axis(AxisValue::new(value.clamp(-1.0, 1.0)).ok()?)?
            }
        };
        Some((value, Vec2::ZERO))
    }
}

impl ActionState {
    fn advance(&mut self, maps: &ActionMaps, now: Duration) {
        self.held.retain(|key, held| {
            let Some(map) = maps.get(key.seat).filter(|map| held.matches_map(key, map)) else {
                record(
                    &mut self.edges,
                    key,
                    held.value,
                    ActionValue::neutral(held.value.kind()),
                    None,
                );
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
        sample: ActionSample,
        consumed: bool,
        clock: &RealTime,
    ) {
        match sample {
            ActionSample::Physical(Sample::Button(ButtonTransitionPhase::Pressed)) if !consumed => {
                self.pressed_controls.insert((seat, control));
            }
            ActionSample::Physical(Sample::Button(ButtonTransitionPhase::Released)) => {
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
                ) && matches!(sample, ActionSample::Physical(Sample::Axis(value)) if value == AxisValue::ZERO);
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
    pointers: Res<PointerState>,
    clock: Res<RealTime>,
    virtual_time: Res<VirtualTime>,
    mut buffer: ResMut<ActionBuffer>,
) {
    if frame.resolved {
        return;
    }
    frame.resolved = true;
    buffer.tick(virtual_time.delta);
    state.advance(&maps, clock.elapsed);
    let mut relative = RelativeInput::default();
    for (index, edge) in frame.edges().iter().enumerate() {
        if let Some((control, sample)) = Control::sample(edge) {
            state.apply(
                &maps,
                edge.seat,
                control,
                ActionSample::Physical(sample),
                frame.is_consumed(index),
                &clock,
            );
        } else if let Some(loss) = ControlLoss::from_edge(edge) {
            state.release(&maps, |seat, control| loss.affects(seat, control));
            relative.apply_loss(loss);
        } else {
            relative.observe(&frame, index);
        }
    }
    for ((window, seat, pointer), motion, wheel) in relative.samples(&pointers) {
        for (delta, inputs) in [
            (
                motion,
                [
                    InputBinding::MouseMotionAxis(MouseAxis::X),
                    InputBinding::MouseMotionAxis(MouseAxis::Y),
                ],
            ),
            (
                wheel,
                [
                    InputBinding::MouseWheelAxis(MouseAxis::X),
                    InputBinding::MouseWheelAxis(MouseAxis::Y),
                ],
            ),
        ] {
            if delta == Vec2::ZERO || !delta.is_finite() {
                continue;
            }
            for binding in inputs {
                let control = Control {
                    window,
                    device: Device::Pointer(pointer),
                    binding,
                };
                state.apply(
                    &maps,
                    seat,
                    control,
                    ActionSample::Relative(delta),
                    false,
                    &clock,
                );
            }
        }
    }
    state.expire_relative(clock.frame);
}
