//! Ordered touch arbitration in logical window coordinates.
use crate::{
    ActionContext, ActionId, ActionMaps, ActionState, ActionValue, ActionValueKind,
    InputConsumptionOwner, InputEdge, InputEdgeKind, InputFrame, InputSeatId, InputWindowId,
    RadialDeadZone, TouchPhase, axis::Motion, control::ControlLoss,
};
use nara_core::Vec2;
use nara_ecs::{Res, ResMut, Resource};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VirtualControlId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TouchKey {
    pub window: InputWindowId,
    pub seat: InputSeatId,
    pub id: u64,
}
impl TouchKey {
    pub fn from_edge(edge: &InputEdge) -> Option<Self> {
        if let InputEdgeKind::Touch { id, .. } = edge.kind {
            Some(Self {
                window: edge.window,
                seat: edge.seat,
                id,
            })
        } else {
            None
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiRouteToken(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GestureOwnerId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchOwner {
    ScreenUi(UiRouteToken),
    VirtualControl(VirtualControlId),
    WorldUi(UiRouteToken),
    GameplayGesture(GestureOwnerId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickAnchorMode {
    Fixed,
    Floating,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchRegion {
    pub min: Vec2,
    pub max: Vec2,
}
impl TouchRegion {
    fn valid(self) -> bool {
        self.min.is_finite() && self.max.is_finite() && self.min.cmplt(self.max).all()
    }
    fn contains(self, p: Vec2) -> bool {
        p.cmpge(self.min).all() && p.cmplt(self.max).all()
    }
}
#[derive(Clone, Copy, Debug)]
pub struct VirtualStick {
    pub mode: StickAnchorMode,
    pub radius: f32,
    pub deadzone: f32,
}
impl VirtualStick {
    pub fn sample(self, position: Vec2, anchor: Vec2) -> Result<Vec2, VirtualControlError> {
        if !self.radius.is_finite() || self.radius <= 0. || !(0.0..1.0).contains(&self.deadzone) {
            return Err(VirtualControlError::InvalidStick);
        }
        if !position.is_finite() || !anchor.is_finite() {
            return Err(VirtualControlError::InvalidGeometry);
        }
        let delta = Motion::between(position, anchor);
        let radius = f64::from(self.radius);
        let zone = RadialDeadZone {
            inner: self.deadzone,
            ..RadialDeadZone::NONE
        };
        Ok(zone.apply_f64(delta.x / radius, delta.y / radius))
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct VirtualButton {
    pub cancel_on_exit: bool,
}
#[derive(Clone, Copy, Debug)]
pub struct TouchLookRegion {
    pub sensitivity: Vec2,
}
#[derive(Clone, Copy, Debug)]
pub enum VirtualControlKind {
    Stick(VirtualStick),
    Button(VirtualButton),
    Look(TouchLookRegion),
}
#[derive(Clone, Debug)]
pub struct VirtualControl {
    pub id: VirtualControlId,
    pub action: ActionId,
    pub context: ActionContext,
    pub region: TouchRegion,
    pub kind: VirtualControlKind,
}
#[derive(Clone, Debug)]
pub struct VirtualControlLayout {
    pub window: InputWindowId,
    pub seat: InputSeatId,
    pub geometry_revision: u64,
    pub usable: TouchRegion,
    /// Back to front. A control holds at most one pointer.
    pub controls: Vec<VirtualControl>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualControlError {
    InvalidGeometry,
    InvalidStick,
    DuplicateId,
    ActionMismatch,
    StaleGeometry,
}
impl std::fmt::Display for VirtualControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid virtual control: {self:?}")
    }
}
impl std::error::Error for VirtualControlError {}
impl VirtualControl {
    fn matches(&self, maps: &ActionMaps, seat: InputSeatId) -> bool {
        let kind = match self.kind {
            VirtualControlKind::Button(_) => ActionValueKind::Button,
            _ => ActionValueKind::Axis2d,
        };
        maps.get(seat)
            .and_then(|m| m.definition().value_kind(&self.action, &self.context))
            == Some(kind)
    }
}
#[derive(Debug, Clone)]
pub(crate) struct VirtualSample {
    generation: u64,
    pub control: VirtualControlId,
    pub touch: TouchKey,
    pub action: ActionId,
    pub context: ActionContext,
    pub value: VirtualValue,
    pub cancelled: bool,
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum VirtualValue {
    Held(ActionValue),
    Look(Motion),
}
#[derive(Clone, Copy, Debug)]
struct Contact {
    owner: TouchOwner,
    anchor: Vec2,
    last: Vec2,
    sequence: u64,
}
#[derive(Default, Resource, Debug)]
pub struct VirtualControls {
    generations: BTreeMap<(InputWindowId, InputSeatId), u64>,
    layouts: BTreeMap<(InputWindowId, InputSeatId), VirtualControlLayout>,
    contacts: BTreeMap<TouchKey, Contact>,
    revisions: BTreeMap<InputWindowId, u64>,
}
impl VirtualControls {
    /// The layout installed for a particular window and seat, if still live.
    pub fn layout(
        &self,
        window: InputWindowId,
        seat: InputSeatId,
    ) -> Option<&VirtualControlLayout> {
        self.layouts.get(&(window, seat))
    }
    pub fn install(
        &mut self,
        layout: VirtualControlLayout,
        maps: &ActionMaps,
        actions: &mut ActionState,
    ) -> Result<(), VirtualControlError> {
        if self
            .revisions
            .get(&layout.window)
            .is_some_and(|r| *r > layout.geometry_revision)
        {
            return Err(VirtualControlError::StaleGeometry);
        }
        if !layout.usable.valid() {
            return Err(VirtualControlError::InvalidGeometry);
        }
        let mut ids = BTreeSet::new();
        for c in &layout.controls {
            if !ids.insert(c.id) {
                return Err(VirtualControlError::DuplicateId);
            }
            if !c.region.valid() {
                return Err(VirtualControlError::InvalidGeometry);
            }
            match c.kind {
                VirtualControlKind::Stick(stick) => {
                    stick.sample(Vec2::ZERO, Vec2::ZERO)?;
                }
                VirtualControlKind::Look(look) if !look.sensitivity.is_finite() => {
                    return Err(VirtualControlError::InvalidGeometry);
                }
                _ => {}
            }
            if !c.matches(maps, layout.seat) {
                return Err(VirtualControlError::ActionMismatch);
            }
        }
        let key = (layout.window, layout.seat);
        self.cancel(actions, |touch, _| (touch.window, touch.seat) == key);
        self.generations
            .insert(key, crate::state::next_revision().0);
        self.layouts.insert(key, layout);
        Ok(())
    }
    pub(crate) fn current(&self, sample: &VirtualSample) -> bool {
        let key = (sample.touch.window, sample.touch.seat);
        self.generations.get(&key) == Some(&sample.generation)
            && self
                .layouts
                .get(&key)
                .is_some_and(|l| l.controls.iter().any(|c| c.id == sample.control))
    }
    pub fn remove(
        &mut self,
        window: InputWindowId,
        seat: InputSeatId,
        id: VirtualControlId,
        actions: &mut ActionState,
    ) {
        if let Some(layout) = self.layouts.get_mut(&(window, seat)) {
            layout.controls.retain(|c| c.id != id);
        }
        self.cancel(actions, |key, c| {
            key.window == window && key.seat == seat && c == id
        });
    }
    fn cancel(
        &mut self,
        actions: &mut ActionState,
        matches: impl Fn(TouchKey, VirtualControlId) -> bool,
    ) {
        self.contacts
            .retain(|&k, c| !matches!(c.owner,TouchOwner::VirtualControl(id) if matches(k,id)));
        actions.cancel_virtual(matches);
    }
    pub fn cancel_seat(&mut self, seat: InputSeatId, actions: &mut ActionState) {
        for ((_, owner), generation) in &mut self.generations {
            if *owner == seat {
                *generation = crate::state::next_revision().0;
            }
        }
        self.cancel(actions, |key, _| key.seat == seat);
    }
    /// Drop contacts whose UI capture was revoked. A continuation cannot acquire a new owner.
    pub fn retain_ui_contacts(
        &mut self,
        window: InputWindowId,
        seat: InputSeatId,
        mut admitted: impl FnMut(UiRouteToken) -> bool,
    ) {
        self.contacts.retain(|key, contact| {
            (key.window, key.seat) != (window, seat)
                || match contact.owner {
                    TouchOwner::ScreenUi(token) | TouchOwner::WorldUi(token) => admitted(token),
                    _ => true,
                }
        });
    }
    pub(crate) fn contact_count(&self, window: InputWindowId, seat: InputSeatId) -> u32 {
        let count = self
            .contacts
            .keys()
            .filter(|key| key.window == window && key.seat == seat)
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }
    pub fn owner(&self, key: TouchKey) -> Option<TouchOwner> {
        self.contacts.get(&key).map(|c| c.owner)
    }
    pub fn reconcile(&mut self, maps: &ActionMaps) {
        self.contacts.retain(|key, c| {
            !matches!(c.owner, TouchOwner::VirtualControl(_))
                || valid_sequence(maps, key.seat, c.sequence)
        });
    }
    /// Called once per edge, after capture and screen dispatch, before world dispatch.
    /// Returns true when world dispatch should be attempted.
    pub fn after_screen(
        &mut self,
        frame: &mut InputFrame,
        index: usize,
        maps: &ActionMaps,
        screen: Option<UiRouteToken>,
    ) -> bool {
        let edge = &frame.edges()[index];
        if let Some(loss) = ControlLoss::from_edge(edge) {
            self.contacts.retain(|k, _| !lost(loss, *k));
            match edge.kind {
                InputEdgeKind::Window(crate::InputWindowEvent::ViewportMetricsChanged {
                    geometry_revision,
                    ..
                }) => {
                    // A host can install the final layout before we process a batch of resizes.
                    self.revisions.insert(edge.window, geometry_revision);
                    self.layouts.retain(|(w, _), l| {
                        *w != edge.window || l.geometry_revision >= geometry_revision
                    });
                }
                InputEdgeKind::Window(crate::InputWindowEvent::SurfaceRetired) => {
                    self.revisions.remove(&edge.window);
                    self.layouts.retain(|(w, _), _| *w != edge.window);
                }
                _ => {}
            }
            self.generations.retain(|k, _| self.layouts.contains_key(k));
            return true;
        }
        let Some(key) = TouchKey::from_edge(edge) else {
            return true;
        };
        let InputEdgeKind::Touch {
            phase, position, ..
        } = edge.kind
        else {
            unreachable!()
        };
        let start = phase == TouchPhase::Started;
        let end = matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled);
        let sequence = frame.event_id(index).unwrap_or_default();
        let layout = self.layouts.get(&(key.window, key.seat)).filter(|layout| {
            self.revisions
                .get(&key.window)
                .is_none_or(|r| *r == layout.geometry_revision)
        });
        if start {
            if self.contacts.contains_key(&key) || !position.is_finite() {
                frame.consume(index);
                return false;
            }
            let owner = if let Some(token) = screen {
                TouchOwner::ScreenUi(token)
            } else if frame.is_consumed(index) {
                return false;
            } else {
                let hit = layout.and_then(|layout| {
                    layout.controls.iter().rev().find(|c| {
                        c.region.contains(position)
                            && valid_sequence(maps, key.seat, sequence)
                            && c.matches(maps, key.seat)
                            && maps.effective_token(key.seat, &c.context).is_some()
                            && !self.contacts.iter().any(|(other, contact)| {
                                other.window == key.window
                                    && other.seat == key.seat
                                    && contact.owner == TouchOwner::VirtualControl(c.id)
                            })
                    })
                });
                let Some(hit) = hit else { return true };
                TouchOwner::VirtualControl(hit.id)
            };
            let anchor = layout.map_or(position, |l| position.clamp(l.usable.min, l.usable.max));
            self.contacts.insert(
                key,
                Contact {
                    owner,
                    anchor,
                    last: position,
                    sequence,
                },
            );
        }
        let Some(contact) = self.contacts.get_mut(&key) else {
            frame.consume(index);
            return false;
        };
        let owner = contact.owner;
        let mut release = end;
        match owner {
            TouchOwner::ScreenUi(_) => {
                frame.consume_by(index, InputConsumptionOwner::Ui);
            }
            TouchOwner::WorldUi(_) => return true,
            TouchOwner::GameplayGesture(_) => {}
            TouchOwner::VirtualControl(id) => {
                let captured = frame.is_consumed(index);
                frame.consume_by(index, InputConsumptionOwner::VirtualControls);
                let Some(c) = layout.and_then(|l| l.controls.iter().find(|c| c.id == id)) else {
                    self.contacts.remove(&key);
                    return false;
                };
                let cancelled = captured || phase == TouchPhase::Cancelled || !position.is_finite();
                release |= cancelled;
                let value = match c.kind {
                    VirtualControlKind::Stick(s) => {
                        let anchor = match s.mode {
                            StickAnchorMode::Fixed => c.region.min * 0.5 + c.region.max * 0.5,
                            StickAnchorMode::Floating => contact.anchor,
                        };
                        VirtualValue::Held(ActionValue::axis2d(if release {
                            Vec2::ZERO
                        } else {
                            s.sample(position, anchor).unwrap_or_default()
                        }))
                    }
                    VirtualControlKind::Button(b) => {
                        release |= b.cancel_on_exit && !c.region.contains(position);
                        VirtualValue::Held(ActionValue::Button(!release))
                    }
                    VirtualControlKind::Look(l) => VirtualValue::Look(if cancelled {
                        Motion::ZERO
                    } else {
                        Motion::between(position, contact.last)
                            .scaled(l.sensitivity.to_array().map(f64::from))
                    }),
                };
                contact.last = position;
                frame.virtual_samples.insert(
                    index,
                    VirtualSample {
                        generation: self.generations[&(key.window, key.seat)],
                        touch: key,
                        control: id,
                        action: c.action.clone(),
                        context: c.context.clone(),
                        value,
                        cancelled,
                    },
                );
            }
        }
        frame.touch_owners.insert(index, owner);
        if release {
            self.contacts.remove(&key);
        }
        false
    }
    pub fn after_world(
        &mut self,
        frame: &mut InputFrame,
        index: usize,
        world: Option<UiRouteToken>,
    ) {
        let edge = &frame.edges()[index];
        let Some(key) = TouchKey::from_edge(edge) else {
            return;
        };
        let InputEdgeKind::Touch {
            phase, position, ..
        } = edge.kind
        else {
            return;
        };
        if phase == TouchPhase::Started {
            let owner = world.map_or(
                TouchOwner::GameplayGesture(GestureOwnerId(key.id)),
                TouchOwner::WorldUi,
            );
            self.contacts.insert(
                key,
                Contact {
                    owner,
                    anchor: position,
                    last: position,
                    sequence: frame.event_id(index).unwrap_or_default(),
                },
            );
        }
        if let Some(owner) = self.owner(key) {
            frame.touch_owners.insert(index, owner);
            if matches!(owner, TouchOwner::WorldUi(_)) {
                frame.consume_by(index, InputConsumptionOwner::WorldUi);
            }
        }
        if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.contacts.remove(&key);
        }
    }
}
pub(crate) fn valid_sequence(maps: &ActionMaps, seat: InputSeatId, sequence: u64) -> bool {
    maps.barriers
        .get(&seat)
        .is_none_or(|b| b.sequence < sequence)
        && maps.get(seat).is_some_and(|m| m.generation.0 <= sequence)
}
pub(crate) fn lost(loss: ControlLoss, key: TouchKey) -> bool {
    match loss {
        ControlLoss::Application => true,
        ControlLoss::Window(w) | ControlLoss::WindowPointers(w) => w == key.window,
        ControlLoss::Device(..) => false,
    }
}

pub(crate) fn route(
    mut controls: ResMut<VirtualControls>,
    mut frame: ResMut<InputFrame>,
    maps: Res<ActionMaps>,
) {
    controls.reconcile(&maps);
    if frame.deferred_touch {
        return;
    }
    for index in 0..frame.edges().len() {
        if controls.after_screen(&mut frame, index, &maps, None) {
            controls.after_world(&mut frame, index, None);
        }
    }
}
