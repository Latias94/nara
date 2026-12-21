use std::ops::Deref;

use nara_core::{DocumentId, EntityUuid};

use crate::{DocumentWorkspace, EditorCommand, EditorError, EditorGesture, GizmoLease};

/// A borrow for viewport gestures and Play capture that preserves the workspace's observer.
pub struct DocumentWorkspaceEdit<'a>(&'a mut DocumentWorkspace);

impl<'a> From<&'a mut DocumentWorkspace> for DocumentWorkspaceEdit<'a> {
    fn from(workspace: &'a mut DocumentWorkspace) -> Self {
        Self(workspace)
    }
}

impl Deref for DocumentWorkspaceEdit<'_> {
    type Target = DocumentWorkspace;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl DocumentWorkspaceEdit<'_> {
    pub fn apply(
        &mut self,
        document: DocumentId,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        self.0.apply(document, command)
    }

    pub fn poll_gizmo_lease(&mut self) -> Result<bool, EditorError> {
        self.0.poll_gizmo_lease()
    }

    pub fn begin_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.0.begin_gizmo_gesture(document, entities)
    }

    pub fn apply_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        self.0.apply_gesture(document, gesture, command)
    }

    pub fn end_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
    ) -> Result<bool, EditorError> {
        self.0.end_gesture(document, gesture)
    }

    pub fn cancel_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
    ) -> Result<bool, EditorError> {
        self.0.cancel_gesture(document, gesture)
    }

    pub fn paint_local_cells(
        &mut self,
        document: DocumentId,
        lease: &GizmoLease,
        entity: EntityUuid,
        value: u16,
        indices: &[usize],
    ) -> Result<bool, EditorError> {
        self.0
            .paint_local_cells(document, lease, entity, value, indices)
    }
}
