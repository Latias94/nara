use std::{collections::BTreeSet, sync::Arc};

use nara_core::EntityUuid;

use crate::{EditorCommand, EditorGesture};

/// The entity reservation owned by an editor gesture. Valid only while that gesture is active.
#[derive(Clone, Debug)]
pub struct GizmoLease {
    gesture: EditorGesture,
    entities: Arc<BTreeSet<EntityUuid>>,
    proposal_id: Option<Arc<str>>,
}

impl GizmoLease {
    pub(crate) fn new(
        gesture: EditorGesture,
        entities: BTreeSet<EntityUuid>,
        proposal_id: Option<String>,
    ) -> Self {
        Self {
            gesture,
            entities: Arc::new(entities),
            proposal_id: proposal_id.map(Arc::from),
        }
    }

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
