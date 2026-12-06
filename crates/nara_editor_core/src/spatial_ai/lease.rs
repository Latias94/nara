use std::{
    collections::BTreeSet,
    sync::{Arc, Weak},
};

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

#[derive(Clone)]
pub(crate) struct GizmoReservation {
    pub(crate) info: Arc<GizmoLeaseInfo>,
    live: Weak<()>,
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

    pub(crate) fn reservation(&self) -> GizmoReservation {
        GizmoReservation {
            info: Arc::clone(&self.info),
            live: Arc::downgrade(&self.live),
        }
    }
}

impl std::ops::Deref for GizmoLease {
    type Target = GizmoLeaseInfo;

    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

impl GizmoReservation {
    pub(crate) fn abandoned(&self) -> bool {
        self.live.strong_count() == 0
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
