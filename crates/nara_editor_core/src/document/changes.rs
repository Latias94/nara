use super::*;
use std::collections::VecDeque;

/// Differences in the expanded preview. Reset invalidates all previous entity and asset data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SceneChangeSet {
    pub added: Vec<EntityUuid>,
    pub updated: Vec<EntityUuid>,
    pub removed: Vec<EntityUuid>,
    pub structural_reset: bool,
    pub revision: u64,
}

pub(super) type PreviewHistory = VecDeque<(DocumentRevision, Arc<SceneChangeSet>)>;

impl SceneChangeSet {
    pub(super) fn updates(ids: impl Iterator<Item = EntityUuid>) -> Self {
        Self {
            updated: ids.collect(),
            ..Self::default()
        }
    }

    // Sessions keep both authored and expanded rows in UUID order.
    pub(super) fn between(before: &SceneDocument, after: &SceneDocument) -> Self {
        if before.id != after.id || before.assets != after.assets {
            return Self {
                structural_reset: true,
                ..Self::default()
            };
        }
        let mut changes = Self::default();
        let mut old = before.entities.iter().peekable();
        for row in &after.entities {
            while let Some(removed) = old.next_if(|previous| previous.id < row.id) {
                changes.removed.push(removed.id);
            }
            match old.next_if(|previous| previous.id == row.id) {
                None => changes.added.push(row.id),
                Some(previous) if previous != row => changes.updated.push(row.id),
                _ => {}
            }
        }
        changes.removed.extend(old.map(|row| row.id));
        changes
    }
}

impl EditorSession {
    pub(super) fn publish_changes(&mut self, mut changes: SceneChangeSet) {
        if changes.structural_reset {
            self.advance_revision();
            return;
        }
        let base = self.revision;
        self.revision = DocumentRevision::fresh();
        changes.revision = self.revision.0;
        if self.changes.len() == 32 {
            self.changes.pop_front();
        }
        self.changes.push_back((base, Arc::new(changes)));
    }

    /// Coalesces pointer samples since the last successful preview. A foreign, expired or
    /// pre-reload cursor requires a fresh installation. Each viewport owns its own cursor.
    pub fn changes_since(&self, previous: Option<DocumentRevision>) -> SceneChangeSet {
        let mut result = SceneChangeSet {
            revision: self.revision.0,
            ..Default::default()
        };
        if previous == Some(self.revision) {
            return result;
        }
        let Some(start) = self
            .changes
            .iter()
            .rposition(|(base, _)| Some(*base) == previous)
        else {
            result.structural_reset = true;
            return result;
        };
        if start + 1 == self.changes.len() {
            return (*self.changes[start].1).clone();
        }
        // Record membership at the two ends of the interval, including delete/recreate.
        let mut membership = BTreeMap::new();
        for (_, step) in self.changes.iter().skip(start) {
            for (ids, before, after) in [
                (&step.added, false, true),
                (&step.updated, true, true),
                (&step.removed, true, false),
            ] {
                for &id in ids {
                    membership.entry(id).or_insert((before, after)).1 = after;
                }
            }
        }
        for (id, state) in membership {
            match state {
                (true, true) => result.updated.push(id),
                (true, false) => result.removed.push(id),
                (false, true) => result.added.push(id),
                (false, false) => {}
            }
        }
        result
    }
}
