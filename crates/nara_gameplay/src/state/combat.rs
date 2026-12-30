use crate::{AbilityId, ActionTick, ActorTick, AttackId, HitKey, TickSpan, WindowId};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAttack {
    pub id: AttackId,
    pub ability_id: AbilityId,
    /// Next unprocessed local tick, with duration as exclusive end.
    pub cursor: ActionTick,
    pub active_windows: ActiveWindows,
}

/// IDs iterate in canonical wire order. The bound catalog supplies sample ranks,
/// which are shared by speculative frames until a window enters or exits.
#[derive(Clone, Debug, Default)]
pub struct ActiveWindows {
    pub(crate) ids: BTreeSet<WindowId>,
    pub(crate) catalog_ranks: std::sync::Weak<BTreeMap<WindowId, usize>>,
    pub(crate) order: std::sync::Arc<BTreeSet<usize>>,
}
impl Eq for ActiveWindows {}
impl PartialEq for ActiveWindows {
    fn eq(&self, other: &Self) -> bool {
        self.ids == other.ids
    }
}
impl<const N: usize> From<[WindowId; N]> for ActiveWindows {
    fn from(ids: [WindowId; N]) -> Self {
        Self {
            ids: ids.into(),
            ..Self::default()
        }
    }
}
impl<'a> IntoIterator for &'a ActiveWindows {
    type Item = &'a WindowId;
    type IntoIter = std::collections::btree_set::Iter<'a, WindowId>;
    fn into_iter(self) -> Self::IntoIter {
        self.ids.iter()
    }
}
impl ActiveWindows {
    pub fn len(&self) -> usize {
        self.ids.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
    pub fn contains(&self, id: &WindowId) -> bool {
        self.ids.contains(id)
    }
    pub fn insert(&mut self, id: WindowId) -> bool {
        self.catalog_ranks = Default::default();
        self.ids.insert(id)
    }
    pub(crate) fn enter(&mut self, id: WindowId, rank: usize) {
        self.ids.insert(id);
        std::sync::Arc::make_mut(&mut self.order).insert(rank);
    }
    pub(crate) fn exit(&mut self, id: &WindowId, rank: usize) {
        self.ids.remove(id);
        std::sync::Arc::make_mut(&mut self.order).remove(&rank);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CombatState {
    pub active_attack: Option<ActiveAttack>,
    pub activation_serial: u64,
    pub retired_external_through: Option<u64>,
    pub consumed_hits: BTreeSet<HitKey>,
    pub cooldowns: BTreeMap<AbilityId, ActorTick>,
    pub stagger_remaining: TickSpan,
    pub invuln: bool,
    pub super_armor: bool,
}
