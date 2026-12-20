//! Shared viewport gesture ownership, transform validation and snapping.

mod lease;
pub(crate) mod marquee;
mod snap;

use std::collections::HashSet;

use crate::{DocumentWorkspace, EditorGesture};
use nara_core::{DocumentId, EntityUuid};
use nara_reflect::{ComponentCodecError, ComponentSchemaVersion, ComponentTypeId, Schema};
use nara_scene::authoring::{SceneComponent, SceneComponentError};
use thiserror::Error;

use crate::{EditorCommand, EditorError, EditorSession};
pub(crate) use lease::GizmoReservation;
pub use lease::{GizmoLease, GizmoLeaseInfo};
pub(crate) use snap::scale_factor;
pub use snap::{AngleSnap, GizmoSnap, GridSnap, ScaleSnap};

#[derive(Debug, Error)]
pub enum GizmoTransformError {
    #[error(transparent)]
    Component(#[from] SceneComponentError),
    #[error(transparent)]
    Editor(#[from] EditorError),
    #[error("parent {0} has no invertible world transform")]
    InvalidParent(EntityUuid),
    #[error("the gizmo delta is invalid for the current tool")]
    InvalidDelta,
    #[error("the transform for entity {0} is outside the supported range")]
    InvalidTransform(EntityUuid),
}

impl From<ComponentCodecError> for GizmoTransformError {
    fn from(error: ComponentCodecError) -> Self {
        Self::Editor(error.into())
    }
}

pub(crate) trait GestureTarget {
    fn poll(&mut self) -> Result<(), EditorError>;
    fn session(&self) -> Result<&EditorSession, EditorError>;
    fn begin_lease(
        &mut self,
        entities: impl Iterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError>;
    fn edit(&mut self, owner: &EditorGesture, command: EditorCommand) -> Result<bool, EditorError>;
}

impl GestureTarget for EditorSession {
    fn poll(&mut self) -> Result<(), EditorError> {
        self.poll_gizmo_lease();
        Ok(())
    }
    fn session(&self) -> Result<&EditorSession, EditorError> {
        Ok(self)
    }
    fn begin_lease(
        &mut self,
        entities: impl Iterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.begin_gizmo_gesture(entities)
    }
    fn edit(&mut self, owner: &EditorGesture, command: EditorCommand) -> Result<bool, EditorError> {
        self.apply_gesture(owner, command)
    }
}

impl GestureTarget for (&mut DocumentWorkspace, DocumentId) {
    fn poll(&mut self) -> Result<(), EditorError> {
        self.0.poll_gizmo_lease().map(drop)
    }
    fn session(&self) -> Result<&EditorSession, EditorError> {
        self.0.session(self.1)
    }
    fn begin_lease(
        &mut self,
        entities: impl Iterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.0.begin_gizmo_gesture(self.1, entities)
    }
    fn edit(&mut self, owner: &EditorGesture, command: EditorCommand) -> Result<bool, EditorError> {
        self.0.apply_gesture(self.1, owner, command)
    }
}

/// One leased edit over a fixed set of hierarchy roots. All samples use the press baseline.
#[derive(Debug)]
#[must_use = "commit or cancel the selection gesture"]
pub struct GizmoSession<T, A> {
    lease: GizmoLease,
    component: ComponentTypeId,
    version: ComponentSchemaVersion,
    targets: Vec<TransformTarget<T, A>>,
}

#[derive(Debug)]
struct TransformTarget<T, A> {
    entity: EntityUuid,
    original: Option<T>,
    current: Option<T>,
    parent_world: A,
}

impl<T: Schema + Copy + Default + PartialEq, A: Copy + Default> GizmoSession<T, A> {
    pub(crate) fn begin(
        target: &mut impl GestureTarget,
        parent_world: impl Fn(EntityUuid) -> Option<A>,
        finite_transform: impl Fn(T) -> bool,
        invertible_parent: impl Fn(A) -> bool,
    ) -> Result<Option<Self>, GizmoTransformError> {
        target.poll()?;
        let session = target.session()?;
        if session.gesture_active() {
            return Err(EditorError::GestureActive.into());
        }
        let selection = session.selection().entities();
        if selection.is_empty() {
            return Ok(None);
        }
        let scene = session.preview_scene();
        let selected: HashSet<_> = selection.iter().copied().collect();
        let find = |id| {
            scene
                .entities
                .binary_search_by_key(&id, |row| row.id)
                .ok()
                .map(|index| &scene.entities[index])
        };
        let mut targets = Vec::with_capacity(selection.len());
        for &entity in selection {
            let row = find(entity).ok_or(EditorError::MissingEntity(entity))?;
            if std::iter::successors(row.parent, |parent| find(*parent)?.parent)
                .any(|parent| selected.contains(&parent))
            {
                continue;
            }
            let original = row.typed::<T>()?;
            if original.is_none() && session.is_inherited_entity(entity) {
                return Err(EditorError::InheritedPrefabChild.into());
            }
            if original.is_some_and(|transform| !finite_transform(transform)) {
                return Err(GizmoTransformError::InvalidTransform(entity));
            }
            let parent_world = match row.parent {
                None => A::default(),
                Some(parent) => parent_world(parent)
                    .filter(|affine| invertible_parent(*affine))
                    .ok_or(GizmoTransformError::InvalidParent(parent))?,
            };
            targets.push(TransformTarget {
                entity,
                original,
                current: original,
                parent_world,
            });
        }
        let component = ComponentTypeId::new(T::COMPONENT_ID);
        session.registry().editable(&component)?;
        let version = T::type_schema()?.version();
        let lease = target.begin_lease(targets.iter().map(|target| target.entity))?;
        Ok(Some(Self {
            lease,
            component,
            version,
            targets,
        }))
    }

    pub(crate) fn single_target(&self) -> bool {
        self.targets.len() == 1
    }

    pub(crate) fn apply(
        &mut self,
        target: &mut impl GestureTarget,
        sample: impl Fn(EntityUuid, T, A) -> Result<T, GizmoTransformError>,
    ) -> Result<bool, GizmoTransformError> {
        let owner = self.lease.gesture();
        if !target.session()?.owns_gesture(owner) {
            return Err(EditorError::StaleGesture.into());
        }
        let mut edits = Vec::new();
        let mut updated = Vec::new();
        for (index, target) in self.targets.iter().enumerate() {
            let original = target.original.unwrap_or_default();
            let value = sample(target.entity, original, target.parent_world)?;
            let transform = if value == original {
                target.original
            } else {
                Some(value)
            };
            if transform == target.current {
                continue;
            }
            let entities = vec![target.entity];
            let component = self.component.clone();
            edits.push(match transform {
                Some(transform) => EditorCommand::SetComponent {
                    entities,
                    component,
                    value: SceneComponent::known(self.version, transform.encode_component()?),
                },
                None => EditorCommand::RemoveComponent {
                    entities,
                    component,
                },
            });
            updated.push((index, transform));
        }
        if edits.is_empty() {
            return Ok(false);
        }
        let changed = target.edit(owner, EditorCommand::Batch(edits))?;
        for (index, transform) in updated {
            self.targets[index].current = transform;
        }
        Ok(changed)
    }

    pub(crate) fn finish_in_workspace(
        self,
        documents: &mut DocumentWorkspace,
        id: DocumentId,
        commit: bool,
    ) -> Result<bool, EditorError> {
        let owner = self.lease.gesture();
        if commit
            && self
                .targets
                .iter()
                .any(|target| target.current != target.original)
        {
            match documents.end_gesture(id, owner) {
                Ok(changed) => return Ok(changed),
                Err(error) => {
                    documents.cancel_gesture(id, owner)?;
                    return Err(error);
                }
            }
        }
        documents.cancel_gesture(id, owner)?;
        Ok(false)
    }

    /// Publishes one Undo entry if the gesture changed a pose. Returning to the starting pose
    /// restores the original component records, including prefab override metadata.
    pub fn commit(self, session: &mut EditorSession) -> bool {
        if self
            .targets
            .iter()
            .any(|target| target.current != target.original)
        {
            session.end_gesture(self.lease.gesture())
        } else {
            session.cancel_gesture(self.lease.gesture());
            false
        }
    }

    /// Restores the authored state from before the gesture, as on Escape or focus loss.
    pub fn cancel(self, session: &mut EditorSession) -> bool {
        session.cancel_gesture(self.lease.gesture())
    }
}

macro_rules! impl_gizmo_selection {
    ($name:ident, $gizmo:ty, $delta:ty, $affine:ty, $finite:ident, $invertible:ident) => {
        impl $name {
            pub fn begin(
                session: &mut crate::EditorSession,
                gizmo: $gizmo,
                parent_world: impl Fn(nara_core::EntityUuid) -> Option<$affine>,
            ) -> Result<Option<Self>, crate::viewport_common::GizmoTransformError> {
                Ok(crate::viewport_common::GizmoSession::begin(
                    session,
                    parent_world,
                    $finite,
                    $invertible,
                )?
                .map(|gesture| Self { gizmo, gesture }))
            }
            pub fn begin_in_workspace(
                documents: &mut crate::DocumentWorkspace,
                id: nara_core::DocumentId,
                gizmo: $gizmo,
                parent_world: impl Fn(nara_core::EntityUuid) -> Option<$affine>,
            ) -> Result<Option<Self>, crate::viewport_common::GizmoTransformError> {
                Ok(crate::viewport_common::GizmoSession::begin(
                    &mut (documents, id),
                    parent_world,
                    $finite,
                    $invertible,
                )?
                .map(|gesture| Self { gizmo, gesture }))
            }
            pub fn apply_in_workspace(
                &mut self,
                documents: &mut crate::DocumentWorkspace,
                id: nara_core::DocumentId,
                delta: $delta,
            ) -> Result<bool, crate::viewport_common::GizmoTransformError> {
                self.sample(&mut (documents, id), delta)
            }
            pub fn finish_in_workspace(
                self,
                documents: &mut crate::DocumentWorkspace,
                id: nara_core::DocumentId,
                commit: bool,
            ) -> Result<bool, crate::viewport_common::GizmoTransformError> {
                Ok(self.gesture.finish_in_workspace(documents, id, commit)?)
            }
            #[must_use]
            pub const fn gizmo(&self) -> $gizmo {
                self.gizmo
            }
            pub fn apply(
                &mut self,
                session: &mut crate::EditorSession,
                delta: $delta,
            ) -> Result<bool, crate::viewport_common::GizmoTransformError> {
                self.sample(session, delta)
            }
            pub fn commit(self, session: &mut crate::EditorSession) -> bool {
                self.gesture.commit(session)
            }
            pub fn cancel(self, session: &mut crate::EditorSession) -> bool {
                self.gesture.cancel(session)
            }
        }
    };
}
pub(crate) use impl_gizmo_selection;
