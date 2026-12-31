use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::ByteLimit;
use nara_ecs::Resource;

use crate::{
    ActionBinding, ActionContext, ActionMapBindings, ActionMapBuilder, ActionMapDefinition,
    ActionMapError, ActionMapLimitKind, InputBinding, InputSeatId, MAX_ACTION_CONTEXTS,
    PausePolicy,
    definition::{RebindPolicy, check_limit},
};

/// Independently mutable context and mapping state for one seat. It is deliberately not cloneable
/// or serializable; immutable bindings share their actual data owner instead.
pub struct ActionMap {
    bindings: ActionMapBindings,
    pub(crate) routing: std::sync::OnceLock<Box<RoutingIndex>>,
    enabled: Box<[Option<Arc<()>>]>,
    pub(crate) revision: Arc<()>,
    pub(crate) generation: crate::BindingRevision,
    pub(crate) flags_revision: crate::BindingRevision,
    _state_owner: Option<Arc<dyn Any + Send + Sync>>,
}

pub(crate) struct RoutingIndex {
    pub(crate) owner: crate::BindingRevision,
    pub(crate) epoch: crate::BindingRevision,
    pub(crate) slots: Vec<usize>,
    pub(crate) rank: Vec<usize>,
}

/// Maximum independently configured action seats in one World.
pub const MAX_SEAT_ACTION_MAPS: usize = 64;

/// The World's finite owner of independently mutable seat action maps.
///
/// An unconfigured seat has no gameplay mapping. Raw button observations and UI routing remain
/// independent of this policy. The default map occupies [`InputSeatId::PRIMARY`].
#[derive(Debug, Resource)]
pub struct ActionMaps {
    pub(crate) routing_owner: crate::BindingRevision,
    maps: BTreeMap<InputSeatId, ActionMap>,
    pub(crate) input_block: Option<nara_app::SessionPauseMode>,
    stack: InputContextStack,
    pub(crate) navigation: crate::navigation::NavigationBindings,
    pub(crate) barriers: BTreeMap<InputSeatId, InputCancellationBarrier>,
    context_revision: crate::BindingRevision,
    pub(crate) retired_through: crate::BindingRevision,
    seat_revisions: BTreeMap<InputSeatId, crate::BindingRevision>,
}

impl Default for ActionMaps {
    fn default() -> Self {
        Self::new(ActionMap::default())
    }
}

impl ActionMaps {
    /// Installs an owned map for the default seat.
    #[must_use]
    pub fn new(primary: ActionMap) -> Self {
        let routing_owner = next_revision();
        Self {
            routing_owner,
            input_block: None,
            maps: BTreeMap::from([(InputSeatId::PRIMARY, primary)]),
            stack: InputContextStack {
                owner: routing_owner,
                ..Default::default()
            },
            navigation: Default::default(),
            barriers: Default::default(),
            context_revision: Default::default(),
            retired_through: Default::default(),
            seat_revisions: Default::default(),
        }
    }

    #[must_use]
    pub fn get(&self, seat: InputSeatId) -> Option<&ActionMap> {
        self.maps.get(&seat)
    }

    #[must_use]
    pub fn get_mut(&mut self, seat: InputSeatId) -> Option<&mut ActionMap> {
        // A mutable reference permits whole-map swaps. End this owner/seat
        // cache lifetime before the map can escape, just as on a stack edit.
        let map = self.maps.get_mut(&seat)?;
        map.routing.take();
        Some(map)
    }

    #[must_use]
    pub fn primary(&self) -> Option<&ActionMap> {
        self.get(InputSeatId::PRIMARY)
    }

    #[must_use]
    pub fn primary_mut(&mut self) -> Option<&mut ActionMap> {
        self.get_mut(InputSeatId::PRIMARY)
    }

    pub fn set_primary(
        &mut self,
        map: ActionMap,
    ) -> Result<Option<ActionMap>, ActionMapInstallError> {
        self.insert(InputSeatId::PRIMARY, map)
    }

    pub(crate) fn discarding_buffer_on_pause(&self) -> impl Iterator<Item = InputSeatId> + '_ {
        let gameplay = ActionContext::gameplay();
        self.maps.iter().filter_map(move |(&seat, map)| {
            (map.pause_policy(&gameplay) == Some(PausePolicy::Discard)).then_some(seat)
        })
    }

    /// Transfers one map into this owner, returning the previous map when replacing a seat.
    ///
    /// Capacity refusal returns the supplied map without changing either installed state or its
    /// retention ticket. Replacing an existing seat requires no additional map slot.
    pub fn insert(
        &mut self,
        seat: InputSeatId,
        map: ActionMap,
    ) -> Result<Option<ActionMap>, ActionMapInstallError> {
        if self.maps.len() == MAX_SEAT_ACTION_MAPS && !self.maps.contains_key(&seat) {
            return Err(ActionMapInstallError { seat, map });
        }
        // Even reinstalling the same owned map starts a new seat lifetime.
        let mut map = map;
        map.routing.take();
        map.revision = Arc::new(());
        map.generation = next_revision();
        let mut old = self.maps.insert(seat, map);
        if let Some(previous) = &mut old {
            previous.routing.take();
        }
        Ok(old)
    }

    /// Returns the original owned state. The next input resolution releases its active actions.
    pub fn remove(&mut self, seat: InputSeatId) -> Option<ActionMap> {
        let mut removed = self.maps.remove(&seat)?;
        removed.routing.take();
        self.seat_revisions.insert(seat, next_revision());
        self.reclaim_inactive();
        Some(removed)
    }
}

/// A refused seat installation retaining the original supplied map.
#[derive(Debug)]
pub struct ActionMapInstallError {
    seat: InputSeatId,
    map: ActionMap,
}

impl ActionMapInstallError {
    #[must_use]
    pub const fn seat(&self) -> InputSeatId {
        self.seat
    }

    #[must_use]
    pub fn into_map(self) -> ActionMap {
        self.map
    }
}

impl std::fmt::Display for ActionMapInstallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "action maps cannot install seat {} beyond the {}-map limit",
            self.seat.get(),
            MAX_SEAT_ACTION_MAPS,
        )
    }
}

impl std::error::Error for ActionMapInstallError {}

impl std::fmt::Debug for ActionMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionMap")
            .field("bindings", &self.bindings)
            .finish_non_exhaustive()
    }
}

impl Default for ActionMap {
    fn default() -> Self {
        ActionMapBuilder::default()
            .build()
            .expect("an empty map fits the default limits")
    }
}

impl ActionMap {
    /// Compiles code-defined bindings for the default `gameplay` context.
    pub fn from_bindings(
        bindings: impl IntoIterator<Item = ActionBinding>,
    ) -> Result<Self, ActionMapError> {
        let mut builder = ActionMapBuilder::default();
        builder.declare_context(ActionContext::gameplay(), true)?;
        for binding in bindings {
            builder.bind(binding)?;
        }
        builder.build()
    }

    /// Reserve both permutations at the hard binding limit. Rebinding can
    /// never outgrow the original seat reservation, even on first lookup.
    #[must_use]
    pub const fn required_state_bytes() -> usize {
        size_of::<Self>()
            + size_of::<RoutingIndex>()
            + (3 * MAX_ACTION_CONTEXTS + 2 + 2 * crate::definition::MAX_ACTION_BINDINGS)
                * size_of::<usize>()
    }

    pub fn new(
        bindings: ActionMapBindings,
        state_limit: ByteLimit,
    ) -> Result<Self, ActionMapError> {
        Self::create(bindings, state_limit, None)
    }

    fn create(
        bindings: ActionMapBindings,
        state_limit: ByteLimit,
        state_owner: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Result<Self, ActionMapError> {
        check_limit(
            ActionMapLimitKind::RuntimeStateBytes,
            Self::required_state_bytes(),
            state_limit.get(),
        )?;
        Ok(Self {
            routing: Default::default(),
            enabled: enabled_contexts(&bindings),
            bindings,
            revision: Arc::new(()),
            generation: next_revision(),
            flags_revision: Default::default(),
            _state_owner: state_owner,
        })
    }

    /// Consumes newly admitted state retention. Unlike bindings, the state is never shared or
    /// copied from another World; Hosts keep this original reservation until the state is dropped.
    pub fn new_with_retention_owner<T: Any + Send + Sync>(
        bindings: ActionMapBindings,
        state_limit: ByteLimit,
        owner: Arc<T>,
    ) -> Result<Self, ActionMapError> {
        Self::create(bindings, state_limit, Some(owner))
    }

    #[must_use]
    pub fn definition(&self) -> &ActionMapDefinition {
        self.bindings.definition()
    }

    #[must_use]
    pub fn bindings_handle(&self) -> ActionMapBindings {
        self.bindings.clone()
    }

    /// Installs an already compiled definition and starts a new mapping lifetime, including when
    /// the same bindings return. Existing context flags follow their names. New contexts use
    /// their declared defaults.
    pub fn replace_bindings(&mut self, bindings: ActionMapBindings) {
        self.enabled = bindings
            .definition()
            .contexts()
            .iter()
            .map(
                |entry| match self.definition().context_index(&entry.context) {
                    Some(slot) => self.enabled[slot].clone(),
                    None => entry.enabled.then(|| Arc::new(())),
                },
            )
            .collect();
        self.routing.take();
        self.bindings = bindings;
        self.revision = Arc::new(());
        self.generation = next_revision();
    }

    /// Compiles and installs a rebind while preserving the current context flags.
    ///
    /// See [`ActionMapDefinition::rebind`] for slot selection and conflict rules. A successful
    /// change releases the old mapping's held actions during the next input resolution.
    /// Selecting the current input leaves the active mapping and its held actions in place.
    pub fn rebind(
        &mut self,
        slot: usize,
        expected: &ActionBinding,
        input: InputBinding,
        policy: RebindPolicy,
    ) -> Result<(), ActionMapError> {
        if input == expected.input && self.definition().is_binding_active(slot) {
            self.definition().rebind_target(slot, expected)?;
            return Ok(());
        }
        let candidate = self.definition().rebind(slot, expected, input, policy)?;
        self.replace_bindings(candidate.into_bindings());
        Ok(())
    }

    pub fn disable_context(&mut self, context: &ActionContext) -> Result<bool, ActionMapError> {
        self.set_context_enabled(context, false)
    }

    pub fn enable_context(&mut self, context: &ActionContext) -> Result<bool, ActionMapError> {
        self.set_context_enabled(context, true)
    }

    pub fn set_context_enabled(
        &mut self,
        context: &ActionContext,
        enabled: bool,
    ) -> Result<bool, ActionMapError> {
        let slot = self
            .definition()
            .context_index(context)
            .ok_or_else(|| ActionMapError::UnknownContext(context.clone()))?;
        if self.enabled[slot].is_some() == enabled {
            return Ok(false);
        }
        self.enabled[slot] = enabled.then(|| Arc::new(()));
        self.flags_revision = next_revision();
        Ok(true)
    }

    #[must_use]
    pub fn is_context_enabled(&self, context: &ActionContext) -> bool {
        self.context_token(context).is_some()
    }

    #[must_use]
    pub fn pause_policy(&self, context: &ActionContext) -> Option<PausePolicy> {
        Some(self.definition().contexts()[self.definition().context_index(context)?].pause_policy)
    }

    pub(crate) fn binding_pause_policy(&self, index: usize) -> PausePolicy {
        self.definition()
            .binding_context_index(index)
            .map_or(PausePolicy::Freeze, |slot| {
                self.definition().contexts()[slot].pause_policy
            })
    }

    pub(crate) fn context_token(&self, context: &ActionContext) -> Option<&Arc<()>> {
        self.enabled[self.definition().context_index(context)?].as_ref()
    }

    pub(crate) fn binding_context_token(&self, index: usize) -> Option<&Arc<()>> {
        self.enabled[self.definition().binding_context_index(index)?].as_ref()
    }

    /// Returns all declarations in slot order, including unbound slots.
    #[must_use]
    pub fn bindings(&self) -> &[ActionBinding] {
        self.definition().bindings()
    }

    pub fn binding_indices_for_input(
        &self,
        input: InputBinding,
    ) -> impl Iterator<Item = usize> + '_ {
        self.definition().indices_for_input(input)
    }

    /// Returns a binding if the slot is active. Read [`Self::bindings`] to inspect unbound slots.
    #[must_use]
    pub fn binding_at(&self, index: usize) -> Option<&ActionBinding> {
        self.bindings()
            .get(index)
            .filter(|_| self.definition().is_binding_active(index))
    }
}

fn enabled_contexts(bindings: &ActionMapBindings) -> Box<[Option<Arc<()>>]> {
    bindings
        .definition()
        .contexts()
        .iter()
        .map(|entry| entry.enabled.then(|| Arc::new(())))
        .collect()
}

/// Routing applied after UI capture, independently for each configured seat.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ModalPolicy {
    #[default]
    PassThrough,
    /// Claim only the physical controls of a matching binding.
    ConsumeMatched,
    /// Hide all contexts ordered after this one, even on frames without input.
    BlockLower,
}

/// A dynamic override of a declared context. Higher priorities run first,
/// followed by ascending context name. Base contexts have priority zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputContextLayer {
    pub context: ActionContext,
    pub priority: i32,
    pub policy: ModalPolicy,
    pub seat: Option<InputSeatId>,
}

impl InputContextLayer {
    #[must_use]
    pub fn new(context: ActionContext, priority: i32, policy: ModalPolicy) -> Self {
        Self {
            context,
            priority,
            policy,
            seat: None,
        }
    }

    #[must_use]
    pub fn for_seat(mut self, seat: InputSeatId) -> Self {
        self.seat = Some(seat);
        self
    }
}

/// Opaque handle scoped to one action map collection and its timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InputContextToken(crate::BindingRevision, u64);

#[derive(Debug, Clone)]
struct Entry {
    layer: InputContextLayer,
    token: InputContextToken,
    lifetime: Arc<()>,
}

/// Cloneable routing checkpoint. Bindings and live hardware stay with their seat maps.
#[derive(Debug, Clone, Default)]
pub struct InputContextStack {
    owner: crate::BindingRevision,
    entries: Vec<Entry>,
    next: u64,
}

impl InputContextStack {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Active pushes in insertion order, including overrides shadowed by newer pushes.
    pub fn layers(&self) -> impl Iterator<Item = (InputContextToken, &InputContextLayer)> {
        self.entries.iter().map(|e| (e.token, &e.layer))
    }
}

impl ActionMaps {
    /// Temporarily enables a declared context without changing its base flag.
    /// The newest applicable push for a name shadows earlier pushes of that name.
    pub fn push_context(
        &mut self,
        layer: InputContextLayer,
    ) -> Result<InputContextToken, ActionMapError> {
        self.push_context_if(layer, || true)
            .map(|t| t.expect("unconditional context"))
    }
    /// Validate first. A declined transaction allocates no token and publishes no barrier.
    pub fn push_context_if(
        &mut self,
        layer: InputContextLayer,
        commit: impl FnOnce() -> bool,
    ) -> Result<Option<InputContextToken>, ActionMapError> {
        if layer.context.as_str() != crate::NAVIGATION_CONTEXT
            && !self.maps.iter().any(|(&seat, map)| {
                layer.seat.is_none_or(|s| s == seat)
                    && map.definition().context_index(&layer.context).is_some()
            })
        {
            return Err(ActionMapError::UnknownContext(layer.context));
        }
        check_limit(
            ActionMapLimitKind::Contexts,
            self.stack.entries.len() + 1,
            MAX_ACTION_CONTEXTS,
        )?;
        let next = self
            .stack
            .next
            .checked_add(1)
            .ok_or(ActionMapError::CostOverflow)?;
        if !commit() {
            return Ok(None);
        }
        self.stack.next = next;
        let token = InputContextToken(self.routing_owner, next);
        let scope = layer.seat;
        self.stack.entries.push(Entry {
            layer,
            token,
            lifetime: Arc::new(()),
        });
        self.routing_changed(scope);
        Ok(Some(token))
    }

    /// Removes exactly one layer, including when a newer menu is still open.
    pub fn pop_context(&mut self, token: InputContextToken) -> bool {
        let Some(index) = self.stack.entries.iter().position(|e| e.token == token) else {
            return false;
        };
        let removed = self.stack.entries.remove(index);
        self.routing_changed(removed.layer.seat);
        true
    }

    pub fn remove_context(&mut self, token: InputContextToken) -> bool {
        self.pop_context(token)
    }

    #[must_use]
    pub fn context_stack(&self) -> &InputContextStack {
        &self.stack
    }

    /// Restore routing while keeping abandoned handles retired. Token numbers
    /// are local bookkeeping and never participate in priority or recorded input.
    pub fn restore_context_stack(&mut self, mut stack: InputContextStack) -> bool {
        if stack.owner != self.routing_owner {
            return false;
        }
        stack.next = stack.next.max(self.stack.next);
        self.stack = stack;
        self.routing_changed(None);
        true
    }

    pub(crate) fn seats(&self) -> impl Iterator<Item = InputSeatId> + '_ {
        self.maps.keys().copied()
    }
    pub(crate) fn context_revision(&self, seat: InputSeatId) -> crate::BindingRevision {
        self.seat_revisions.get(&seat).copied().unwrap_or_else(|| {
            if self.maps.contains_key(&seat) {
                self.context_revision
            } else {
                self.retired_through.max(self.context_revision)
            }
        })
    }
    pub(crate) fn block_live_input(&mut self, mode: Option<nara_app::SessionPauseMode>) {
        self.input_block = mode;
        self.routing_changed(None);
    }

    // The primary seat belongs to the local host. During network play the
    // other seats can be supplied by peers on the same fixed timeline.
    pub(crate) fn policy_blocks(&self, seat: InputSeatId) -> bool {
        self.input_block.is_some_and(|mode| {
            mode != nara_app::SessionPauseMode::MultiplayerKeepSim || seat == InputSeatId::PRIMARY
        })
    }
    // An absent map has no bindings to reactivate. Its next installation gets
    // a fresh generation. A shared watermark fences pulses from retired seats.
    fn reclaim_inactive(&mut self) {
        let active = |seat: &InputSeatId| {
            self.maps.contains_key(seat)
                || *seat == InputSeatId::PRIMARY
                || self
                    .stack
                    .entries
                    .iter()
                    .any(|e| e.layer.seat == Some(*seat))
        };
        self.seat_revisions.retain(|seat, rev| {
            if active(seat) {
                true
            } else {
                self.retired_through = self.retired_through.max(*rev);
                false
            }
        });
        self.barriers.retain(|seat, _| active(seat));
    }
    fn routing_changed(&mut self, scope: Option<InputSeatId>) {
        for (&seat, map) in &mut self.maps {
            if scope.is_none_or(|s| s == seat) {
                map.routing.take();
            }
        }
        let revision = next_revision();
        if let Some(seat) = scope {
            self.seat_revisions.insert(seat, revision);
        } else {
            self.context_revision = revision;
            self.seat_revisions.clear();
        }
        let seats: BTreeSet<_> = self
            .maps
            .keys()
            .copied()
            .chain(
                self.stack
                    .entries
                    .iter()
                    .filter_map(|entry| entry.layer.seat),
            )
            .chain(
                self.barriers
                    .values()
                    .filter(|b| b.blocking)
                    .map(|b| b.seat),
            )
            .chain([InputSeatId::PRIMARY])
            .collect();
        for seat in seats {
            let blocking = self.blocked(seat, &ActionContext::gameplay());
            // Fence both transitions so pulses submitted while a modal was open
            // cannot survive a close that precedes the next live capture.
            if blocking != self.barriers.get(&seat).is_some_and(|b| b.blocking) {
                self.barriers.insert(
                    seat,
                    InputCancellationBarrier {
                        seat,
                        sequence: revision.0,
                        blocking,
                    },
                );
            }
        }
        self.reclaim_inactive();
    }
    fn entry(&self, seat: InputSeatId, context: &ActionContext) -> Option<&Entry> {
        self.stack
            .entries
            .iter()
            .rev()
            .find(|e| e.layer.context == *context && e.layer.seat.is_none_or(|s| s == seat))
    }

    pub(crate) fn layered(&self, seat: InputSeatId) -> bool {
        self.stack
            .entries
            .iter()
            .any(|e| e.layer.seat.is_none_or(|s| s == seat))
    }

    pub(crate) fn order<'a>(
        &self,
        seat: InputSeatId,
        context: &'a ActionContext,
    ) -> (std::cmp::Reverse<i32>, &'a ActionContext) {
        (
            std::cmp::Reverse(self.entry(seat, context).map_or(0, |e| e.layer.priority)),
            context,
        )
    }

    pub(crate) fn consumes(&self, seat: InputSeatId, context: &ActionContext) -> bool {
        self.entry(seat, context)
            .is_some_and(|e| e.layer.policy == ModalPolicy::ConsumeMatched)
    }

    pub(crate) fn blocked_gameplay_seats(&self) -> impl Iterator<Item = InputSeatId> + '_ {
        let gameplay = ActionContext::gameplay();
        self.maps
            .keys()
            .copied()
            .filter(move |&seat| self.blocked(seat, &gameplay))
    }

    pub(crate) fn blocked(&self, seat: InputSeatId, context: &ActionContext) -> bool {
        self.policy_blocks(seat)
            || self.stack.entries.iter().any(|e| {
                let layer = &e.layer;
                layer.policy == ModalPolicy::BlockLower
                    && layer.seat.is_none_or(|s| s == seat)
                    && layer.context != *context
                    && (layer.context.as_str() == crate::NAVIGATION_CONTEXT
                        || self.get(seat).is_some_and(|map| {
                            map.definition().context_index(&layer.context).is_some()
                        }))
                    && (std::cmp::Reverse(layer.priority), &layer.context)
                        < self.order(seat, context)
            })
    }

    pub(crate) fn effective_token(
        &self,
        seat: InputSeatId,
        context: &ActionContext,
    ) -> Option<&Arc<()>> {
        let map = self.get(seat)?;
        if self.blocked(seat, context) {
            return None;
        }
        map.context_token(context).or_else(|| {
            // A priority change within the same context keeps its held inputs.
            let entry =
                self.stack.entries.iter().find(|e| {
                    e.layer.context == *context && e.layer.seat.is_none_or(|s| s == seat)
                })?;
            map.definition().context_index(context)?;
            Some(&entry.lifetime)
        })
    }
}

/// Sequence fence independent of frame edges and pending fixed snapshots.
#[derive(Debug, Clone, Copy)]
pub struct InputCancellationBarrier {
    pub seat: InputSeatId,
    pub sequence: u64,
    blocking: bool,
}

// Shared by independently owned maps and live input. Never persisted in replay data.
pub(crate) fn next_revision() -> crate::BindingRevision {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    crate::BindingRevision(
        NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .expect("input revision exhausted"),
    )
}

#[test]
fn seat_churn_reclaims_inactive_generations() {
    let mut maps = ActionMaps::default();
    for id in 2..2000 {
        let seat = InputSeatId::new(id);
        maps.insert(seat, ActionMap::default()).unwrap();
        maps.remove(seat).unwrap();
        let token = maps
            .push_context(
                InputContextLayer::new(ActionContext::navigation(), 1, ModalPolicy::BlockLower)
                    .for_seat(seat),
            )
            .unwrap();
        assert!(maps.pop_context(token));
    }
    assert!(maps.barriers.is_empty());
    assert!(maps.seat_revisions.is_empty());
}
