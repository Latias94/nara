//! Every physics capture registers its field writer at the same call site. Destructuring
//! exhaustive structs and matching variants makes omissions visible at compile time.
#[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
use super::portable::events::{EventWire, PayloadField};
use super::{
    RollbackWorldRunner,
    geometry::{GeometryCache, Stream},
};

use nara_app::FixedBytes;
use nara_ecs::{Component, Entity};

/// The timeline captures both the last committed log and the live pending queue. Preserve
/// the boundary between them and the original order within each (including substeps).
pub(super) fn register_event<M: nara_ecs::Message + Field + EventPair>(
    runner: &mut RollbackWorldRunner,
) -> Result<(), crate::NetError> {
    use nara_app::{FixedEventLog, FixedTime};
    use nara_ecs::Messages;

    runner.add_scope_source(|world, related| {
        if let Some(time) = world.get_resource::<FixedTime>()
            && let Some(log) = world.get_resource::<FixedEventLog<M>>()
        {
            for event in log.at(time.tick()) {
                related.extend(event.pair());
            }
        }
        if let Some(messages) = world.get_resource::<Messages<M>>() {
            for event in messages.iter_current_update_messages() {
                related.extend(event.pair());
            }
        }
    });
    runner.add_digest(
        "physics-event",
        std::any::type_name::<M>(),
        |app, scope, digest| {
            let world = app.world();
            let tick = super::participant::required::<FixedTime>(world)?.tick();
            let log = super::participant::required::<FixedEventLog<M>>(world)?;
            let pending = super::participant::required::<Messages<M>>(world)?;
            let ordinal = |e| scope.ordinal(e);
            let mut out = FixedBytes::new(&ordinal);
            log.at(tick).write(&mut out);
            let mut count = 0u64;
            for event in pending.iter_current_update_messages() {
                event.write(&mut out);
                count += 1;
            }
            digest.push_u64(count);
            digest.push_bytes(&out.try_finish()?);
            Ok(())
        },
    )?;
    runner.cover_message::<M>();
    Ok(())
}

pub(super) trait EventPair {
    fn pair(&self) -> [Entity; 2];
}

pub(in crate::rollback) fn register<T: Component + Field>(runner: &mut RollbackWorldRunner) {
    let key = std::any::type_name::<T>();
    let cache = std::cell::RefCell::new(GeometryCache::default());
    runner.physics_fields.insert(
        key,
        Box::new(move |app, scope, digest| {
            let ordinal = |e| scope.ordinal(e);
            let mut stream = Stream::new(&ordinal);
            let bytes = cache.borrow_mut().pass(|cache| {
                for (e, v) in scope.rows::<T>(app.world()) {
                    stream.out.entity(e);
                    stream.field(cache, e, v)?;
                }
                stream.finish()
            })?;
            if !bytes.is_empty() {
                digest.push_str(key);
                digest.push_bytes(&bytes);
            }
            Ok(())
        }),
    );
}

type Cached = Option<Result<std::sync::Arc<[u8]>, nara_app::FixedDigestError>>;
pub(in crate::rollback) trait Field {
    fn cached(&self, _cache: &mut GeometryCache, _entity: Entity) -> Cached {
        None
    }
    fn write(&self, out: &mut FixedBytes<'_>);
}
macro_rules! field {
    ($ty:ty,$v:ident,$o:ident,$body:expr $(, cache_if $condition:expr, $eq:expr)?) => {
        impl Field for $ty {
            $(fn cached(&self, cache:&mut GeometryCache, entity:Entity)->Cached {
                let $v=self;
                ($condition).then(||cache.get(entity,self,$eq))
            })?
            fn write(&self, $o: &mut FixedBytes<'_>) {
                let $v = self;
                $body
            }
        }
    };
}
macro_rules! fields {
    ($ty:ident, $($key:ident),+) => {
        field!($ty, v, out, {
            let $ty { $($key),+ } = v;
            $($key.write(out);)+
        });
    };
}
macro_rules! transition {
    ($event:ident, $start:ident, $end:ident, $a:ident, $b:ident) => {
        impl EventPair for $event {
            fn pair(&self) -> [Entity; 2] {
                let (Self::$start { $a, $b } | Self::$end { $a, $b }) = *self;
                [$a, $b]
            }
        }
        field!($event, v, out, {
            out.flag(matches!(v, $event::$start { .. }));
            v.pair().write(out);
        });
        #[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
        impl EventWire for $event {
            fn write_payload(&self, out: &mut Vec<u8>) -> Result<(), crate::NetError> {
                matches!(self, Self::$start { .. }).append_to(out)
            }
            fn read_payload(
                [$a, $b]: [Entity; 2],
                input: &mut crate::schema::Reader<'_>,
            ) -> Result<Self, crate::NetError> {
                Ok(if bool::read_from(input)? {
                    Self::$start { $a, $b }
                } else {
                    Self::$end { $a, $b }
                })
            }
        }
    };
}
macro_rules! contact {
    ($event:ident, $($field:ident),+) => {
        impl EventPair for $event {
            fn pair(&self) -> [Entity; 2] { [self.a, self.b] }
        }
        fields!($event, a, b, $($field),+);
        #[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
        impl EventWire for $event {
            fn write_payload(&self, out: &mut Vec<u8>) -> Result<(),crate::NetError> {
                $(self.$field.append_to(out)?;)+
                Ok(())
            }
            fn read_payload([a, b]: [Entity; 2], input: &mut crate::schema::Reader<'_>) -> Result<Self, crate::NetError> {
                Ok(Self {a, b, $($field: PayloadField::read_from(input)?),+})
            }
        }
    };
}
use nara_physics::PhysicsMaterial;
fields!(PhysicsMaterial, friction, restitution);
macro_rules! tag {($($ty:ty),+)=>{$(field!($ty,v,out,out.tag(*v as u8));)+};}
tag!(
    nara_physics::PhysicsInterpolation,
    nara_physics::PhysicsAreaOverrideMode,
    nara_physics::RigidBodyMode,
    i8
);
field!(nara_physics::CollisionLayerMask, v, o, o.u64(v.0.into()));
field!(bool, v, o, o.flag(*v));
field!(Entity, v, o, o.entity(*v));
field!(f32, v, o, o.f32(*v));
field!(u32, v, o, o.u64((*v).into()));
field!(i32, v, o, o.u64(*v as u64));
field!(usize, v, o, o.len_prefix(*v));
field!(
    nara_core::Vec2,
    v,
    o,
    for x in v.to_array() {
        o.f32(x);
    }
);
field!(
    nara_core::Vec3,
    v,
    o,
    for x in v.to_array() {
        o.f32(x);
    }
);
field!(nara_core::Quat, v, o, o.quat(v.to_array()));
impl<T: Field> Field for Option<T> {
    fn write(&self, out: &mut FixedBytes<'_>) {
        out.option(self.as_ref(), |o, v| v.write(o));
    }
}
impl<T: Field, E: Field> Field for Result<T, E> {
    fn write(&self, out: &mut FixedBytes<'_>) {
        out.flag(self.is_ok());
        match self {
            Ok(v) => v.write(out),
            Err(e) => e.write(out),
        }
    }
}
impl<T: Field> Field for [T] {
    fn write(&self, out: &mut FixedBytes<'_>) {
        out.len_prefix(self.len());
        for v in self {
            v.write(out);
        }
    }
}
impl<T: Field, const N: usize> Field for [T; N] {
    fn write(&self, out: &mut FixedBytes<'_>) {
        self.as_slice().write(out);
    }
}
macro_rules! common {
    ($mass:ident, $joint:ident, $error:ident, [$($marker:ident),+] $(, $extra:ident)?) => {
        $(field!($marker, _v, _o, ());)+
        field!($mass, v, o, match v {
            $mass::Mass(m) => { o.tag(0); o.f32(*m); }
            $mass::Density(d) => { o.tag(1); o.f32(*d); }
        });
        field!($joint, v, o, match v {
            $joint::Fixed => o.tag(0),
            $joint::Revolute { limits } => { o.tag(1); limits.write(o); }
            $joint::Prismatic { limits } => { o.tag(2); limits.write(o); }
            $joint::Spring { rest_length, stiffness, damping } => {
                o.tag(3);
                o.floats([*rest_length, *stiffness, *damping]);
            }
            $( $joint::$extra => o.tag(4), )?
        });
        field!($error, v, o, match v {
            $error::JointBodyUnavailable(e) => { o.tag(0); o.entity(*e); }
            _ => { o.tag(1); o.text(&v.to_string()); }
        });
    };
}

#[cfg(feature = "physics-2d")]
mod planar {
    use super::*;
    use nara_physics2d::*;
    transition!(CollisionEvent2d, Started, Stopped, a, b);
    transition!(SensorEvent2d, Entered, Exited, a, b);
    transition!(PhysicsAreaEvent2d, Entered, Exited, area, body);
    contact!(ContactEvent2d, point, normal, penetration, started);
    contact!(
        ContactForceEvent2d,
        total_force,
        total_force_magnitude,
        max_force_direction,
        max_force_magnitude
    );
    contact!(
        ImpactEvent2d,
        point,
        normal,
        total_normal_impulse,
        max_normal_impulse,
        total_tangent_impulse
    );
    common!(
        ColliderMass2d,
        JointKind2d,
        PhysicsError2d,
        [Sensor2d, Ccd2d, Teleport2d]
    );
    fields!(RigidBody2d, mode);
    fields!(CollisionGroups2d, memberships, filters);
    fields!(PhysicsPose2d, translation, rotation);
    fields!(
        PhysicsQueryFilter2d,
        exclude,
        exclude_entities,
        include_sensors,
        groups
    );
    fields!(
        PointGravity2d,
        center_offset,
        strength,
        unit_distance,
        min_distance
    );
    fields!(
        Buoyancy2d,
        fluid_density,
        surface_y,
        linear_drag,
        angular_drag
    );
    fields!(
        PhysicsArea2d,
        priority,
        affected_layers,
        gravity_mode,
        gravity,
        point_gravity,
        linear_damping_mode,
        linear_damping,
        angular_damping_mode,
        angular_damping,
        wind_acceleration,
        buoyancy,
        enabled
    );
    fields!(Velocity2d, linear, angular);
    fields!(ExternalForce2d, force, torque);
    fields!(ExternalImpulse2d, impulse, torque_impulse);
    fields!(Damping2d, linear, angular);
    fields!(
        LockedAxes2d,
        lock_translation_x,
        lock_translation_y,
        lock_rotation
    );
    fields!(ExternalForceAtPoint2d, force, point);
    fields!(ExternalImpulseAtPoint2d, impulse, point);
    fields!(MassProperties2d, mass, center_of_mass);
    fields!(
        Joint2d,
        first,
        second,
        first_frame,
        second_frame,
        kind,
        contacts_enabled
    );
    fields!(CharacterMotor2d, velocity, filter, mode);
    fields!(CharacterMovement, translation, collision_count);
    fields!(OneWayCollider2d, normal, surface_tolerance);
    fields!(OneWayPassThrough2d, remaining_seconds, ignored_platforms);
    fields!(
        PlatformerAutostep,
        max_height,
        min_width,
        include_dynamic_bodies
    );
    fields!(
        PlatformerConfig,
        up,
        margin,
        max_slope_climb_angle,
        min_slope_slide_angle,
        snap_to_ground,
        autostep
    );
    fields!(
        PlatformerMovement,
        translation,
        grounded,
        hit_ceiling,
        wall_normal,
        slope_angle,
        collision_count
    );
    fields!(TileCollision2d, memberships, one_way);
    field!(GravityScale2d, v, o, v.0.write(o));
    field!(Dominance2d, v, o, v.0.write(o));
    field!(
        Collider2d,
        v,
        o,
        match v {
            Collider2d::Box { half_extents } => {
                o.tag(0);
                half_extents.write(o);
            }
            Collider2d::Circle { radius } => {
                o.tag(1);
                radius.write(o);
            }
            Collider2d::CapsuleY {
                half_height,
                radius,
            } => {
                o.tag(2);
                half_height.write(o);
                radius.write(o);
            }
            Collider2d::CapsuleX {
                half_height,
                radius,
            } => {
                o.tag(3);
                half_height.write(o);
                radius.write(o);
            }
            Collider2d::Segment { a, b } => {
                o.tag(4);
                a.write(o);
                b.write(o);
            }
            Collider2d::Polyline { vertices } => {
                o.tag(5);
                vertices.write(o);
            }
            Collider2d::ConvexPolygon { points } => {
                o.tag(6);
                points.write(o);
            }
        }, cache_if matches!(v, Collider2d::Polyline{..} | Collider2d::ConvexPolygon{..}), PartialEq::eq
    );
    field!(
        CharacterMotorMode2d,
        v,
        o,
        match v {
            CharacterMotorMode2d::TopDown { margin } => {
                o.tag(0);
                margin.write(o);
            }
            CharacterMotorMode2d::Platformer(value) => {
                o.tag(1);
                value.write(o);
            }
        }
    );
    field!(
        CharacterMovement2d,
        v,
        o,
        match v {
            CharacterMovement2d::Platformer(value) => {
                o.tag(0);
                value.write(o);
            }
            CharacterMovement2d::TopDown(value) => {
                o.tag(1);
                value.write(o);
            }
        }
    );
    field!(PlatformerCharacter, v, o, {
        let (shape, config) = v.definition();
        shape.write(o);
        config.write(o);
    });
    field!(TopDownCharacter, v, o, {
        let (shape, config) = v.definition();
        shape.write(o);
        config.write(o);
    });
    field!(CharacterState2d, v, o, {
        v.velocity().write(o);
        v.movement.write(o);
    });
    field!(CompoundCollider2d, v, o, v.encode_checkpoint(o), cache_if !v.boxes().is_empty() || !v.parts().is_empty(), PartialEq::eq);
    field!(TilemapColliderGrid2d, v, o, {
        v.tile_size().write(o);
        o.len_prefix(v.cells().len());
        for (x, y, c) in v.cells() {
            x.write(o);
            y.write(o);
            c.write(o);
        }
    });
    field!(TilemapColliders2d, v, o, {
        v.entities().write(o);
        let (scale, changed, grid) = v.checkpoint_source();
        scale.write(o);
        o.flag(changed);
        o.option(grid, |out, g| g.write(out));
    });
}

#[cfg(feature = "physics-3d")]
mod spatial {
    use super::*;
    use nara_physics3d::*;
    transition!(CollisionEvent3d, Started, Stopped, a, b);
    transition!(SensorEvent3d, Entered, Exited, a, b);
    transition!(PhysicsAreaEvent3d, Entered, Exited, area, body);
    contact!(ContactEvent3d, point, normal, penetration, started);
    contact!(
        ContactForceEvent3d,
        total_force,
        total_force_magnitude,
        max_force_direction,
        max_force_magnitude
    );
    contact!(
        ImpactEvent3d,
        point,
        normal,
        total_normal_impulse,
        max_normal_impulse,
        total_tangent_impulse,
        tangent_impulse_is_accumulated
    );
    common!(
        ColliderMass3d,
        JointKind3d,
        PhysicsError3d,
        [Sensor3d, Ccd3d, Teleport3d],
        Spherical
    );
    fields!(RigidBody3d, mode);
    fields!(CollisionGroups3d, memberships, filters);
    fields!(PhysicsPose3d, translation, rotation);
    fields!(
        PhysicsQueryFilter3d,
        exclude,
        include_sensors,
        groups,
        exclude_entities
    );
    fields!(
        PointGravity3d,
        center_offset,
        strength,
        unit_distance,
        min_distance
    );
    fields!(
        Buoyancy3d,
        fluid_density,
        surface_y,
        linear_drag,
        angular_drag
    );
    fields!(
        PhysicsArea3d,
        priority,
        affected_layers,
        gravity_mode,
        gravity,
        point_gravity,
        linear_damping_mode,
        linear_damping,
        angular_damping_mode,
        angular_damping,
        wind_acceleration,
        buoyancy,
        enabled
    );
    fields!(Velocity3d, linear, angular);
    fields!(ExternalForce3d, force, torque);
    fields!(ExternalImpulse3d, impulse, torque_impulse);
    fields!(Damping3d, linear, angular);
    fields!(
        LockedAxes3d,
        lock_translation_x,
        lock_translation_y,
        lock_translation_z,
        lock_rotation_x,
        lock_rotation_y,
        lock_rotation_z
    );
    fields!(ExternalForceAtPoint3d, force, point);
    fields!(ExternalImpulseAtPoint3d, impulse, point);
    fields!(MassProperties3d, mass, center_of_mass);
    fields!(
        Joint3d,
        first,
        second,
        first_frame,
        second_frame,
        kind,
        local_axis,
        cone_limit,
        contacts_enabled
    );
    fields!(CharacterMotor3d, velocity, filter, config, gravity_scale);
    fields!(StepForce3d, force, torque);
    fields!(Sleeping3d, sleeping, can_sleep);
    fields!(
        JointMotor3d,
        target_pos,
        target_vel,
        stiffness,
        damping,
        max_force
    );
    fields!(
        CharacterAutostep3d,
        max_height,
        min_width,
        include_dynamic_bodies
    );
    fields!(
        CharacterConfig3d,
        up,
        margin,
        max_slope_climb_angle,
        min_slope_slide_angle,
        snap_to_ground,
        autostep,
        push_dynamic_bodies,
        character_mass
    );
    fields!(
        CharacterMovement3d,
        translation,
        grounded,
        sliding,
        collision_count,
        ground_normal,
        ground_entity,
        ground_carry,
        wall_normal,
        wall_entity,
        hit_ceiling,
        ceiling_normal,
        ceiling_entity,
        slope_angle
    );
    fields!(RayHit3d, entity, distance, point, normal);
    fields!(
        RaycastVehicle3d,
        enabled,
        max_steering_angle,
        anti_roll_stiffness,
        ground_layers
    );
    fields!(
        VehicleWheel3d,
        mount,
        axle,
        steerable,
        radius,
        rest_length,
        max_compression,
        max_droop,
        spring_stiffness,
        compression_damping,
        rebound_damping,
        max_suspension_force,
        drive_force,
        brake_force,
        handbrake_force,
        longitudinal_grip,
        lateral_grip,
        peak_slip_angle,
        sliding_grip
    );
    fields!(VehicleInput3d, throttle, steering, brake, handbrake);
    fields!(
        VehicleWheelState3d,
        active,
        suspension_length,
        normal_load,
        steering_angle,
        spin_angle,
        angular_speed,
        contact
    );
    field!(GravityScale3d, v, o, v.0.write(o));
    field!(Dominance3d, v, o, v.0.write(o));
    field!(ColliderOffset3d, v, o, v.0.write(o));
    field!(PhysicsBodyOwner3d, v, o, v.0.write(o));
    field!(
        Collider3d,
        v,
        o,
        match v {
            Collider3d::Cuboid { half_extents } => {
                o.tag(0);
                half_extents.write(o);
            }
            Collider3d::Sphere { radius } => {
                o.tag(1);
                radius.write(o);
            }
            Collider3d::CapsuleY {
                half_height,
                radius,
            } => {
                o.tag(2);
                half_height.write(o);
                radius.write(o);
            }
            Collider3d::CylinderY {
                half_height,
                radius,
            } => {
                o.tag(3);
                half_height.write(o);
                radius.write(o);
            }
            Collider3d::ConvexHull { points } => {
                o.tag(4);
                points.write(o);
            }
            Collider3d::TriMesh { vertices, indices } => {
                o.tag(5);
                vertices.write(o);
                indices.write(o);
            }
            Collider3d::Heightfield {
                holes,
                rows,
                columns,
                heights,
                scale,
            } => {
                o.tag(6);
                rows.write(o);
                columns.write(o);
                heights.write(o);
                o.option(holes.as_deref().and_then(|mask| Collider3d::canonical_heightfield_holes(*rows,*columns,mask)).as_deref(), |o, bytes| o.bytes(bytes));
                scale.write(o);
            }
        }, cache_if matches!(v, Collider3d::TriMesh{..}|Collider3d::ConvexHull{..}|Collider3d::Heightfield{..}), PartialEq::eq
    );
    field!(CharacterController3d, v, o, {
        let (shape, config) = v.definition();
        shape.write(o);
        config.write(o);
    });
    field!(CharacterState3d, v, o, {
        v.gravity_velocity().write(o);
        v.movement.write(o);
    });
    use nara_scene_data::components::{Collider3dSource, MeshCollider3d, ModelScene3dSource};
    field!(CompoundCollider3d, v, o, {
        o.len_prefix(v.parts().len());
        for (pose, shape) in v.parts() {
            pose.write(o);
            shape.write(o);
        }
    }, cache_if !v.parts().is_empty(), PartialEq::eq);
    field!(AuthoredCollider, v, o, v.encode_checkpoint(o));
    field!(MeshCollider3d, v, o, {
        o.tag(v.mode as u8);
        o.tag(v.mesh.topology() as u8);
        v.mesh.positions().write(o);
        o.len_prefix(v.mesh.indices().len());
        for index in v.mesh.indices().iter() {
            index.write(o);
        }
    }, cache_if !v.mesh.positions().is_empty(), |a,b|a.mode==b.mode && std::sync::Arc::ptr_eq(&a.mesh,&b.mesh));
    field!(String, v, o, o.text(v));
    field!(nara_reflect::PackedF32, v, o, v.0.write(o));
    field!(nara_reflect::PackedU32, v, o, v.0.write(o));
    field!(Collider3dSource, v, o, {
        let Collider3dSource {
            shape,
            half_extents,
            radius,
            half_height,
            vertices,
            indices,
            heightfield_scale,
            heightfield_rows,
            heightfield_columns,
            heights,
            mesh,
        } = v;
        shape.write(o);
        half_extents.write(o);
        radius.write(o);
        half_height.write(o);
        vertices.write(o);
        indices.write(o);
        heightfield_scale.write(o);
        heightfield_rows.write(o);
        heightfield_columns.write(o);
        heights.write(o);
        o.option(mesh.as_ref(), |o, m| o.bytes(&m.to_bytes()));
    }, cache_if !v.vertices.is_empty() || !v.heights.0.is_empty(), PartialEq::eq);
    field!(ModelScene3dSource, v, o, {
        let ModelScene3dSource {
            model,
            material,
            enable_cameras,
            enable_shadows,
            animation_root,
            collider,
        } = v;
        o.bytes(&model.to_bytes());
        o.option(material.as_ref(), |o, m| o.bytes(&m.to_bytes()));
        enable_cameras.write(o);
        enable_shadows.write(o);
        animation_root.write(o);
        collider.write(o);
    });
}
field!(u16, v, o, o.u64((*v).into()));

#[test]
fn quaternion_fields_share_digest_bytes_for_opposite_signs() {
    use nara_core::Quat;
    let encode = |q: Quat| {
        let mut bytes = FixedBytes::new(&|_| None);
        q.write(&mut bytes);
        bytes.try_finish().unwrap()
    };
    let q = Quat::from_xyzw(-0.6, 0.0, 0.8, -0.0);
    assert_eq!(encode(q), encode(-q));
    assert_ne!(encode(q), encode(Quat::IDENTITY));
}
