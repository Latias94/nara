use bevy_ecs::{
    component::Component,
    entity::EntityHashMap,
    prelude::{Entity, Query},
};
use rapier3d::prelude::{
    GenericJoint, GenericJointBuilder, ImpulseJointHandle, InteractionGroups, JointAxesMask,
    JointAxis, PhysicsWorld, RigidBodyHandle,
};

use crate::{PhysicsError, PhysicsPose3d};

/// The degrees of freedom allowed between two joint frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum JointKind3d {
    /// No relative movement between the frames.
    #[default]
    Fixed,
    /// Free rotation about a shared anchor.
    Spherical,
    /// Rotation about the frames' local X axes, with optional angular limits in radians.
    Revolute { limits: Option<[f32; 2]> },
    /// Translation along the frames' local X axes, with optional limits in scene units.
    Prismatic { limits: Option<[f32; 2]> },
}

/// An impulse joint between two bodies in the same fixed physics world.
///
/// Spawn this on its own entity or put it on a body. Each frame is expressed in its
/// corresponding body's local space, in scene units and without visual scale. A joint takes
/// effect when both bodies are available. Removing either body or this component retires it.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct Joint3d {
    pub first: Entity,
    pub second: Entity,
    pub first_frame: PhysicsPose3d,
    pub second_frame: PhysicsPose3d,
    pub kind: JointKind3d,
    /// Allow the joint's bodies to generate solid contacts with each other. Defaults to false.
    pub contacts_enabled: bool,
}

impl Joint3d {
    #[must_use]
    pub const fn new(first: Entity, second: Entity, kind: JointKind3d) -> Self {
        Self {
            first,
            second,
            first_frame: PhysicsPose3d::IDENTITY,
            second_frame: PhysicsPose3d::IDENTITY,
            kind,
            contacts_enabled: false,
        }
    }

    fn native(self) -> Result<GenericJoint, PhysicsError> {
        let (axes, limited_axis) = match self.kind {
            JointKind3d::Fixed => (JointAxesMask::LOCKED_FIXED_AXES, None),
            JointKind3d::Spherical => (JointAxesMask::LOCKED_SPHERICAL_AXES, None),
            JointKind3d::Revolute { limits } => (
                JointAxesMask::LOCKED_REVOLUTE_AXES,
                limits.map(|limits| (JointAxis::AngX, limits)),
            ),
            JointKind3d::Prismatic { limits } => (
                JointAxesMask::LOCKED_PRISMATIC_AXES,
                limits.map(|limits| (JointAxis::LinX, limits)),
            ),
        };
        let mut joint = GenericJointBuilder::new(axes)
            .local_frame1(
                self.first_frame
                    .native()
                    .map_err(|_| PhysicsError::InvalidJoint)?,
            )
            .local_frame2(
                self.second_frame
                    .native()
                    .map_err(|_| PhysicsError::InvalidJoint)?,
            )
            .contacts_enabled(self.contacts_enabled);
        if let Some((axis, [min, max])) = limited_axis {
            if !min.is_finite() || !max.is_finite() || min > max {
                return Err(PhysicsError::InvalidJoint);
            }
            joint = joint.limits(axis, [min, max]);
        }
        Ok(joint.build())
    }
}

struct JointEntry {
    handle: ImpulseJointHandle,
    spec: Joint3d,
}

#[derive(Default)]
pub(super) struct JointState {
    entries: EntityHashMap<JointEntry>,
    errors: EntityHashMap<PhysicsError>,
    retired: Vec<Entity>,
    pending: Vec<(Entity, Joint3d)>,
}

impl JointState {
    pub(super) fn contains(&self, entity: Entity) -> bool {
        self.entries.contains_key(&entity)
    }

    pub(super) fn error(&self, entity: Entity) -> Option<PhysicsError> {
        self.errors.get(&entity).copied()
    }

    pub(super) fn synchronize(
        &mut self,
        native: &mut PhysicsWorld,
        joints: &Query<(Entity, &Joint3d)>,
        body_handle: impl Fn(Entity) -> Option<RigidBodyHandle>,
    ) {
        self.errors.clear();
        self.retired.extend(
            self.entries
                .keys()
                .copied()
                .filter(|&entity| !joints.contains(entity)),
        );
        for (entity, &joint) in joints {
            if let Some(entry) = self.entries.get(&entity) {
                if entry.spec == joint && native.impulse_joints.contains(entry.handle) {
                    continue;
                }
                self.retired.push(entity);
            }
            self.pending.push((entity, joint));
        }
        let order = |entity: Entity| (entity.index_u32(), entity.to_bits());
        self.retired.sort_unstable_by_key(|&entity| order(entity));
        for entity in self.retired.drain(..) {
            if let Some(entry) = self.entries.remove(&entity) {
                remove_joint(native, entry.handle);
            }
        }
        self.pending
            .sort_unstable_by_key(|&(entity, _)| order(entity));
        for (entity, joint) in self.pending.drain(..) {
            match insert_joint(native, joint, &body_handle) {
                Ok(entry) => {
                    self.entries.insert(entity, entry);
                }
                Err(error) => {
                    self.errors.insert(entity, error);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn handle(&self, entity: Entity) -> Option<ImpulseJointHandle> {
        self.entries.get(&entity).map(|entry| entry.handle)
    }
}

fn insert_joint(
    native: &mut PhysicsWorld,
    spec: Joint3d,
    body_handle: impl Fn(Entity) -> Option<RigidBodyHandle>,
) -> Result<JointEntry, PhysicsError> {
    if spec.first == spec.second {
        return Err(PhysicsError::JointSameBody);
    }
    let first = body_handle(spec.first).ok_or(PhysicsError::JointBodyUnavailable(spec.first))?;
    let second = body_handle(spec.second).ok_or(PhysicsError::JointBodyUnavailable(spec.second))?;
    let handle = native.insert_impulse_joint(first, second, spec.native()?);
    if !spec.contacts_enabled {
        refresh_contacts(native, first);
    }
    Ok(JointEntry { handle, spec })
}

fn remove_joint(native: &mut PhysicsWorld, handle: ImpulseJointHandle) {
    let Some(joint) = native.impulse_joints.get(handle) else {
        return;
    };
    let refresh = (!joint.data.contacts_enabled()).then(|| joint.body1());
    native.remove_impulse_joint(handle);
    if let Some(body) = refresh {
        refresh_contacts(native, body);
    }
}

fn refresh_contacts(native: &mut PhysicsWorld, body: RigidBodyHandle) {
    // Contact recycling skips pairs with only position changes; marking GROUPS forces the narrow
    // phase to re-evaluate joint contact filtering on existing pairs.
    for &handle in native.bodies[body].colliders() {
        let collider = &mut native.colliders[handle];
        let groups = collider.collision_groups();
        let toggled = InteractionGroups::new(!groups.memberships, groups.filter, groups.test_mode);
        collider.set_collision_groups(toggled);
        collider.set_collision_groups(groups);
    }
}
