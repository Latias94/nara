use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

use nara_core::{Diagnostic, DiagnosticSeverity, EntityUuid};
use nara_scene::authoring::SceneDocument;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    Replace,
    Toggle,
    Range,
}

#[derive(Debug, Clone, Default)]
pub struct SelectionState {
    entities: Vec<EntityUuid>,
    anchor: Option<EntityUuid>,
    hidden: BTreeSet<EntityUuid>,
    locked: BTreeSet<EntityUuid>,
    filter_revision: u64,
}

pub(crate) fn unique_entities(
    entities: impl IntoIterator<Item = EntityUuid>,
) -> impl Iterator<Item = EntityUuid> {
    let mut seen = BTreeSet::new();
    entities
        .into_iter()
        .filter(move |entity| seen.insert(*entity))
}

impl SelectionState {
    pub fn hidden(&self) -> &BTreeSet<EntityUuid> {
        &self.hidden
    }
    pub fn is_locked(&self, id: EntityUuid) -> bool {
        self.locked.contains(&id)
    }
    pub fn selectable(&self, id: EntityUuid) -> bool {
        !self.hidden.contains(&id) && !self.is_locked(id)
    }
    pub fn filter_revision(&self) -> u64 {
        self.filter_revision
    }
    pub fn toggle_visibility(&mut self, id: EntityUuid) {
        Self::toggle(&mut self.hidden, id);
        self.filter_changed(id);
    }
    pub fn toggle_lock(&mut self, id: EntityUuid) {
        Self::toggle(&mut self.locked, id);
        self.filter_changed(id);
    }
    fn toggle(set: &mut BTreeSet<EntityUuid>, id: EntityUuid) {
        if !set.remove(&id) {
            set.insert(id);
        }
    }
    fn filter_changed(&mut self, id: EntityUuid) {
        self.filter_revision = self.filter_revision.wrapping_add(1);
        if !self.selectable(id) {
            self.entities.retain(|e| *e != id);
            if self.anchor == Some(id) {
                self.anchor = self.active();
            }
        }
    }
    pub fn entities(&self) -> &[EntityUuid] {
        &self.entities
    }

    pub fn anchor(&self) -> Option<EntityUuid> {
        self.anchor
    }

    pub fn active(&self) -> Option<EntityUuid> {
        self.entities.last().copied()
    }

    pub fn clear(&mut self) {
        self.entities.clear();
        self.anchor = None;
    }

    pub fn replace(&mut self, entities: impl IntoIterator<Item = EntityUuid>) {
        self.entities = unique_entities(entities)
            .filter(|entity| self.selectable(*entity))
            .collect();
        self.anchor = self.active();
    }

    pub fn select(&mut self, entity: EntityUuid, mode: SelectionMode, visible: &[EntityUuid]) {
        if !self.selectable(entity) {
            return;
        }
        match mode {
            SelectionMode::Replace => {
                self.entities.clear();
                self.entities.push(entity);
                self.anchor = Some(entity);
            }
            SelectionMode::Toggle => {
                if let Some(index) = self.entities.iter().position(|id| *id == entity) {
                    self.entities.remove(index);
                    if self.anchor == Some(entity) {
                        self.anchor = self.active();
                    }
                } else {
                    self.entities.push(entity);
                    self.anchor = Some(entity);
                }
            }
            SelectionMode::Range => {
                let from = self
                    .anchor
                    .and_then(|anchor| visible.iter().position(|id| *id == anchor));
                let to = visible.iter().position(|id| *id == entity);
                if let (Some(from), Some(to)) = (from, to) {
                    // Walk from anchor to target so the clicked row always remains active.
                    let mut seen = BTreeSet::new();
                    self.entities = (0..=from.abs_diff(to))
                        .map(|offset| {
                            visible[if from <= to {
                                from + offset
                            } else {
                                from - offset
                            }]
                        })
                        .filter(|id| *id != entity && self.selectable(*id) && seen.insert(*id))
                        .chain(std::iter::once(entity))
                        .collect();
                } else {
                    // A page/filter can hide the anchor temporarily. Keep it until a normal
                    // click, toggle or document removal explicitly establishes a new one.
                    self.entities = vec![entity];
                    self.anchor.get_or_insert(entity);
                }
            }
        }
    }

    pub(crate) fn retain(&mut self, mut contains: impl FnMut(EntityUuid) -> bool) {
        let before_filters = self.hidden.len() + self.locked.len();
        self.hidden.retain(|id| contains(*id));
        self.locked.retain(|id| contains(*id));
        if self.hidden.len() + self.locked.len() != before_filters {
            self.filter_revision = self.filter_revision.wrapping_add(1);
        }
        self.entities.retain(|entity| contains(*entity));
        if self.anchor.is_some_and(|anchor| !contains(anchor)) {
            self.anchor = self.active();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyRow {
    pub entity: EntityUuid,
    pub name: String,
    pub depth: usize,
    pub has_children: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HierarchyModel {
    collapsed: Arc<BTreeSet<EntityUuid>>,
}

impl HierarchyModel {
    pub fn is_collapsed(&self, entity: EntityUuid) -> bool {
        self.collapsed.contains(&entity)
    }

    pub fn toggle(&mut self, entity: EntityUuid) {
        let collapsed = Arc::make_mut(&mut self.collapsed);
        if !collapsed.remove(&entity) {
            collapsed.insert(entity);
        }
    }

    pub fn rows(&self, scene: &SceneDocument) -> Vec<HierarchyRow> {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for entity in &scene.entities {
            groups.entry(entity.parent).or_default().push(entity);
        }
        let mut pending: Vec<_> = groups
            .remove(&None)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .map(|row| (row, 0))
            .collect();
        let mut rows = Vec::new();
        while let Some((row, depth)) = pending.pop() {
            let children = groups.remove(&Some(row.id)).unwrap_or_default();
            rows.push(HierarchyRow {
                entity: row.id,
                name: row.name.clone(),
                depth,
                has_children: !children.is_empty(),
            });
            if !self.is_collapsed(row.id) {
                pending.extend(children.into_iter().rev().map(|row| (row, depth + 1)));
            }
        }
        rows
    }
}

/// A bounded Console shared by build, Schema, Play and native renderer diagnostics.
pub struct ConsoleModel {
    entries: VecDeque<Diagnostic>,
    capacity: usize,
    revision: u64,
}

impl Default for ConsoleModel {
    fn default() -> Self {
        Self::new(1_000)
    }
}

impl ConsoleModel {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity,
            revision: 0,
        }
    }

    pub fn entries(&self) -> &VecDeque<Diagnostic> {
        &self.entries
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn push(&mut self, entry: Diagnostic) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.len() == self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
        self.revision = self.revision.saturating_add(1);
    }

    pub fn line(&mut self, severity: DiagnosticSeverity, message: impl Into<String>) {
        self.push(Diagnostic {
            severity,
            message: message.into(),
            code: None,
            location: None,
        });
    }

    pub fn clear(&mut self) {
        if !self.entries.is_empty() {
            self.entries.clear();
            self.revision = self.revision.saturating_add(1);
        }
    }
}

#[test]
fn editor_filters_survive_selection_changes_and_skip_range_members() {
    let [a, b, c] = std::array::from_fn(|_| EntityUuid::try_random().unwrap());
    let mut selection = SelectionState::default();
    selection.replace([a, b]);
    selection.toggle_lock(b);
    assert_eq!(selection.active(), Some(a));
    selection.select(c, SelectionMode::Range, &[a, b, c]);
    assert_eq!(selection.entities(), &[a, c]);
    selection.toggle_visibility(c);
    selection.clear();
    selection.replace([b, c]);
    assert!(selection.entities().is_empty());
    selection.toggle_visibility(c);
    selection.select(c, SelectionMode::Replace, &[]);
    assert_eq!(selection.active(), Some(c));
    selection.toggle_lock(b);
    assert!(selection.selectable(b));
}

#[test]
fn selection_retain_bumps_filter_revision_only_when_filters_shrink() {
    let [a, b, c] = std::array::from_fn(|_| EntityUuid::try_random().unwrap());
    let mut selection = SelectionState::default();
    selection.replace([a, b, c]);
    selection.toggle_visibility(b);
    selection.toggle_lock(c);
    let rev_before = selection.filter_revision();

    // Removing only a non-filtered entity must not bump filter_revision.
    selection.retain(|id| id != a);
    assert_eq!(selection.filter_revision(), rev_before);

    // Removing a hidden entity must bump filter_revision.
    selection.retain(|id| id != b);
    let rev_after_hidden = selection.filter_revision();
    assert_eq!(rev_after_hidden, rev_before.wrapping_add(1));

    // Removing a locked entity must bump filter_revision again.
    selection.retain(|id| id != c);
    assert_eq!(
        selection.filter_revision(),
        rev_after_hidden.wrapping_add(1)
    );
}
