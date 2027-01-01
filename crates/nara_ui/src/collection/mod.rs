//! Hostless windowed collections. The document owns the viewport, the typed handle owns its pool.
mod diagnostics;
mod focus;
mod pool;
mod projection;
mod reveal;
mod source;
use crate::{MenuScopeId, UiDocument, UiId};
pub use diagnostics::*;
pub use fret_base::ScrollAlign;
use fret_base::{
    NodePool, NodeSlotToken, PoolChange, ReadingAnchor, ScrollAnchor, SizeModel, VirtualAxis,
};
use fret_core::{
    FocusMode, NodeId, NodeKind, NodeStyle, SeatId,
    layout::{Length, Overflow, OverflowAnchor, Position},
    semantics::{SemanticsActions, SemanticsRole},
};
use nara_input::InputSeatId;
use nara_window::WindowId;
pub use pool::{CollectionActivation, RowLease};
pub use reveal::*;
pub use source::*;
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    sync::atomic::{AtomicU64, Ordering},
};
pub(crate) fn identity() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .expect("collection identity exhausted")
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UiCollectionId(u64);
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UiCollectionError {
    #[error("invalid collection viewport or row size")]
    InvalidGeometry,
    #[error("duplicate, missing or inconsistent collection key")]
    InvalidKey,
    #[error("collection owner is missing or unsupported")]
    InvalidOwner,
    #[error("stale collection row lease")]
    StaleLease,
    #[error("collection layout is not prepared")]
    Unprepared,
}
#[derive(Clone, Debug)]
pub struct CollectionConfig {
    pub window: WindowId,
    pub seat: InputSeatId,
    pub scope: Option<MenuScopeId>,
    pub row_height: f64,
    pub text_color: fret_render::Color,
    pub padding: f32,
    pub viewport: f64,
    pub lanes: usize,
    pub overscan: usize,
    /// Sorted section starts. Only the current header is resident outside the window.
    pub sticky_headers: Vec<usize>,
    pub insets: [f64; 2],
}
impl Default for CollectionConfig {
    fn default() -> Self {
        Self {
            window: WindowId::PRIMARY,
            seat: InputSeatId::PRIMARY,
            scope: None,
            row_height: 40.,
            text_color: fret_render::Color::BLACK,
            padding: 0.,
            viewport: 160.,
            lanes: 1,
            overscan: 3,
            sticky_headers: vec![],
            insets: [0.; 2],
        }
    }
}
pub(crate) type ActiveScopes = HashMap<(WindowId, InputSeatId), (Option<(UiId, MenuScopeId)>, u64)>;
#[derive(Default, Debug)]
pub(crate) struct CollectionRegistry {
    pub(crate) frames: HashMap<UiCollectionId, (NodeId, CollectionFrame)>,
    pub(crate) surface: Option<UiId>,
    pub(crate) generation: u64,
    pub(crate) scopes: ActiveScopes,
    rows: HashMap<NodeId, pool::MountedRow>,
    activations: std::collections::VecDeque<CollectionActivation>,
    pub(crate) captured: HashSet<fret_core::TransactionId>,
}
impl CollectionRegistry {
    pub(crate) fn publish_scope(
        &mut self,
        endpoint: (WindowId, InputSeatId),
        top: Option<(UiId, MenuScopeId)>,
        epoch: u64,
    ) {
        // Returning to the implicit epoch zero would resurrect pre-modal row leases.
        // Only a resident unscoped row can still hold such a lease.
        if top.is_some()
            || self
                .rows
                .values()
                .any(|row| row.endpoint == endpoint && row.scope.is_none())
        {
            self.scopes.insert(endpoint, (top, epoch));
        } else {
            self.scopes.remove(&endpoint);
        }
    }

    pub(crate) fn rebind(&mut self, surface: Option<UiId>) {
        self.activations.clear();
        self.surface = surface;
        self.generation = identity();
        self.scopes.clear();
    }
}
pub struct UiCollection<K> {
    id: UiCollectionId,
    owner: NodeId,
    canvas: NodeId,
    config: CollectionConfig,
    document: u64,
    pool: NodePool<K>,
    resident: HashMap<K, pool::Resident>,
    revision: Option<CollectionRevision>,
    anchor: Option<ReadingAnchor<K>>,
    pending: Option<reveal::Pending<K>>,
}
impl<K> UiCollection<K> {
    pub fn id(&self) -> UiCollectionId {
        self.id
    }
    pub fn viewport(&self) -> NodeId {
        self.owner
    }
    fn seat(&self) -> SeatId {
        SeatId(self.config.seat.get())
    }
    fn axis(&self, len: usize) -> Result<VirtualAxis, UiCollectionError> {
        VirtualAxis::new(
            len,
            self.config.lanes,
            SizeModel::Uniform(self.config.row_height),
        )
        .ok_or(UiCollectionError::InvalidGeometry)
    }
    fn live(&self, doc: &UiDocument) -> bool {
        self.document == doc.contract_revision()
            && doc.inner.collections.frames.contains_key(&self.id)
            && doc.tree().parent(self.canvas) == Some(self.owner)
    }
    fn scope(&self, doc: &UiDocument) -> Option<u64> {
        match doc
            .inner
            .collections
            .scopes
            .get(&(self.config.window, self.config.seat))
        {
            Some(&(Some((surface, scope)), epoch))
                if Some(surface) == doc.inner.collections.surface
                    && self.config.scope == Some(scope) =>
            {
                Some(epoch)
            }
            Some(&(None, epoch)) if self.config.scope.is_none() => Some(epoch),
            None if self.config.scope.is_none() => Some(0),
            _ => None,
        }
    }
}
impl UiDocument {
    /// Mount inside a dedicated box after preparing the document's viewport.
    /// Detach the handle before replacing the authored parent.
    pub fn attach_collection<K: Eq + Hash>(
        &mut self,
        parent: NodeId,
        config: CollectionConfig,
    ) -> Result<UiCollection<K>, UiCollectionError> {
        if self.prepared_revision() == 0 {
            return Err(UiCollectionError::Unprepared);
        }
        if !matches!(self.tree().kind(parent), Some(NodeKind::Box)) {
            return Err(UiCollectionError::InvalidOwner);
        }
        if !config.viewport.is_finite()
            || !(config.viewport as f32).is_finite()
            || config.viewport <= 0.
            || !config.padding.is_finite()
            || config.padding < 0.
            || f64::from(config.padding) * 2. >= config.row_height
            || !config.sticky_headers.is_sorted()
            || !config.insets.iter().all(|v| v.is_finite() && *v >= 0.)
            || config.insets.iter().sum::<f64>() >= config.viewport
            || VirtualAxis::new(0, config.lanes, SizeModel::Uniform(config.row_height)).is_none()
        {
            return Err(UiCollectionError::InvalidGeometry);
        }
        let mut style = NodeStyle::default();
        style.height = Length::Px(config.viewport as f32);
        style.width = Length::Percent(100.);
        style.overflow_y = Overflow::Scroll;
        style.overflow_anchor = OverflowAnchor::None;
        style.focus_mode = FocusMode::All;
        let tree = self.focus_tree();
        let owner = tree
            .spawn_child(parent, NodeKind::Box, style)
            .map_err(|_| UiCollectionError::InvalidOwner)?;
        let mut canvas_style = NodeStyle::default();
        canvas_style.position = Position::Absolute;
        canvas_style.width = Length::Percent(100.);
        canvas_style.inset.top = Length::Px(0.);
        let canvas = tree
            .spawn_child(owner, NodeKind::Box, canvas_style)
            .map_err(|_| UiCollectionError::InvalidOwner)?;
        let id = UiCollectionId(identity());
        self.inner
            .collections
            .frames
            .insert(id, (owner, CollectionFrame::default()));
        Ok(UiCollection {
            id,
            owner,
            canvas,
            document: self.contract_revision(),
            config,
            pool: NodePool::default(),
            resident: HashMap::new(),
            revision: None,
            anchor: None,
            pending: None,
        })
    }
    pub fn detach_collection(&mut self, id: UiCollectionId) -> bool {
        let registry = &mut self.inner.collections;
        registry.rows.retain(|_, row| row.collection != id);
        registry.activations.retain(|a| a.collection() != id);
        registry.scopes.retain(|endpoint, (top, _)| {
            top.is_some()
                || registry
                    .rows
                    .values()
                    .any(|row| row.endpoint == *endpoint && row.scope.is_none())
        });
        registry
            .frames
            .remove(&id)
            .is_some_and(|(node, _)| self.focus_tree().remove_subtree(node))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/collection_window.rs"]
mod collection_window;

#[cfg(test)]
#[path = "../../tests/unit/collection_focus.rs"]
mod collection_focus;

#[cfg(test)]
#[path = "../../tests/unit/collection_semantics.rs"]
mod collection_semantics;
