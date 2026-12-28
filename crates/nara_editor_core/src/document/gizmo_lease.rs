use std::{collections::BTreeSet, sync::Arc};

use nara_core::EntityUuid;

use crate::{EditorCommand, EditorGesture};

/// Owns a gizmo gesture until commit, cancellation, or the last lease handle is dropped.
#[derive(Clone, Debug)]
pub struct GizmoLease {
    info: Arc<GizmoLeaseInfo>,
    live: Arc<()>,
}

/// Metadata for a gizmo reservation. Reading it does not extend the gesture's lifetime.
#[derive(Debug)]
pub struct GizmoLeaseInfo {
    gesture: EditorGesture,
    entities: BTreeSet<EntityUuid>,
    proposal_id: Option<String>,
}

impl GizmoLease {
    pub(crate) fn new(
        gesture: EditorGesture,
        entities: BTreeSet<EntityUuid>,
        proposal_id: Option<String>,
    ) -> Self {
        Self {
            info: Arc::new(GizmoLeaseInfo {
                gesture,
                entities,
                proposal_id,
            }),
            live: Arc::new(()),
        }
    }

    pub(super) fn reservation(&self) -> super::ActiveGesture {
        super::ActiveGesture::new(self.gesture(), &self.live, Some(self.info.clone()))
    }
}

impl std::ops::Deref for GizmoLease {
    type Target = GizmoLeaseInfo;

    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

impl GizmoLeaseInfo {
    pub fn gesture(&self) -> &EditorGesture {
        &self.gesture
    }

    pub fn entities(&self) -> &BTreeSet<EntityUuid> {
        &self.entities
    }

    pub fn proposal_id(&self) -> Option<&str> {
        self.proposal_id.as_deref()
    }

    pub(crate) fn allows(&self, command: &EditorCommand) -> bool {
        match command {
            EditorCommand::SetField { entities, .. }
            | EditorCommand::PatchField { entities, .. }
            | EditorCommand::SetComponent { entities, .. }
            | EditorCommand::RemoveComponent { entities, .. } => {
                entities.iter().all(|entity| self.entities.contains(entity))
            }
            EditorCommand::Rename { entity, .. } => self.entities.contains(entity),
            EditorCommand::Batch(commands) => commands.iter().all(|command| self.allows(command)),
            _ => false,
        }
    }
}
