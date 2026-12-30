use super::*;
use history::HistoryTransactionLink;

pub(super) enum PreparedEdit {
    Rows(Vec<(RowSlot, SceneEntity)>),
    Document(Box<SceneDocument>, SceneProjection),
}

/// All fallible checks precede live publication. Paired operations use private
/// staged sessions until the workspace validates the entire projection graph.
pub(super) enum DocumentMutation<'a> {
    Edit(PreparedEdit),
    Replay(Box<SceneDocument>, SceneProjection, usize),
    Apply(&'a SceneDocument, HistoryTransactionLink),
    PairedReplay { index: usize, forward: bool },
}

impl PreparedEdit {
    pub(super) fn candidate(&self, current: &SceneDocument) -> SceneDocument {
        match self {
            Self::Rows(rows) => {
                let mut candidate = current.clone();
                for (slot, row) in rows {
                    candidate.entities[slot.authored].clone_from(row);
                }
                candidate
            }
            Self::Document(scene, _) => (**scene).clone(),
        }
    }
}

impl EditorSession {
    pub(super) fn commit_mutation(&mut self, mutation: DocumentMutation<'_>) {
        use DocumentMutation::*;
        let scene = &mut self.document.scene;
        let changes = match mutation {
            Edit(PreparedEdit::Rows(rows)) => {
                if let Some(gesture) = &mut self.gesture {
                    gesture.record_rows(scene, &rows);
                } else {
                    self.history.push(ScenePatch::from_rows(
                        rows.iter().map(|(slot, row)| {
                            (scene.entities[slot.authored].clone(), row.clone())
                        }),
                    ));
                }
                let changes = SceneChangeSet::updates(rows.iter().map(|(_, row)| row.id));
                self.projection.replace_rows(scene, rows);
                changes
            }
            Edit(PreparedEdit::Document(after, projection)) => {
                let before = std::mem::replace(scene, *after);
                let previous = std::mem::replace(&mut self.projection, projection);
                let changes =
                    SceneChangeSet::between(previous.scene(&before), self.projection.scene(scene));
                if let Some(gesture) = &mut self.gesture {
                    gesture.record_document(before, previous);
                } else {
                    self.history.push(ScenePatch::between(&before, scene));
                }
                changes
            }
            Replay(after, projection, cursor) => {
                let changes =
                    SceneChangeSet::between(self.projection.scene(scene), projection.scene(&after));
                *scene = *after;
                self.projection = projection;
                self.history.cursor = cursor;
                changes
            }
            Apply(after, link) => {
                self.history
                    .commit(ScenePatch::between(scene, after), Some(link));
                scene.clone_from(after);
                self.advance_revision();
                return;
            }
            PairedReplay { index, forward } => {
                self.history.entries[index].patch().apply(scene, forward);
                self.history.cursor = index + usize::from(forward);
                self.advance_revision();
                return;
            }
        };
        self.publish_changes(changes);
        self.prune_selection();
    }
}
