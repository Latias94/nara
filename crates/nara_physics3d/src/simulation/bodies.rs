#[cfg(feature = "rapier")]
use std::sync::Arc;

#[cfg(feature = "rapier")]
use nara_core::Mat3;
#[cfg(feature = "rapier")]
use nara_ecs::DetectChanges;
use nara_ecs::{
    Entity, EntityHashSet, Has, Or, Ref, With,
    bevy_ecs::{self, query::QueryData},
};
#[cfg(feature = "rapier")]
use nara_physics::{PhysicsInterpolation, RigidBodyMode};
#[cfg(feature = "rapier")]
use nara_scene::EntityOrderKey;
use nara_scene::{
    EntityIdentity,
    components::MeshCollider3d,
    spatial::{ChildOf, GlobalTransform, Transform},
};
#[cfg(feature = "rapier")]
use rapier3d::{
    math::Pose,
    prelude::{
        ActiveCollisionTypes, ActiveEvents, ColliderBuilder, ColliderHandle, ColliderSet,
        InteractionGroups, PhysicsWorld, RigidBodyBuilder, RigidBodyHandle, RigidBodyType,
        SharedShape,
    },
};

use crate::{
    Ccd3d, Collider3d, ColliderOffset3d, CollisionGroups3d, CompoundCollider3d, MassProperties3d,
    PhysicsError3d, PhysicsMaterial, PhysicsPose3d, RigidBody3d, Sensor3d, Sleeping3d, Teleport3d,
    dynamics::DynamicsInput,
};
#[cfg(feature = "rapier")]
use crate::{
    collider::{collider_from_mesh, native_groups, validate_shape_pose},
    dynamics::ConsumedImpulses,
};

use super::hierarchy::{HierarchyPosition, SpatialAncestors, composed_pose};
#[cfg(feature = "rapier")]
use super::{ColliderSpec, interpolation::PreviousPhysicsPose3d};
#[cfg(feature = "rapier")]
use crate::backend::rapier::{BodyCollider, BodyEntry, RapierWorld3d};

#[derive(QueryData)]
pub(crate) struct BodyInput {
    pub(crate) entity: Entity,
    pub(crate) identity: Option<&'static EntityIdentity>,
    pub(crate) local: &'static Transform,
    pub(crate) global: &'static GlobalTransform,
    pub(crate) parent: Option<&'static ChildOf>,
    pub(crate) kind: Option<&'static RigidBody3d>,
    pub(crate) collider: Option<Ref<'static, Collider3d>>,
    pub(crate) compound: Option<Ref<'static, CompoundCollider3d>>,
    pub(crate) offset: Option<&'static ColliderOffset3d>,
    pub(crate) sleeping: Option<&'static Sleeping3d>,
    pub(crate) mesh_collider: Option<Ref<'static, MeshCollider3d>>,
    pub(crate) groups: Option<&'static CollisionGroups3d>,
    pub(crate) material: Option<&'static PhysicsMaterial>,
    pub(crate) mass: Option<&'static MassProperties3d>,
    pub(crate) interpolation: Option<&'static nara_physics::PhysicsInterpolation>,
    pub(crate) dynamics: DynamicsInput,
    pub(crate) ccd: Has<Ccd3d>,
    pub(crate) sensor: Has<Sensor3d>,
    pub(crate) teleport: Has<Teleport3d>,
}

pub(crate) type BodyFilter = Or<(
    With<RigidBody3d>,
    With<Collider3d>,
    With<CompoundCollider3d>,
    With<MeshCollider3d>,
)>;

impl BodyInputItem<'_, '_> {
    pub(crate) fn authored_pose(
        &self,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
    ) -> Result<(PhysicsPose3d, Option<HierarchyPosition>), PhysicsError3d> {
        let Some(parent) = self.parent else {
            return Ok((
                PhysicsPose3d::new(self.local.translation, self.local.rotation),
                None,
            ));
        };
        // Compose authored orientations so scale, shear, and collapsed visual axes are irrelevant.
        let (rotation, position) =
            composed_pose(self.entity, self.local, Some(parent), ancestors, visited)?;
        Ok((
            PhysicsPose3d::new(position.rounded(), rotation),
            Some(position),
        ))
    }
}

#[cfg(feature = "rapier")]
impl RapierWorld3d {
    pub(crate) fn synchronize(
        &mut self,
        input: BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
        default_mode: PhysicsInterpolation,
    ) -> Result<ConsumedImpulses, PhysicsError3d> {
        let entity = input.entity;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if input.parent.is_some() && motion.requires_root() {
            return Err(if motion == RigidBodyMode::Dynamic {
                PhysicsError3d::ParentedDynamic
            } else {
                PhysicsError3d::ParentedVelocityKinematic
            });
        }
        let body_type = match motion {
            RigidBodyMode::Static => RigidBodyType::Fixed,
            RigidBodyMode::KinematicPosition => RigidBodyType::KinematicPositionBased,
            RigidBodyMode::KinematicVelocity => RigidBodyType::KinematicVelocityBased,
            RigidBodyMode::Dynamic => RigidBodyType::Dynamic,
        };
        if body_type.is_dynamic()
            && input
                .collider
                .as_deref()
                .is_some_and(Collider3d::is_concave)
        {
            return Err(PhysicsError3d::ConcaveDynamicCollider);
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(PhysicsError3d::ConflictingColliders);
        }
        let generated = input
            .mesh_collider
            .as_ref()
            .filter(|_| input.collider.is_none() && input.compound.is_none());
        if body_type.is_dynamic() && generated.is_some() {
            return Err(PhysicsError3d::DynamicMeshCollider);
        }
        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        let offset = input.offset.copied().unwrap_or_default().0.native()?;
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(PhysicsError3d::InvalidMaterial);
        }
        let settings = ColliderSettings {
            sensor: input.sensor,
            groups: native_groups(input.groups.copied().unwrap_or_default()),
            material,
        };

        let prior = self.bodies.get(&entity);
        let prior_body = prior.map(|entry| &self.native.bodies[entry.handle]);
        let local = PhysicsPose3d::from_transform(input.local);
        let source = nara_physics::PoseSource::resolve(
            input.teleport,
            prior.is_some_and(|entry| Some(local) == entry.pose.character_target),
            prior.is_some_and(|entry| local != entry.pose.current),
        );
        let edited = source == nara_physics::PoseSource::ExternalEdit;
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        let reposition = motion.should_reposition(edited, input.teleport, mode);
        let (pose, parented_position) = match prior_body {
            Some(body)
                if body.body_type() == body_type
                    && (body.is_dynamic() || velocity_driven)
                    && !reposition =>
            {
                (*body.position(), None)
            }
            _ => {
                let (pose, position) = input.authored_pose(ancestors, visited)?;
                (pose.native()?, position)
            }
        };

        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let has_collider =
            input.collider.is_some() || input.compound.is_some() || generated.is_some();
        let replacement = if let Some(spec) = input.collider.as_ref() {
            let unchanged = !self.reconcile_ecs && !spec.is_changed();
            if prior_collider.is_some_and(|entry| {
                entry.mesh_residual.is_none()
                    && matches!(&entry.spec, ColliderSpec::Primitive(previous) if unchanged || previous == &**spec)
            }) {
                None
            } else {
                Some((
                    ColliderSpec::Primitive((**spec).clone()),
                    spec.native_shape()?,
                    Pose::IDENTITY,
                    None,
                ))
            }
        } else if let Some(spec) = input.compound.as_ref() {
            let unchanged = !self.reconcile_ecs && !spec.is_changed();
            if prior_collider.is_some_and(|entry| {
                matches!(&entry.spec, ColliderSpec::Compound(previous) if unchanged || previous == &**spec)
            }) {
                None
            } else {
                Some((
                    ColliderSpec::Compound((**spec).clone()),
                    spec.inner.0.rapier.clone(),
                    Pose::IDENTITY,
                    None,
                ))
            }
        } else if let Some(mesh) = generated {
            let pose_rotation = PhysicsPose3d::from_native(&pose).rotation;
            let residual = Mat3::from_quat(pose_rotation.conjugate())
                * Mat3::from(input.global.affine().matrix3);
            let unchanged = prior_collider.is_some_and(|collider| {
                collider
                    .mesh_residual
                    .is_some_and(|previous| previous.abs_diff_eq(residual, 1.0e-6))
                    && collider.mesh_source.as_ref().is_some_and(|previous| {
                        previous.mode == mesh.mode && Arc::ptr_eq(&previous.mesh, &mesh.mesh)
                    })
            });
            if unchanged {
                None
            } else {
                let (spec, base_offset) = collider_from_mesh(mesh, residual)?;
                let shape = spec.native_shape()?;
                Some((
                    ColliderSpec::Primitive(spec),
                    shape,
                    base_offset,
                    Some(residual),
                ))
            }
        } else {
            None
        };
        let base_offset = replacement
            .as_ref()
            .map(|(_, _, base, _)| *base)
            .or_else(|| prior_collider.map(|entry| entry.base_offset))
            .unwrap_or(Pose::IDENTITY);
        let local_pose = offset * base_offset;
        if let Some((_, shape, _, _)) = &replacement {
            validate_shape_pose(shape, &(pose * local_pose))?;
        } else if has_collider && let Some(prior_collider) = prior_collider {
            let collider = &self.native.colliders[prior_collider.handle];
            if collider.position_wrt_parent() != Some(&local_pose)
                || prior_body.is_some_and(|body| body.position() != &pose)
            {
                validate_shape_pose(collider.shared_shape(), &(pose * local_pose))?;
            }
        }

        let order = EntityOrderKey::new(entity, input.identity);
        let entry = self.bodies.entry(entity).or_insert_with(|| BodyEntry {
            handle: self.native.insert_body(
                RigidBodyBuilder::new(body_type)
                    .pose(pose)
                    .user_data(entity.to_bits().into()),
            ),
            collider: None,
            pose: PreviousPhysicsPose3d::new(local),
            order,
            parented_position,
            transform_written: None,
            velocity_written: None,
            sleeping_written: None,
            last_velocity: None,
            sleeping: None,
        });
        entry.order = order;
        entry.parented_position = parented_position;
        let body = &self.native.bodies[entry.handle];
        let type_changed = body.body_type() != body_type;
        entry.pose.snap |= edited || type_changed || input.teleport;
        entry.pose.character_target = None;
        if velocity_driven {
            self.velocity_kinematics.insert(entity);
        } else {
            self.velocity_kinematics.remove(&entity);
        }
        if type_changed || reposition {
            let body = &mut self.native.bodies[entry.handle];
            body.set_body_type(body_type, true);
            body.set_position(pose, true);
        } else if body_type == RigidBodyType::KinematicPositionBased
            && body.next_position() != &pose
        {
            self.native.bodies[entry.handle].set_next_kinematic_position(pose);
        } else if body.is_fixed() && body.position() != &pose {
            self.native.bodies[entry.handle].set_position(pose, false);
        }
        let ccd_enabled = body_type.is_dynamic() && input.ccd;
        if self.native.bodies[entry.handle].is_ccd_enabled() != ccd_enabled {
            self.native.bodies[entry.handle].enable_ccd(ccd_enabled);
        }

        let shape_changed = replacement.is_some();
        let mut mass_changed = type_changed || shape_changed;
        if let Some((spec, shape, base_offset, mesh_residual)) = replacement {
            let handle = if let Some(collider) = &entry.collider {
                self.native.colliders[collider.handle].set_shape(shape);
                collider.handle
            } else {
                let handle =
                    settings.insert(&mut self.native, entity, entry.handle, shape, local_pose);
                self.collider_entities.insert(handle, entity);
                handle
            };
            entry.collider = Some(BodyCollider {
                spec,
                handle,
                mesh_residual,
                mesh_source: generated.map(|mesh| (**mesh).clone()),
                base_offset,
                mass: None,
            });
        } else if !has_collider && let Some(collider) = entry.collider.take() {
            self.native.remove_collider(collider.handle);
            self.removed_colliders.push(collider.handle);
            mass_changed = true;
        }
        if let Some(collider) = &mut entry.collider {
            settings.update(&mut self.native.colliders, collider.handle);
            let native = &mut self.native.colliders[collider.handle];
            if shape_changed || type_changed {
                let mut hooks = native.active_hooks();
                hooks.set(
                    rapier3d::prelude::ActiveHooks::MODIFY_SOLVER_CONTACTS,
                    body_type.is_fixed()
                        && matches!(&collider.spec, ColliderSpec::Compound(parts)
                            if parts
                                .parts()
                                .iter()
                                .any(|(_, shape)| matches!(shape, Collider3d::Cuboid { .. }))),
                );
                native.set_active_hooks(hooks);
            }
            let offset_changed = native.position_wrt_parent() != Some(&local_pose);
            if offset_changed {
                native.set_position_wrt_parent(local_pose);
                mass_changed = true;
            }
            if body_type.is_dynamic()
                && (shape_changed || type_changed || reposition || offset_changed)
            {
                self.areas.moved_colliders.push(collider.handle);
            }
            mass_changed |= collider.mass != mass;
            if mass_changed {
                if let Some(mass) = mass {
                    native.set_mass_properties(mass.native(native.shape(), &local_pose)?);
                } else {
                    let density = match &collider.spec {
                        ColliderSpec::Primitive(spec) if spec.is_concave() => 0.0,
                        _ => 1.0,
                    };
                    native.set_density(density);
                }
                collider.mass = mass;
            }
        }
        let sleeping = input.sleeping.copied();
        if body_type.is_dynamic() && (sleeping.is_some() || entry.sleeping.is_some()) {
            let request = sleeping
                .filter(|_| type_changed || sleeping != entry.sleeping)
                .map(|state| state.sleeping);
            sleeping
                .unwrap_or_default()
                .synchronize(&mut self.native.bodies[entry.handle], request);
        }
        entry.sleeping = sleeping;
        input.dynamics.synchronize(
            &mut self.native,
            entry.handle,
            mass_changed,
            if type_changed {
                None
            } else {
                entry.last_velocity
            },
        )
    }

    pub(crate) fn forget_removed_colliders(&mut self) {
        for handle in self.removed_colliders.drain(..) {
            self.collider_entities.remove(&handle);
        }
        self.retired_order.clear();
    }

    pub(crate) fn retire(&mut self, entity: Entity) {
        self.posture_residuals.remove(&entity);
        self.velocity_kinematics.remove(&entity);
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            entry.retire(&mut self.native, &mut self.removed_colliders);
        }
        self.errors.remove(&entity);
    }
}

#[cfg(feature = "rapier")]
impl BodyEntry {
    fn retire(&self, native: &mut PhysicsWorld, removed_colliders: &mut Vec<ColliderHandle>) {
        native.remove_body(self.handle);
        if let Some(collider) = &self.collider {
            // The step can still emit a stopped event for this collider.
            removed_colliders.push(collider.handle);
        }
    }
}

#[cfg(feature = "rapier")]
struct ColliderSettings {
    sensor: bool,
    groups: InteractionGroups,
    material: PhysicsMaterial,
}

#[cfg(feature = "rapier")]
impl ColliderSettings {
    fn insert(
        &self,
        native: &mut PhysicsWorld,
        entity: Entity,
        parent: RigidBodyHandle,
        shape: SharedShape,
        local_pose: Pose,
    ) -> ColliderHandle {
        let pair_types = ActiveCollisionTypes::default()
            | ActiveCollisionTypes::KINEMATIC_FIXED
            | ActiveCollisionTypes::KINEMATIC_KINEMATIC;
        let builder = ColliderBuilder::new(shape)
            .position(local_pose)
            .user_data(entity.to_bits().into())
            .sensor(self.sensor)
            .collision_groups(self.groups)
            .friction(self.material.friction)
            .restitution(self.material.restitution)
            .active_collision_types(pair_types)
            .active_events(ActiveEvents::COLLISION_EVENTS | ActiveEvents::CONTACT_FORCE_EVENTS)
            .contact_force_event_threshold(0.0);
        native.insert_collider(builder, Some(parent))
    }

    fn update(&self, colliders: &mut ColliderSet, handle: ColliderHandle) {
        let collider = &colliders[handle];
        if collider.is_sensor() != self.sensor
            || collider.collision_groups() != self.groups
            || collider.friction() != self.material.friction
            || collider.restitution() != self.material.restitution
        {
            let collider = &mut colliders[handle];
            collider.set_sensor(self.sensor);
            collider.set_collision_groups(self.groups);
            collider.set_friction(self.material.friction);
            collider.set_restitution(self.material.restitution);
        }
    }
}
