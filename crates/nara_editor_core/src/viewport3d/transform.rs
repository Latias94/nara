use std::{collections::HashSet, f64::consts::TAU};

use nara_core::{Affine3A, EntityUuid, Mat3, Quat, Vec3};
use nara_dev_protocol::gizmo::GizmoMode3d;
use nara_reflect::{ComponentCodecError, ComponentSchemaVersion, ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneComponent, SceneComponentError},
    spatial::Transform3d,
};
use thiserror::Error;

use super::{Gizmo3d, GizmoDelta3d};
use crate::{EditorCommand, EditorError, EditorSession, spatial_ai::GizmoLease};

#[derive(Debug, Error)]
pub enum GizmoTransformError3d {
    #[error(transparent)]
    Component(#[from] SceneComponentError),
    #[error(transparent)]
    Editor(#[from] EditorError),
    #[error("parent {0} has no invertible 3D world transform")]
    InvalidParent(EntityUuid),
    #[error("the gizmo delta is invalid for the current tool")]
    InvalidDelta,
    #[error("the 3D transform for entity {0} is outside the supported range")]
    InvalidTransform(EntityUuid),
}

impl From<ComponentCodecError> for GizmoTransformError3d {
    fn from(error: ComponentCodecError) -> Self {
        Self::Editor(error.into())
    }
}

/// The selection and authored transforms held by one active editor gesture.
#[derive(Debug)]
#[must_use = "commit or cancel the selection gesture"]
pub struct GizmoSelection3d {
    gizmo: Gizmo3d,
    lease: GizmoLease,
    component: ComponentTypeId,
    version: ComponentSchemaVersion,
    targets: Vec<TransformTarget>,
}

#[derive(Debug)]
struct TransformTarget {
    entity: EntityUuid,
    original: Option<Transform3d>,
    current: Option<Transform3d>,
    parent_world: Affine3A,
}

impl GizmoSelection3d {
    /// Starts a gesture on the selected hierarchy roots. Selected descendants follow their
    /// edited ancestor once. `parent_world` looks up the captured world affine of each root's
    /// immediate parent by that parent's UUID, including transform pass-through nodes.
    /// Parent affines from a runtime scene can be read with `GlobalTransform3d::affine`.
    /// An empty selection returns `None` and leaves the session idle.
    pub fn begin(
        session: &mut EditorSession,
        gizmo: Gizmo3d,
        parent_world: impl Fn(EntityUuid) -> Option<Affine3A>,
    ) -> Result<Option<Self>, GizmoTransformError3d> {
        session.poll_gizmo_lease();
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
            let original = row.typed::<Transform3d>()?;
            if original.is_none() && session.is_inherited_entity(entity) {
                return Err(EditorError::InheritedPrefabChild.into());
            }
            if original.is_some_and(|transform| !finite_transform(transform)) {
                return Err(GizmoTransformError3d::InvalidTransform(entity));
            }
            let parent_world = match row.parent {
                None => Affine3A::IDENTITY,
                Some(parent) => parent_world(parent)
                    .filter(|affine| invertible_parent(*affine))
                    .ok_or(GizmoTransformError3d::InvalidParent(parent))?,
            };
            targets.push(TransformTarget {
                entity,
                original,
                current: original,
                parent_world,
            });
        }
        let component = ComponentTypeId::new(Transform3d::COMPONENT_ID);
        session.registry().editable(&component)?;
        let version = Transform3d::type_schema()?.version();
        let lease = session.begin_gizmo_gesture(targets.iter().map(|target| target.entity))?;
        Ok(Some(Self {
            gizmo,
            lease,
            component,
            version,
            targets,
        }))
    }

    #[must_use]
    pub const fn gizmo(&self) -> Gizmo3d {
        self.gizmo
    }

    /// Applies a cumulative delta against the press snapshot. The captured inverse parent
    /// affine maps world motion to each local translation. Rotation and scale work about the
    /// shared pivot. When their conjugated local basis has shear, orthogonalization keeps the
    /// first transformed axis and the perpendicular components of the others in X, Y, Z order.
    /// Axes with zero authored scale are considered last. The fit preserves the translation
    /// and the starting scale signs, and stores the representable rotation and diagonal scale.
    pub fn apply(
        &mut self,
        session: &mut EditorSession,
        delta: GizmoDelta3d,
    ) -> Result<bool, GizmoTransformError3d> {
        let owner = self.lease.gesture();
        if !session.owns_gesture(owner) {
            return Err(EditorError::StaleGesture.into());
        }
        let mut edits = Vec::new();
        let mut updated = Vec::new();
        self.for_each_transform(delta, |target, transform| {
            if transform == target.current {
                return Ok(());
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
            updated.push((target.entity, transform));
            Ok(())
        })?;
        if edits.is_empty() {
            return Ok(false);
        }
        let changed = session.apply_gesture(owner, EditorCommand::Batch(edits))?;
        let mut updated = updated.into_iter().peekable();
        for target in &mut self.targets {
            if let Some(&(entity, transform)) = updated.peek()
                && entity == target.entity
            {
                target.current = transform;
                updated.next();
            }
        }
        Ok(changed)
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

    fn for_each_transform(
        &self,
        delta: GizmoDelta3d,
        mut visit: impl FnMut(
            &TransformTarget,
            Option<Transform3d>,
        ) -> Result<(), GizmoTransformError3d>,
    ) -> Result<(), GizmoTransformError3d> {
        let identity = Mat3::IDENTITY.as_dmat3();
        let mut linear = identity;
        let mut movement = Vec3::ZERO.as_dvec3();
        let mut uniform_scale = Some(1.0_f64);
        match (self.gizmo.mode(), delta) {
            (GizmoMode3d::Translate, GizmoDelta3d::Translation(offset)) if offset.is_finite() => {
                movement = offset.as_dvec3();
            }
            (GizmoMode3d::Rotate, GizmoDelta3d::Rotation { axis, radians })
                if radians.is_finite() =>
            {
                let axis = axis
                    .as_dvec3()
                    .try_normalize()
                    .ok_or(GizmoTransformError3d::InvalidDelta)?;
                let radians = radians % TAU;
                if radians != 0.0 {
                    let (sin, cos) = radians.sin_cos();
                    for vector in [&mut linear.x_axis, &mut linear.y_axis, &mut linear.z_axis] {
                        *vector = *vector * cos
                            + axis.cross(*vector) * sin
                            + axis * (axis.dot(*vector) * (1.0 - cos));
                    }
                    uniform_scale = None;
                }
            }
            (GizmoMode3d::Scale, GizmoDelta3d::Scale(factors))
                if factors.is_finite() && factors.cmpgt(Vec3::ZERO).all() =>
            {
                let factors = factors.as_dvec3();
                if factors.x == factors.y && factors.y == factors.z {
                    linear *= factors.x;
                    uniform_scale = Some(factors.x);
                } else {
                    let basis = self.gizmo.rotation().as_dquat().normalize();
                    let inverse = basis.conjugate();
                    for vector in [&mut linear.x_axis, &mut linear.y_axis, &mut linear.z_axis] {
                        *vector = basis * ((inverse * *vector) * factors);
                    }
                    uniform_scale = None;
                }
            }
            _ => return Err(GizmoTransformError3d::InvalidDelta),
        }
        let linear_delta = linear - identity;
        let pivot = self.gizmo.pivot().as_dvec3();
        for target in &self.targets {
            let original = target.original.unwrap_or_default();
            let parent = target.parent_world.as_daffine3();
            let inverse_parent = parent.matrix3.inverse();
            let local_origin = original.translation.as_dvec3();
            let offset = parent.matrix3 * local_origin + (parent.translation - pivot);
            let local_movement = inverse_parent * (movement + linear_delta * offset);
            let mut transform = Transform3d {
                translation: (local_origin + local_movement).as_vec3(),
                ..original
            };
            let invalid = || GizmoTransformError3d::InvalidTransform(target.entity);
            if let Some(factor) = uniform_scale {
                transform.scale = (original.scale.as_dvec3() * factor).as_vec3();
            } else {
                let axes = inverse_parent * linear * parent.matrix3;
                let original_orientation = original.orientation();
                let orientation = original_orientation.as_dquat().normalize();
                let basis = [identity.x_axis, identity.y_axis, identity.z_axis]
                    .map(|axis| axes * (orientation * axis));
                let mut order = [0, 1, 2];
                order.sort_by_key(|&axis| original.scale[axis] == 0.0);
                let [first, second, third] = order;
                let first_axis = basis[first].try_normalize().ok_or_else(invalid)?;
                let cross = first_axis
                    .cross(basis[second])
                    .try_normalize()
                    .ok_or_else(invalid)?;
                let handedness = if (first + 1) % 3 == second { 1.0 } else { -1.0 };
                let mut rotation = basis;
                rotation[first] = first_axis;
                rotation[third] = cross * handedness;
                rotation[second] = cross.cross(first_axis);
                let mut scale = original.scale.as_dvec3();
                for (index, (axis, transformed)) in rotation.into_iter().zip(basis).enumerate() {
                    let factor = axis.dot(transformed);
                    if !factor.is_finite() || factor <= 0.0 {
                        return Err(invalid());
                    }
                    scale[index] *= factor;
                }
                let [x, y, z] = rotation.map(|axis| axis.as_vec3());
                transform.rotation = Quat::from_mat3(&Mat3::from_cols(x, y, z)).normalize();
                if transform.rotation.dot(original_orientation) < 0.0 {
                    transform.rotation = -transform.rotation;
                }
                transform.scale = scale.as_vec3();
            }
            if !finite_transform(transform)
                || (original.scale.cmpne(Vec3::ZERO) & transform.scale.cmpeq(Vec3::ZERO)).any()
            {
                return Err(invalid());
            }
            let transform = if transform == original {
                target.original
            } else {
                Some(transform)
            };
            visit(target, transform)?;
        }
        Ok(())
    }
}

fn finite_transform(transform: Transform3d) -> bool {
    transform.translation.is_finite()
        && transform.rotation.is_finite()
        && transform.scale.is_finite()
}

fn invertible_parent(parent: Affine3A) -> bool {
    if !parent.is_finite() {
        return false;
    }
    let basis = parent.as_daffine3().matrix3;
    let scale = basis.x_axis.length() * basis.y_axis.length() * basis.z_axis.length();
    basis.determinant().abs() > scale * 1e-12
}
