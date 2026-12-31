use nara_scene::EntityIdentity;
#[cfg(feature = "rapier")]
use nara_scene::EntityOrderKey;

#[cfg(feature = "rapier")]
use nara_core::Quat;
use nara_core::Vec3;
#[cfg(feature = "rapier")]
use nara_ecs::EntityHashMap;
use nara_ecs::{Component, Entity, Query};
#[cfg(feature = "rapier")]
use rapier3d::math::Rotation;
#[cfg(feature = "rapier")]
use rapier3d::prelude::{
    GenericJoint, ImpulseJointHandle, InteractionGroups, JointAxesMask, JointAxis, PhysicsWorld,
    RigidBodyHandle, SpringJoint,
};

use crate::PhysicsPose3d;
#[cfg(feature = "rapier")]
use crate::{
    PhysicsError3d, nonnegative_finite, positive_finite, simulation::registration_order,
    unit_vector,
};

/// The degrees of freedom allowed between two joint frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum JointKind3d {
    /// No relative movement between the frames.
    #[default]
    Fixed,
    /// Rotation about a shared anchor, optionally bounded by a swing cone.
    Spherical,
    /// Rotation about the frames' local X axes, with optional angular limits in radians.
    Revolute { limits: Option<[f32; 2]> },
    /// Translation along the frames' local X axes, with optional limits in scene units.
    Prismatic { limits: Option<[f32; 2]> },
    /// Pulls or pushes the anchors toward a rest distance.
    Spring {
        rest_length: f32,
        stiffness: f32,
        damping: f32,
    },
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
    /// Hinge, slider, or spherical twist axis expressed in each local joint frame.
    pub local_axis: Vec3,
    /// Maximum spherical swing angle about `local_axis`, in radians. Twist remains free.
    pub cone_limit: Option<f32>,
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
            local_axis: Vec3::X,
            cone_limit: None,
            contacts_enabled: false,
        }
    }

    /// Sets the frame in each body's local space.
    #[must_use]
    pub const fn with_frames(mut self, first: PhysicsPose3d, second: PhysicsPose3d) -> Self {
        self.first_frame = first;
        self.second_frame = second;
        self
    }

    /// Sets the local anchor positions while preserving the frame rotations.
    #[must_use]
    pub const fn with_anchors(mut self, first: Vec3, second: Vec3) -> Self {
        self.first_frame.translation = first;
        self.second_frame.translation = second;
        self
    }

    /// Configures an axis relative to both local joint frames.
    #[must_use]
    pub const fn with_axis(mut self, axis: Vec3) -> Self {
        self.local_axis = axis;
        self
    }

    /// Configures a spherical joint's maximum swing angle in `[0, π]` radians.
    #[must_use]
    pub const fn with_cone_limit(mut self, angle: f32) -> Self {
        self.cone_limit = Some(angle);
        self
    }

    #[cfg(feature = "rapier")]
    fn native(self, motor: Option<JointMotor3d>) -> Result<GenericJoint, PhysicsError3d> {
        let mut joint = match self.kind {
            JointKind3d::Fixed => GenericJoint::new(JointAxesMask::LOCKED_FIXED_AXES),
            JointKind3d::Spherical => GenericJoint::new(JointAxesMask::LOCKED_SPHERICAL_AXES),
            JointKind3d::Revolute { .. } => GenericJoint::new(JointAxesMask::LOCKED_REVOLUTE_AXES),
            JointKind3d::Prismatic { .. } => {
                GenericJoint::new(JointAxesMask::LOCKED_PRISMATIC_AXES)
            }
            JointKind3d::Spring {
                rest_length,
                stiffness,
                damping,
            } if positive_finite(rest_length)
                && positive_finite(stiffness)
                && nonnegative_finite(damping) =>
            {
                SpringJoint::new(rest_length, stiffness, damping).data
            }
            JointKind3d::Spring { .. } => return Err(PhysicsError3d::InvalidJoint),
        };
        let (axis, limits) = match self.kind {
            JointKind3d::Revolute { limits } => (Some(JointAxis::AngX), limits),
            JointKind3d::Prismatic { limits } => (Some(JointAxis::LinX), limits),
            JointKind3d::Spherical => (Some(JointAxis::AngX), None),
            _ => (None, None),
        };
        let local_axis = unit_vector(self.local_axis).ok_or(PhysicsError3d::InvalidJoint)?;
        let alignment =
            Rotation::from_array(Quat::from_rotation_arc(Vec3::X, local_axis).to_array());
        let frame = |pose: PhysicsPose3d| {
            let mut pose = pose.native().map_err(|_| PhysicsError3d::InvalidJoint)?;
            if axis.is_some() {
                pose.rotation *= alignment;
            }
            Ok(pose)
        };
        joint
            .set_local_frame1(frame(self.first_frame)?)
            .set_local_frame2(frame(self.second_frame)?)
            .set_contacts_enabled(self.contacts_enabled);
        if let Some(axis) = axis
            && let Some([min, max]) = limits
        {
            if !min.is_finite() || !max.is_finite() || min > max {
                return Err(PhysicsError3d::InvalidJoint);
            }
            joint.set_limits(axis, [min, max]);
        }
        if let Some(angle) = self.cone_limit {
            if self.kind != JointKind3d::Spherical || !(0.0..=std::f32::consts::PI).contains(&angle)
            {
                return Err(PhysicsError3d::InvalidJoint);
            }
            joint.coupled_axes = JointAxesMask::ANG_Y | JointAxesMask::ANG_Z;
            joint.set_limits(JointAxis::AngY, [0.0, angle]);
        }
        if let Some(motor) = motor {
            motor.apply(&mut joint, axis.ok_or(PhysicsError3d::InvalidJoint)?)?;
        }
        Ok(joint)
    }
}

/// Optional motor on a revolute, prismatic, or spherical joint's owner. Its axis follows
/// [`Joint3d::local_axis`]. Targets use scene units or radians and their rates per second.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct JointMotor3d {
    pub target_pos: f32,
    pub target_vel: f32,
    pub stiffness: f32,
    pub damping: f32,
    pub max_force: f32,
}

#[cfg(feature = "rapier")]
impl JointMotor3d {
    fn apply(self, joint: &mut GenericJoint, axis: JointAxis) -> Result<(), PhysicsError3d> {
        if !self.target_pos.is_finite()
            || !self.target_vel.is_finite()
            || ![self.stiffness, self.damping, self.max_force]
                .into_iter()
                .all(nonnegative_finite)
        {
            return Err(PhysicsError3d::InvalidJoint);
        }
        joint
            .set_motor(
                axis,
                self.target_pos,
                self.target_vel,
                self.stiffness,
                self.damping,
            )
            .set_motor_max_force(axis, self.max_force);
        Ok(())
    }
}

pub(crate) type JointInputs<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Joint3d,
        Option<&'static JointMotor3d>,
        Option<&'static EntityIdentity>,
    ),
>;

#[cfg(feature = "rapier")]
#[derive(Clone)]
struct JointEntry {
    order: EntityOrderKey,
    handle: ImpulseJointHandle,
    spec: Joint3d,
    motor: Option<JointMotor3d>,
}

#[cfg(feature = "rapier")]
#[derive(Clone, Default)]
pub(crate) struct JointState {
    entries: EntityHashMap<JointEntry>,
    errors: EntityHashMap<PhysicsError3d>,
    retired: Vec<Entity>,
    pending: Vec<(EntityOrderKey, Entity, Joint3d, Option<JointMotor3d>)>,
}

#[cfg(feature = "rapier")]
impl JointState {
    #[cfg(feature = "debug-draw")]
    pub(crate) fn ordered_handles(&self) -> impl Iterator<Item = ImpulseJointHandle> {
        let mut joints: Vec<_> = self.entries.iter().collect();
        joints.sort_unstable_by_key(|&(&owner, j)| (j.order, owner));
        joints.into_iter().map(|(_, j)| j.handle)
    }

    pub(crate) fn contains(&self, entity: Entity) -> bool {
        self.entries.contains_key(&entity)
    }

    pub(crate) fn error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.errors.get(&entity).copied()
    }

    pub(crate) fn synchronize(
        &mut self,
        native: &mut PhysicsWorld,
        joints: &JointInputs,
        body_handle: impl Fn(Entity) -> Option<RigidBodyHandle>,
    ) {
        self.errors.clear();
        self.retired.extend(
            self.entries
                .keys()
                .copied()
                .filter(|&entity| !joints.contains(entity)),
        );
        for (entity, &joint, motor, identity) in joints {
            let order = EntityOrderKey::new(entity, identity);
            let motor = motor.copied();
            if let Some(entry) = self.entries.get_mut(&entity) {
                if entry.spec == joint
                    && entry.motor == motor
                    && native.impulse_joints.contains(entry.handle)
                {
                    entry.order = order;
                    continue;
                }
                self.retired.push(entity);
            }
            self.pending.push((order, entity, joint, motor));
        }
        self.retired
            .sort_unstable_by_key(|entity| registration_order(self.entries[entity].order));
        for entity in self.retired.drain(..) {
            if let Some(entry) = self.entries.remove(&entity) {
                remove_joint(native, entry.handle);
            }
        }
        self.pending
            .sort_unstable_by_key(|&(order, _, _, _)| registration_order(order));
        for (order, entity, joint, motor) in self.pending.drain(..) {
            match insert_joint(native, order, joint, motor, &body_handle) {
                Ok(entry) => {
                    self.entries.insert(entity, entry);
                }
                Err(error) => {
                    self.errors.insert(entity, error);
                }
            }
        }
    }

    pub(crate) fn committed(&self, entity: Entity) -> Option<(Joint3d, Option<JointMotor3d>)> {
        self.entries
            .get(&entity)
            .map(|entry| (entry.spec, entry.motor))
    }
    pub(crate) fn handle(&self, entity: Entity) -> Option<ImpulseJointHandle> {
        self.entries.get(&entity).map(|entry| entry.handle)
    }
}

#[cfg(feature = "rapier")]
fn insert_joint(
    native: &mut PhysicsWorld,
    order: EntityOrderKey,
    spec: Joint3d,
    motor: Option<JointMotor3d>,
    body_handle: impl Fn(Entity) -> Option<RigidBodyHandle>,
) -> Result<JointEntry, PhysicsError3d> {
    if spec.first == spec.second {
        return Err(PhysicsError3d::JointSameBody);
    }
    let first = body_handle(spec.first).ok_or(PhysicsError3d::JointBodyUnavailable(spec.first))?;
    let second =
        body_handle(spec.second).ok_or(PhysicsError3d::JointBodyUnavailable(spec.second))?;
    let handle = native.insert_impulse_joint(first, second, spec.native(motor)?);
    if !spec.contacts_enabled {
        refresh_contacts(native, first);
    }
    Ok(JointEntry {
        order,
        handle,
        spec,
        motor,
    })
}

#[cfg(feature = "rapier")]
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

#[cfg(feature = "rapier")]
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
