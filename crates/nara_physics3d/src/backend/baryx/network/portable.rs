//! Versioned continuation data following the native host checkpoint. The candidate App
//! supplies authored collider and joint definitions, indexed by stable keys.
use super::*;
use PhysicsError3d::CheckpointFailed as Invalid;
use std::collections::BTreeSet;
type Result<T> = std::result::Result<T, PhysicsError3d>;
struct Writer<'a> {
    data: Vec<u8>,
    keys: &'a EntityHashMap<EntityKey>,
}
struct Reader<'a> {
    data: &'a [u8],
    entities: BTreeMap<EntityKey, Entity>,
}
const VERSION: u32 = 1;
trait Wire: Sized {
    const MIN_WIRE_BYTES: usize;
    fn write(&self, w: &mut Writer) -> Result<()>;
    fn read(r: &mut Reader) -> Result<Self>;
}
impl Writer<'_> {
    fn put<T: Wire>(&mut self, t: T) -> Result<()> {
        t.write(self)
    }
}
impl Reader<'_> {
    fn get<T: Wire>(&mut self) -> Result<T> {
        T::read(self)
    }
    fn count<T: Wire>(&mut self) -> Result<usize> {
        let n = u32::read(self)? as usize;
        if n > self.data.len() / T::MIN_WIRE_BYTES.max(1) {
            return Err(Invalid);
        }
        Ok(n)
    }
}
macro_rules! number {
    ($t:ty) => {
        impl Wire for $t {
            const MIN_WIRE_BYTES: usize = size_of::<Self>();
            fn write(&self, w: &mut Writer) -> Result<()> {
                if !(*self as f64).is_finite() {
                    return Err(Invalid);
                }
                w.data.extend(self.to_le_bytes());
                Ok(())
            }
            fn read(r: &mut Reader) -> Result<Self> {
                let (a, b) = r.data.split_at_checked(size_of::<Self>()).ok_or(Invalid)?;
                r.data = b;
                let x = Self::from_le_bytes(a.try_into().map_err(|_| Invalid)?);
                if !(x as f64).is_finite() {
                    return Err(Invalid);
                }
                Ok(x)
            }
        }
    };
}
number!(u32);
number!(u64);
number!(f32);
number!(f64);
impl Wire for usize {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(u32::try_from(*self).map_err(|_| Invalid)?)
    }
    fn read(r: &mut Reader) -> Result<Self> {
        Ok(u32::read(r)? as usize)
    }
}
impl Wire for bool {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(u32::from(*self))
    }
    fn read(r: &mut Reader) -> Result<Self> {
        match u32::read(r)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Invalid),
        }
    }
}
impl Wire for Entity {
    const MIN_WIRE_BYTES: usize = 12;
    fn write(&self, w: &mut Writer) -> Result<()> {
        let k = w.keys.get(self).copied().ok_or(Invalid)?;
        w.put(k.network_id.get())?;
        w.put(k.spawn_incarnation)
    }
    fn read(r: &mut Reader) -> Result<Self> {
        let k = EntityKey::try_from_raw(r.get()?, r.get()?).ok_or(Invalid)?;
        r.entities.get(&k).copied().ok_or(Invalid)
    }
}
impl<T: Wire> Wire for Option<T> {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.is_some())?;
        if let Some(v) = self {
            v.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        if r.get()? {
            Ok(Some(r.get()?))
        } else {
            Ok(None)
        }
    }
}
impl<A: Wire, B: Wire> Wire for (A, B) {
    const MIN_WIRE_BYTES: usize = A::MIN_WIRE_BYTES + B::MIN_WIRE_BYTES;
    fn write(&self, w: &mut Writer) -> Result<()> {
        self.0.write(w)?;
        self.1.write(w)
    }
    fn read(r: &mut Reader) -> Result<Self> {
        Ok((r.get()?, r.get()?))
    }
}
impl<T: Wire + Ord> Wire for BTreeSet<T> {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.len())?;
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        let mut out = Self::new();
        for _ in 0..r.count::<T>()? {
            if !out.insert(r.get()?) {
                return Err(Invalid);
            }
        }
        Ok(out)
    }
}
impl<T: Wire> Wire for Vec<T> {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.len())?;
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        (0..r.count::<T>()?).map(|_| r.get()).collect()
    }
}
impl<T: Wire + Default + Copy, const N: usize> Wire for [T; N] {
    const MIN_WIRE_BYTES: usize = T::MIN_WIRE_BYTES * N;
    fn write(&self, w: &mut Writer) -> Result<()> {
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        let mut a = [T::default(); N];
        for x in &mut a {
            *x = r.get()?;
        }
        Ok(a)
    }
}
macro_rules! vector {
    ($t:ty) => {
        impl Wire for $t {
            const MIN_WIRE_BYTES: usize = size_of::<Self>();
            fn write(&self, w: &mut Writer) -> Result<()> {
                w.put(self.to_array())
            }
            fn read(r: &mut Reader) -> Result<Self> {
                Ok(Self::from_array(r.get()?))
            }
        }
    };
}
vector!(Vec3);
// Infer the wire type from each field, independently of struct layout and padding.
const fn field_min<R, T: Wire>(_: fn(&R) -> &T) -> usize {
    T::MIN_WIRE_BYTES
}
macro_rules! record {
    ($t:ty,$($f:ident),+) => {
        impl Wire for $t {
            const MIN_WIRE_BYTES: usize = 0 $(+ field_min(|x: &Self| &x.$f))+;
            fn write(&self,w:&mut Writer)->Result<()>{
                $(self.$f.write(w)?;)+
                Ok(())
            }
            fn read(r:&mut Reader)->Result<Self>{Ok(Self{$($f:r.get()?,)+})}
        }
    }
}
record!(ShapeId, index, generation);
record!(JointId, index, generation);
record!(PhysicsPose3d, translation, rotation);
record!(Velocity3d, linear, angular);
record!(
    BodyForces,
    gravity_scale,
    linear_damping,
    angular_damping,
    force
);
record!(
    CharacterPush,
    push_dynamic_bodies,
    character_mass,
    max_push_mass,
    push_impulse_scale
);
record!(
    PendingCharacterPush<Vec3>,
    target_entity,
    local_point,
    direction,
    velocity,
    push
);
record!(
    ContactPair<Vec3>,
    a,
    b,
    point,
    normal,
    penetration,
    is_sensor
);
vector!(Quat);
record!(crate::Sleeping3d, sleeping, can_sleep);
record!(
    HierarchyPosition,
    translation_root,
    root_has_exact_override,
    translation
);
record!(crate::VehicleInput3d, throttle, steering, brake, handbrake);
record!(
    Support,
    chassis,
    ground,
    ground_velocity,
    normal,
    length,
    normal_load,
    input
);
impl PhysicsWorld3d {
    pub fn export_portable_networked(&self) -> Result<Vec<u8>> {
        let digest = self.networked_full_digest()?;
        let b = self.network_backend()?;
        let extra = b.encode_extra(digest)?;
        let h = b.storage.host().ok_or(Invalid)?;
        // Keep the ECS companion outside the stateless host. Concurrent exports
        // share no staging buffer and the entire checkpoint retains the host limit.
        let mut out = Vec::new();
        h.encode_checkpoint(&mut out).map_err(network_error)?;
        let native_len = u32::try_from(out.len()).map_err(|_| Invalid)?;
        if out.len() + extra.len() + 4 > reelback_baryx::DEFAULT_MAX_CHECKPOINT_ENVELOPE_BYTES {
            return Err(Invalid);
        }
        out.extend_from_slice(&extra);
        out.extend(native_len.to_le_bytes());
        Ok(out)
    }
    /// Import into a candidate with matching registered entities and synchronized
    /// authored topology. All native and wrapper state is checked before publication.
    pub fn import_portable_networked(&mut self, data: &[u8]) -> Result<BeforeFrame> {
        let h = self.networked_host().ok_or(Invalid)?;
        let mut candidate = Self::new_networked_baryx(h.driver().dt)?;
        if let Some(c) = h.driver().capacity {
            candidate.reserve_capacity_parity(c)?;
        }
        let b = candidate.network_backend_mut()?;
        b.install(self.network_backend()?.companion());
        let h = b.storage.host_mut()?;
        if data.len() > reelback_baryx::DEFAULT_MAX_CHECKPOINT_ENVELOPE_BYTES {
            return Err(Invalid);
        }
        let (payload, len) = data.split_last_chunk::<4>().ok_or(Invalid)?;
        let (native, extra) = payload
            .split_at_checked(u32::from_le_bytes(*len) as usize)
            .ok_or(Invalid)?;
        let frame = h.decode_checkpoint(native).map_err(network_error)?;
        let expected = b.decode_extra(extra)?;
        if candidate.networked_full_digest()? != expected {
            return Err(Invalid);
        }
        *self = candidate;
        Ok(frame)
    }
}
impl BaryxWorld3d {
    // The full digest in the extra header binds the candidate's committed definitions
    // to the imported native handles, including the ordered part-to-handle mapping.
    pub(super) fn encode_topology(&self, e: Entity, out: &mut FixedBytes<'_>) {
        let body = self
            .state
            .bodies
            .get(&e)
            .or_else(|| self.network.parked.get(&e));
        out.option(body.and_then(|b| b.collider.as_ref()), |out, c| {
            encode_pose(out, from_bx_pose3(c.offset.into()));
            match &c.spec {
                ColliderSpec::Primitive(shape) => {
                    out.tag(0);
                    shape.encode_geometry(out);
                }
                ColliderSpec::Compound(parts) => {
                    out.tag(1);
                    out.len_prefix(parts.parts().len());
                    for (pose, shape) in parts.parts() {
                        encode_pose(out, *pose);
                        shape.encode_geometry(out);
                    }
                }
            }
            out.len_prefix(c.shapes.len());
            for sh in &c.shapes {
                let id = *sh;
                out.u64(id.index.into());
                out.u64(id.generation.into());
            }
        });
        out.option(self.state.joints.get(&e), |out, j| {
            j.encode_spec(out);
            out.u64(j.joint_id.index.into());
            out.u64(j.joint_id.generation.into());
        });
    }
    fn encode_extra(&self, digest: [u8; 32]) -> Result<Vec<u8>> {
        let mut w = Writer {
            data: digest.to_vec(),
            keys: &self.network.keys,
        };
        w.put(VERSION)?;
        w.put(self.storage.host().ok_or(Invalid)?.driver().dt)?;
        self.network.area_exits.write(&mut w)?;
        self.state.gravity.write(&mut w)?;
        let mut pushes = self.state.pending_pushes.clone();
        pushes.sort_unstable_by_key(|p| {
            p.sort_key(self.network.keys.get(&p.target_entity).copied(), |v| {
                v.to_array()
            })
        });
        pushes.write(&mut w)?;
        self.state.moving_bodies.write(&mut w)?;
        let key = |e: Entity| self.network.keys.get(&e).copied();
        let mut transitions: Vec<_> = self
            .state
            .pending_rebase_contacts
            .iter()
            .map(|&(pair, started)| (pair.for_checkpoint(key, Vec3::ZERO), started))
            .collect();
        transitions.sort_by_key(|(pair, _)| (key(pair.a), key(pair.b)));
        transitions.write(&mut w)?;
        self.state.per_contact_friction.write(&mut w)?;
        self.state.last_step_dt.write(&mut w)?;
        self.state.initialized.write(&mut w)?;
        self.state.writeback.write(&mut w)?;
        let keys = self.ordered_keys();
        w.put(keys.len())?;
        for (_, e) in keys {
            w.put(e)?;
            w.put(*self.network.epochs.get(&e).ok_or(Invalid)?)?;
            let body = self
                .state
                .bodies
                .get(&e)
                .or_else(|| self.network.parked.get(&e));
            w.put(body.is_some())?;
            if let Some(b) = body {
                w.put(self.network.ecs_parked.contains(&e))?;
                b.pose.previous.write(&mut w)?;
                b.pose.current.write(&mut w)?;
                b.pose.character_target.write(&mut w)?;
                b.pose.snap.write(&mut w)?;
                b.pose.tick.write(&mut w)?;
                b.last_velocity.write(&mut w)?;
                b.damping.write(&mut w)?;
                b.gravity_scale.write(&mut w)?;
                b.user_force.write(&mut w)?;
                b.user_torque.write(&mut w)?;
                b.cached_mass.write(&mut w)?;
                b.cached_local_com.write(&mut w)?;
                b.mass_version.write(&mut w)?;
                b.kinematic_vel.write(&mut w)?;
                b.parented_position.write(&mut w)?;
                b.sleeping.write(&mut w)?;
                b.was_awake.write(&mut w)?;
                b.applied_damping.write(&mut w)?;
                b.applied_gravity_scale.write(&mut w)?;
                b.step_force.force.write(&mut w)?;
                b.step_force.torque.write(&mut w)?;
                b.cached_local_inertia.xx.write(&mut w)?;
                b.cached_local_inertia.yy.write(&mut w)?;
                b.cached_local_inertia.zz.write(&mut w)?;
                b.cached_local_inertia.xy.write(&mut w)?;
                b.cached_local_inertia.xz.write(&mut w)?;
                b.cached_local_inertia.yz.write(&mut w)?;
                b.pending_kinematic_target.write(&mut w)?;
                b.vehicle_quiet_time.write(&mut w)?;
                let shapes: Vec<(usize, ShapeId)> = b
                    .collider
                    .iter()
                    .flat_map(|c| c.shapes.iter().copied().enumerate())
                    .collect();
                w.put(shapes)?;
            }
            w.put(
                self.state
                    .joints
                    .get(&e)
                    .map(|j| (j.joint_id, (j.endpoint_mass_versions, j.revolute_angle))),
            )?;
            w.put(self.state.posture_residuals.get(&e).copied())?;

            w.put(self.state.areas.effects.applied.get(&e).copied())?;
            w.put(self.state.velocity_kinematics.contains(&e))?;
        }
        self.state.pending_wakes.write(&mut w)?;
        let supports = self.ordered_supports()?;
        w.put(supports.len())?;
        for (id, support) in supports {
            match id {
                WheelId::Network(key) => {
                    w.put(false)?;
                    w.put(key.network_id.get())?;
                    w.put(key.spawn_incarnation)?;
                }
                WheelId::Authored(uuid) => {
                    w.put(true)?;
                    w.put(uuid.as_uuid().as_u64_pair())?;
                }
            }
            w.put(support)?;
        }
        w.put(self.canonical_contacts()?)?;
        // Native shape IDs are local to the snapshot. Pair entries use authored part indices.
        let mut parts = HashMap::new();
        for (&e, body) in &self.state.bodies {
            if let Some(c) = &body.collider {
                for (part, &id) in c.shapes.iter().enumerate() {
                    parts.insert(id, (e, part));
                }
            }
        }
        let mut groups = Vec::new();
        for (&(a, b, sensor), pairs) in self.state.active_shape_pairs.iter() {
            let (a, b) = if key(a) < key(b) { (a, b) } else { (b, a) };
            let mut indices = BTreeSet::new();
            for (x, y) in pairs {
                let (ea, ia) = *parts.get(x).ok_or(Invalid)?;
                let (eb, ib) = *parts.get(y).ok_or(Invalid)?;
                indices.insert(if (ea, eb) == (a, b) {
                    (ia, ib)
                } else if (ea, eb) == (b, a) {
                    (ib, ia)
                } else {
                    return Err(Invalid);
                });
            }
            groups.push(((a, b), (sensor, indices)));
        }
        groups.sort_unstable_by_key(|&((a, b), (sensor, _))| (key(a), key(b), sensor));
        w.put(groups)?;
        let mut overlaps: Vec<_> = self.state.areas.overlaps.pairs().collect();
        overlaps.sort_unstable_by_key(|&(a, b)| (key(a), key(b)));
        w.put(overlaps)?;
        Ok(w.data)
    }
    fn decode_extra(&mut self, data: &[u8]) -> Result<[u8; 32]> {
        let (digest, data) = data.split_at_checked(32).ok_or(Invalid)?;
        let mut r = Reader {
            data,
            entities: self.ordered_keys().into_iter().collect(),
        };
        let h = self.storage.host().ok_or(Invalid)?;
        if r.get::<u32>()? != VERSION || r.get::<f32>()? != h.driver().dt {
            return Err(Invalid);
        }
        self.network.area_exits = r.get()?;
        self.network.ecs_parked.clear();
        let mut owners = HashMap::new();
        h.world().visit_shapes(|id, body, _| {
            owners.insert(id, body);
        });
        let mut joints = BTreeSet::new();
        self.state.gravity = r.get()?;
        self.state.pending_pushes = r.get()?;
        self.state.moving_bodies = r.get()?;
        self.state.pending_rebase_contacts = r.get()?;
        self.state.per_contact_friction = r.get()?;
        self.state.last_step_dt = r.get()?;
        if !nonnegative_finite(self.state.last_step_dt) {
            return Err(Invalid);
        }
        self.state.initialized = r.get()?;
        self.state.writeback = r.get()?;
        self.state.visual_bodies.clear();
        self.state.retired_order.clear();
        self.state.errors.clear();
        self.state.joint_errors.clear();
        self.state.areas.errors.clear();
        self.state.areas.effects = Default::default();
        self.state.vehicle_supports.clear();
        self.state.written.clear();
        self.state.awake_dynamic.clear();
        self.state.persistent_loads.clear();
        self.state.velocity_kinematics.clear();
        self.state.kinematics.clear();
        if r.count::<Entity>()? != r.entities.len() {
            return Err(Invalid);
        }
        self.state.body_entities.clear();
        self.state.shape_entities.clear();
        self.state.zero_mask_entities.clear();
        self.state.compound_bounds.clear();
        self.state.posture_residuals.clear();
        for (key, e) in self.ordered_keys() {
            if r.get::<Entity>()? != e {
                return Err(Invalid);
            }
            self.network.epochs.insert(e, r.get()?);
            let body = self
                .state
                .bodies
                .remove(&e)
                .or_else(|| self.network.parked.remove(&e));
            if r.get::<bool>()? != body.is_some() {
                return Err(Invalid);
            }
            if let Some(mut b) = body {
                b.body_id = h.body_id(key).ok_or(Invalid)?;
                if h.world().body_user_data(b.body_id) != Some(key.network_id.get()) {
                    return Err(Invalid);
                }
                if r.get()? {
                    if !h.quarantine().is_quarantined(key) {
                        return Err(Invalid);
                    }
                    self.network.ecs_parked.insert(e);
                }
                b.pose.previous = r.get()?;
                b.pose.current = r.get()?;
                b.pose.character_target = r.get()?;
                b.pose.snap = r.get()?;
                b.pose.tick = r.get()?;
                b.last_velocity = r.get()?;
                b.damping = r.get()?;
                b.gravity_scale = r.get()?;
                b.user_force = r.get()?;
                b.user_torque = r.get()?;
                b.cached_mass = r.get()?;
                b.cached_local_com = r.get()?;
                b.mass_version = r.get()?;
                b.kinematic_vel = r.get()?;
                b.parented_position = r.get()?;
                b.sleeping = r.get()?;
                b.was_awake = r.get()?;
                b.applied_damping = r.get()?;
                b.applied_gravity_scale = r.get()?;
                b.step_force.force = r.get()?;
                b.step_force.torque = r.get()?;
                b.cached_local_inertia.xx = r.get()?;
                b.cached_local_inertia.yy = r.get()?;
                b.cached_local_inertia.zz = r.get()?;
                b.cached_local_inertia.xy = r.get()?;
                b.cached_local_inertia.xz = r.get()?;
                b.cached_local_inertia.yz = r.get()?;
                b.pending_kinematic_target = r.get()?;
                b.vehicle_quiet_time = r.get()?;
                if ![
                    b.damping.0,
                    b.damping.1,
                    b.applied_damping.0,
                    b.applied_damping.1,
                    b.cached_mass,
                    b.vehicle_quiet_time,
                ]
                .into_iter()
                .all(nonnegative_finite)
                    || (b.cached_mass > 0.0 && !b.cached_local_inertia.is_positive_definite_f64())
                {
                    return Err(Invalid);
                }
                b.pose.visual = None;
                b.velocity_written = None;
                b.transform_written = None;
                b.sleeping_written = None;
                let parked = h.quarantine().is_quarantined(key);
                let shapes: Vec<(usize, ShapeId)> = r.get()?;
                if shapes.len() != b.collider.as_ref().map_or(0, |c| c.shapes.len()) {
                    return Err(Invalid);
                }
                if let Some(c) = &mut b.collider {
                    for (expected, (sh, (part, id))) in c.shapes.iter_mut().zip(shapes).enumerate()
                    {
                        if part != expected {
                            return Err(Invalid);
                        }
                        if owners.remove(&id) != Some(b.body_id)
                            || h.world()
                                .shape(id)
                                .is_none_or(|s| s.user_data != key.network_id.get())
                        {
                            return Err(Invalid);
                        }
                        *sh = id;
                        if !parked && self.state.shape_entities.insert(id, e).is_some() {
                            return Err(Invalid);
                        }
                    }
                    if !parked && (c.groups.memberships.0 == 0 || c.groups.filters.0 == 0) {
                        self.state.zero_mask_entities.insert(e);
                    }
                }
                if parked {
                    self.state.retired_order.insert(e, b.order);
                    self.network.parked.insert(e, b);
                } else {
                    self.state.body_entities.insert(b.body_id, e);
                    if b.motion == RigidBodyMode::Dynamic
                        && h.world().is_body_awake(b.body_id) == Some(true)
                    {
                        self.state.awake_dynamic.push(e);
                    }
                    if b.motion == RigidBodyMode::KinematicVelocity {
                        self.state.velocity_kinematics.insert(e);
                    }
                    if matches!(
                        b.motion,
                        RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity
                    ) {
                        self.state.kinematics.insert(e);
                    }
                    self.state.bodies.insert(e, b);
                }
            }
            match (
                self.state.joints.get_mut(&e),
                r.get::<Option<(JointId, ((u64, u64), f32))>>()?,
            ) {
                (None, None) => {}
                (Some(j), Some((id, (versions, angle))))
                    if joints.insert((id.index, id.generation)) =>
                {
                    let endpoint = |e| {
                        h.body_id(*self.network.keys.get(&e).ok_or(Invalid)?)
                            .ok_or(Invalid)
                    };
                    let bodies = (endpoint(j.spec.first)?, endpoint(j.spec.second)?);
                    let desc = h.world().joint_desc(id).ok_or(Invalid)?;
                    if (desc.body_a, desc.body_b) != bodies {
                        return Err(Invalid);
                    }
                    j.endpoint_bodies = bodies;
                    j.endpoint_mass_versions = versions;
                    j.revolute_angle = angle;
                    j.joint_id = id;
                }
                _ => return Err(Invalid),
            }
            if let Some(value) = r.get()? {
                self.state.posture_residuals.insert(e, value);
            }

            self.state.index_loads(e);
            self.state.index_compound(e)?;
            if let Some(effect) = r.get::<Option<BodyForces>>()? {
                if !self.state.bodies.contains_key(&e)
                    || !nonnegative_finite(effect.linear_damping)
                    || !nonnegative_finite(effect.angular_damping)
                {
                    return Err(Invalid);
                }
                self.state.areas.effects.applied.insert(e, effect);
            }
            if r.get::<bool>()? != self.state.velocity_kinematics.contains(&e) {
                return Err(Invalid);
            }
        }
        if !owners.is_empty()
            || h.entities().len() != self.state.bodies.len() + self.network.parked.len()
        {
            return Err(Invalid);
        }
        self.state.pending_wakes = r.get()?;
        let mut seen = EntityHashSet::default();
        for list in [
            &self.state.moving_bodies,
            &self.state.writeback,
            &self.state.pending_wakes,
        ] {
            seen.clear();
            if !list
                .iter()
                .all(|e| self.state.bodies.contains_key(e) && seen.insert(*e))
            {
                return Err(Invalid);
            }
        }
        let mut authored = BTreeMap::new();
        for (&e, &uuid) in &self.network.wheel_ids {
            if !self.network.keys.contains_key(&e)
                && authored.insert(uuid.as_uuid().as_u64_pair(), e).is_some()
            {
                return Err(Invalid);
            }
        }
        for _ in 0..r.count::<(Entity, Support)>()? {
            let e = if r.get()? {
                *authored.get(&r.get::<(u64, u64)>()?).ok_or(Invalid)?
            } else {
                r.get::<Entity>()?
            };
            if self.state.vehicle_supports.insert(e, r.get()?).is_some() {
                return Err(Invalid);
            }
        }
        self.state.reconcile_ecs = true;
        self.state.active_contacts = Default::default();
        for pair in r.get::<Vec<ContactPair<Vec3>>>()? {
            self.state
                .active_contacts
                .transition(pair, true)
                .ok_or(Invalid)?;
        }
        self.state.active_shape_pairs.clear();
        for _ in 0..r.count::<((Entity, Entity), (bool, usize))>()? {
            let (a, b): (Entity, Entity) = r.get()?;
            if self.network.require_key(a)? >= self.network.require_key(b)? {
                return Err(Invalid);
            }
            let sensor = r.get()?;
            let shape = |e, part: usize| {
                let c = self
                    .state
                    .bodies
                    .get(&e)
                    .and_then(|b| b.collider.as_ref())
                    .ok_or(Invalid)?;
                c.shapes.get(part).copied().ok_or(Invalid)
            };
            let mut pairs = BTreeSet::new();
            for _ in 0..r.count::<(usize, usize)>()? {
                let (i, j) = r.get()?;
                if !pairs.insert(canonical_shape_pair(shape(a, i)?, shape(b, j)?)) {
                    return Err(Invalid);
                }
            }
            if pairs.is_empty() || self.state.active_shape_pairs.is_active(a, b, sensor) {
                return Err(Invalid);
            }
            self.state
                .active_shape_pairs
                .replace_pairs(a, b, sensor, pairs);
        }
        self.state.areas.overlaps = Default::default();
        self.state
            .areas
            .overlaps
            .update(r.get()?, |a, b| (a, b), |_, _, _| {});
        if !r.data.is_empty() {
            return Err(Invalid);
        }
        digest.try_into().map_err(|_| Invalid)
    }
}

impl Collider3d {
    fn encode_geometry(&self, out: &mut FixedBytes<'_>) {
        match self {
            Self::Cuboid { half_extents } => {
                out.tag(0);
                out.floats(half_extents.to_array());
            }
            Self::Sphere { radius } => {
                out.tag(1);
                out.f32(*radius);
            }
            Self::CapsuleY {
                half_height,
                radius,
            }
            | Self::CylinderY {
                half_height,
                radius,
            } => {
                out.tag(if matches!(self, Self::CapsuleY { .. }) {
                    2
                } else {
                    3
                });
                out.floats([*half_height, *radius]);
            }
            Self::ConvexHull { points } => {
                out.tag(4);
                out.len_prefix(points.len());
                for v in points.iter() {
                    out.floats(v.to_array());
                }
            }
            Self::TriMesh { vertices, indices } => {
                out.tag(5);
                out.len_prefix(vertices.len());
                for v in vertices.iter() {
                    out.floats(v.to_array());
                }
                out.len_prefix(indices.len());
                for &i in indices.iter().flatten() {
                    out.u64(i.into());
                }
            }
            Self::Heightfield {
                rows,
                columns,
                heights,
                scale,
            } => {
                out.tag(6);
                out.u64(*rows as u64);
                out.u64(*columns as u64);
                out.floats(scale.to_array());
                out.len_prefix(heights.len());
                for &v in heights.iter() {
                    out.f32(v);
                }
            }
        }
    }
}
