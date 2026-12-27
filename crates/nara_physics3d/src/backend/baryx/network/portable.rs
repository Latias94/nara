//! Versioned continuation data inside the Host extra section. The candidate App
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
trait Wire: Sized {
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
    fn count(&mut self) -> Result<usize> {
        let n = u32::read(self)? as usize;
        if n > self.data.len() {
            return Err(Invalid);
        }
        Ok(n)
    }
}
macro_rules! number {
    ($t:ty) => {
        impl Wire for $t {
            fn write(&self, w: &mut Writer) -> Result<()> {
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
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(u32::try_from(*self).map_err(|_| Invalid)?)
    }
    fn read(r: &mut Reader) -> Result<Self> {
        Ok(u32::read(r)? as usize)
    }
}
impl Wire for bool {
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
    fn write(&self, w: &mut Writer) -> Result<()> {
        self.0.write(w)?;
        self.1.write(w)
    }
    fn read(r: &mut Reader) -> Result<Self> {
        Ok((r.get()?, r.get()?))
    }
}
impl<T: Wire + Ord> Wire for BTreeSet<T> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.len())?;
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        let mut out = Self::new();
        for _ in 0..r.count()? {
            if !out.insert(r.get()?) {
                return Err(Invalid);
            }
        }
        Ok(out)
    }
}
impl<T: Wire> Wire for Vec<T> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.len())?;
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        (0..r.count()?).map(|_| r.get()).collect()
    }
}
impl<T: Wire + Default + Copy, const N: usize> Wire for [T; N] {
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
macro_rules! record {
    ($t:ty,$($f:ident),+) => {
        impl Wire for $t {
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
    CharacterPush,
    push_dynamic_bodies,
    character_mass,
    max_push_mass,
    push_impulse_scale
);
record!(
    BaryxPendingPush,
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
        // Stage the extra section only for this synchronous Host encode. Never
        // hold the lock across the callback or overwrite another reader's export.
        {
            let mut section = h.driver().portable.lock().map_err(|_| Invalid)?;
            if !section.is_empty() {
                return Err(Invalid);
            }
            *section = extra;
        }
        let mut out = Vec::new();
        let result = h.encode_checkpoint(&mut out);
        *h.driver().portable.lock().map_err(|_| Invalid)? = Vec::new();
        result.map_err(network_error)?;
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
        let frame = h.decode_checkpoint(data).map_err(network_error)?;
        let extra = std::mem::take(h.driver_mut().portable.get_mut().map_err(|_| Invalid)?);
        let expected = b.decode_extra(&extra)?;
        if candidate.networked_full_digest()? != expected {
            return Err(Invalid);
        }
        *self = candidate;
        Ok(frame)
    }
}
impl BaryxWorld3d {
    fn encode_extra(&self, digest: [u8; 32]) -> Result<Vec<u8>> {
        let mut w = Writer {
            data: digest.to_vec(),
            keys: &self.network.keys,
        };
        w.put(1u32)?;
        w.put(self.storage.host().ok_or(Invalid)?.driver().dt)?;
        self.gravity.write(&mut w)?;
        self.pending_pushes.write(&mut w)?;
        self.moving_bodies.write(&mut w)?;
        self.pending_rebase_contacts.write(&mut w)?;
        self.per_contact_friction.write(&mut w)?;
        self.last_step_dt.write(&mut w)?;
        self.initialized.write(&mut w)?;
        self.writeback.write(&mut w)?;
        let keys = self.ordered_keys();
        w.put(keys.len())?;
        for (_, e) in keys {
            w.put(e)?;
            w.put(self.network.epochs[&e])?;
            let body = self.bodies.get(&e).or_else(|| self.network.parked.get(&e));
            w.put(body.is_some())?;
            if let Some(b) = body {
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
                let shapes: Vec<ShapeId> = b
                    .collider
                    .iter()
                    .flat_map(|c| c.shapes.iter().copied())
                    .collect();
                w.put(shapes)?;
            }
            w.put(
                self.joints
                    .get(&e)
                    .map(|j| (j.joint_id, j.endpoint_mass_versions)),
            )?;
            w.put(self.posture_residuals.get(&e).copied())?;
            w.put(self.vehicle_supports.get(&e).copied())?;
            w.put(self.velocity_kinematics.contains(&e))?;
        }
        let contacts: Vec<_> = self.active_contacts.values().copied().collect();
        w.put(contacts)?;
        w.put(self.active_shape_pairs.len())?;
        for (&(a, b, sensor), pairs) in &self.active_shape_pairs {
            w.put((a, b))?;
            w.put(sensor)?;
            pairs.write(&mut w)?;
        }
        w.put(self.areas.overlaps.pairs().collect::<Vec<_>>())?;
        Ok(w.data)
    }
    fn decode_extra(&mut self, data: &[u8]) -> Result<[u8; 32]> {
        let (digest, data) = data.split_at_checked(32).ok_or(Invalid)?;
        let mut r = Reader {
            data,
            entities: self.ordered_keys().into_iter().collect(),
        };
        let h = self.storage.host().ok_or(Invalid)?;
        if r.get::<u32>()? != 1 || r.get::<f32>()? != h.driver().dt {
            return Err(Invalid);
        }
        self.gravity = r.get()?;
        self.pending_pushes = r.get()?;
        self.moving_bodies = r.get()?;
        self.pending_rebase_contacts = r.get()?;
        self.per_contact_friction = r.get()?;
        self.last_step_dt = r.get()?;
        self.initialized = r.get()?;
        self.writeback = r.get()?;
        self.visual_bodies.clear();
        self.retired_order.clear();
        self.vehicle_supports.clear();
        self.written.clear();
        self.velocity_kinematics.clear();
        if r.count()? != r.entities.len() {
            return Err(Invalid);
        }
        self.body_entities.clear();
        self.shape_entities.clear();
        self.zero_mask_entities.clear();
        self.posture_residuals.clear();
        for (key, e) in self.ordered_keys() {
            if r.get::<Entity>()? != e {
                return Err(Invalid);
            }
            self.network.epochs.insert(e, r.get()?);
            let body = self
                .bodies
                .remove(&e)
                .or_else(|| self.network.parked.remove(&e));
            if r.get::<bool>()? != body.is_some() {
                return Err(Invalid);
            }
            if let Some(mut b) = body {
                b.body_id = h.body_id(key).ok_or(Invalid)?;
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
                b.pose.visual = None;
                b.velocity_written = None;
                b.transform_written = None;
                b.sleeping_written = None;
                let parked = h.quarantine().is_quarantined(key);
                let shapes: Vec<ShapeId> = r.get()?;
                if shapes.len() != b.collider.as_ref().map_or(0, |c| c.shapes.len()) {
                    return Err(Invalid);
                }
                if let Some(c) = &mut b.collider {
                    for (sh, id) in c.shapes.iter_mut().zip(shapes) {
                        if h.world()
                            .shape(id)
                            .is_none_or(|s| s.user_data != key.network_id.get())
                        {
                            return Err(Invalid);
                        }
                        *sh = id;
                        if !parked && self.shape_entities.insert(id, e).is_some() {
                            return Err(Invalid);
                        }
                    }
                    if !parked && (c.groups.memberships.0 == 0 || c.groups.filters.0 == 0) {
                        self.zero_mask_entities.insert(e);
                    }
                }
                if parked {
                    self.network.parked.insert(e, b);
                } else {
                    self.body_entities.insert(b.body_id, e);
                    self.bodies.insert(e, b);
                }
            }
            match (
                self.joints.get_mut(&e),
                r.get::<Option<(JointId, (u64, u64))>>()?,
            ) {
                (None, None) => {}
                (Some(j), Some((id, versions))) if h.world().joint_desc(id).is_some() => {
                    let endpoint = |e| {
                        h.body_id(*self.network.keys.get(&e).ok_or(Invalid)?)
                            .ok_or(Invalid)
                    };
                    let bodies = (endpoint(j.spec.first)?, endpoint(j.spec.second)?);
                    j.endpoint_bodies = bodies;
                    j.endpoint_mass_versions = versions;
                    j.joint_id = id;
                }
                _ => return Err(Invalid),
            }
            if let Some(value) = r.get()? {
                self.posture_residuals.insert(e, value);
            }
            if let Some(s) = r.get()? {
                self.vehicle_supports.insert(e, s);
            }
            if r.get()? {
                self.velocity_kinematics.insert(e);
            }
        }
        if h.entities().len() != self.bodies.len() + self.network.parked.len() {
            return Err(Invalid);
        }
        self.active_contacts = Default::default();
        for pair in r.get::<Vec<ContactPair<Vec3>>>()? {
            self.active_contacts.transition(pair, true).ok_or(Invalid)?;
        }
        self.active_shape_pairs.clear();
        for _ in 0..r.count()? {
            let (a, b) = r.get()?;
            let sensor = r.get()?;
            let (a, b) = nara_physics::canonical_entity_pair(a, b);
            if self
                .active_shape_pairs
                .insert((a, b, sensor), r.get()?)
                .is_some()
            {
                return Err(Invalid);
            }
        }
        self.areas.overlaps = Default::default();
        self.areas
            .overlaps
            .update(r.get()?, |a, b| (a, b), |_, _, _| {});
        if !r.data.is_empty() {
            return Err(Invalid);
        }
        digest.try_into().map_err(|_| Invalid)
    }
}
