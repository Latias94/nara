//! Versioned continuation data following the native host checkpoint. The candidate App
//! supplies authored collider and joint definitions, indexed by stable keys.
use super::*;
use PhysicsError2d::CheckpointFailed as Invalid;
use std::collections::BTreeSet;
type Result<T> = std::result::Result<T, PhysicsError2d>;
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
vector!(Vec2);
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
record!(PhysicsPose2d, translation, rotation);
record!(Velocity2d, linear, angular);
record!(
    CharacterPush,
    push_dynamic_bodies,
    character_mass,
    max_push_mass,
    push_impulse_scale
);
record!(
    PendingCharacterPush<Vec2>,
    target_entity,
    local_point,
    direction,
    velocity,
    push
);
record!(
    ContactPair<Vec2>,
    a,
    b,
    point,
    normal,
    penetration,
    is_sensor
);
vector!(nara_core::Vec3);
vector!(nara_core::Quat);
record!(Transform, translation, rotation, scale);
record!(MotorTarget, before, target, written);
record!(BaryxCharPassage, explicit, natural);
impl PhysicsWorld2d {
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
impl BaryxWorld2d {
    // The full digest in the extra header binds the candidate's committed definitions
    // to the imported native handles, including the ordered part-to-handle mapping.
    pub(super) fn encode_topology(&self, e: Entity, out: &mut FixedBytes<'_>) {
        let body = self
            .state
            .bodies
            .get(&e)
            .or_else(|| self.network.parked.get(&e));
        out.option(body.and_then(|b| b.collider.as_ref()), |out, c| {
            match &c.spec {
                ColliderSpec::Primitive(shape) => {
                    out.tag(0);
                    shape.encode_geometry(out);
                }
                ColliderSpec::Compound(parts) => {
                    out.tag(1);
                    parts.encode_checkpoint(out);
                }
            }
            out.len_prefix(c.shapes.len());
            for sh in &c.shapes {
                let id = sh.id;
                out.u64(sh.part_index as u64);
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
        w.put(2u32)?;
        w.put(self.storage.host().ok_or(Invalid)?.driver().dt)?;
        self.network.area_exits.write(&mut w)?;
        self.state.gravity.write(&mut w)?;
        self.state.pending_pushes.write(&mut w)?;
        self.state.moving_bodies.write(&mut w)?;
        self.state.pending_rebase_contacts.write(&mut w)?;
        self.state.configured.write(&mut w)?;
        self.state.custom_gravity.write(&mut w)?;
        self.state.pixels_per_meter.write(&mut w)?;
        self.state.committed_tick.write(&mut w)?;
        for pairs in [&self.state.one_way_exits, &self.state.solver_passages] {
            let mut sorted: Vec<_> = pairs.iter().copied().collect();
            sorted.sort_by_key(|(a, b)| (self.network.keys[a], self.network.keys[b]));
            w.put(sorted)?;
        }
        let keys = self.ordered_keys();
        w.put(keys.len())?;
        for (_, e) in keys {
            w.put(e)?;
            w.put(self.network.epochs[&e])?;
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
                b.parked.write(&mut w)?;
                b.explicit_body.write(&mut w)?;
                b.accepted.write(&mut w)?;
                b.local_target.write(&mut w)?;
                b.world_target.write(&mut w)?;
                b.active_damping.write(&mut w)?;
                b.active_gravity_scale.write(&mut w)?;
                b.cached_inertia.write(&mut w)?;
                let shapes: Vec<(usize, ShapeId)> = b
                    .collider
                    .iter()
                    .flat_map(|c| c.shapes.iter().map(|sh| (sh.part_index, sh.id)))
                    .collect();
                w.put(shapes)?;
            }
            w.put(
                self.state
                    .joints
                    .get(&e)
                    .map(|j| (j.joint_id, (j.mass_ver_a, j.mass_ver_b))),
            )?;
            w.put(self.state.posture_residuals.get(&e).copied())?;
            let passages = self.state.one_way_passages.get(&e);
            w.put(passages.map_or(0, BTreeMap::len))?;
            if let Some(map) = passages {
                let mut sorted: Vec<_> = map.iter().collect();
                sorted.sort_by_key(|&(&e, _)| self.network.keys[&e]);
                for (&platform, passage) in sorted {
                    w.put(platform)?;
                    passage.write(&mut w)?;
                }
            }
            w.put(
                self.state
                    .areas
                    .applied
                    .get(&e)
                    .map(|&(a, b, c, d)| ((a, b), (c, d))),
            )?;
        }
        let key = |e: Entity| self.network.keys[&e];
        let mut contacts: Vec<_> = self
            .state
            .active_contacts
            .values()
            .map(|p| p.ordered_by(key))
            .collect();
        contacts.sort_by_key(|p| (key(p.a), key(p.b), p.is_sensor));
        w.put(contacts)?;
        // Native shape IDs are local to the snapshot. Pair entries use authored part indices.
        let mut parts = HashMap::new();
        for (&e, body) in &self.state.bodies {
            if let Some(c) = &body.collider {
                for sh in &c.shapes {
                    parts.insert(shape_key_2d(sh.id), (e, sh.part_index));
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
        groups.sort_by_key(|&((a, b), (sensor, _))| (key(a), key(b), sensor));
        w.put(groups)?;
        let mut overlaps: Vec<_> = self.state.areas.overlaps.pairs().collect();
        overlaps.sort_by_key(|&(a, b)| (key(a), key(b)));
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
        if r.get::<u32>()? != 2 || r.get::<f32>()? != h.driver().dt {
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
        self.state.configured = r.get()?;
        self.state.custom_gravity = r.get()?;
        if r.get::<f32>()? != self.state.pixels_per_meter {
            return Err(Invalid);
        }
        self.state.committed_tick = r.get()?;
        self.state.one_way_exits = r.get()?;
        self.state.solver_passages = r.get()?;
        self.state.visual_bodies.clear();
        self.state.retired_order.clear();
        self.state.one_way_passages.clear();
        self.state.areas.applied.clear();
        if r.count()? != r.entities.len() {
            return Err(Invalid);
        }
        self.state.body_entities.clear();
        self.state.shape_entities.clear();
        self.state.zero_mask_entities.clear();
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
                b.parked = r.get()?;
                b.explicit_body = r.get()?;
                b.accepted = r.get()?;
                b.local_target = r.get()?;
                b.world_target = r.get()?;
                b.active_damping = r.get()?;
                b.active_gravity_scale = r.get()?;
                b.cached_inertia = r.get()?;
                b.pose.visual = None;
                b.written = None;
                b.sync_rolled_back = false;
                let parked = h.quarantine().is_quarantined(key);
                let shapes: Vec<(usize, ShapeId)> = r.get()?;
                if shapes.len() != b.collider.as_ref().map_or(0, |c| c.shapes.len()) {
                    return Err(Invalid);
                }
                if let Some(c) = &mut b.collider {
                    for (sh, (part, id)) in c.shapes.iter_mut().zip(shapes) {
                        if part != sh.part_index {
                            return Err(Invalid);
                        }
                        if owners.remove(&id) != Some(b.body_id)
                            || h.world()
                                .shape(id)
                                .is_none_or(|s| s.user_data != key.network_id.get())
                        {
                            return Err(Invalid);
                        }
                        sh.id = id;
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
                    self.state.bodies.insert(e, b);
                }
            }
            match (
                self.state.joints.get_mut(&e),
                r.get::<Option<(JointId, (u64, u64))>>()?,
            ) {
                (None, None) => {}
                (Some(j), Some((id, versions))) if joints.insert((id.index, id.generation)) => {
                    let endpoint = |e| {
                        h.body_id(*self.network.keys.get(&e).ok_or(Invalid)?)
                            .ok_or(Invalid)
                    };
                    let bodies = (endpoint(j.spec.first)?, endpoint(j.spec.second)?);
                    let desc = h.world().joint_desc(id).ok_or(Invalid)?;
                    if (desc.body_a, desc.body_b) != bodies {
                        return Err(Invalid);
                    }
                    (j.body_a, j.body_b) = bodies;
                    (j.mass_ver_a, j.mass_ver_b) = versions;
                    j.joint_id = id;
                }
                _ => return Err(Invalid),
            }
            if let Some(value) = r.get()? {
                self.state.posture_residuals.insert(e, value);
            }
            for _ in 0..r.count()? {
                let platform = r.get()?;
                self.state
                    .one_way_passages
                    .entry(e)
                    .or_default()
                    .insert(platform, r.get()?);
            }
            if let Some(((a, b), (c, d))) = r.get()? {
                self.state.areas.applied.insert(e, (a, b, c, d));
            }
        }
        if !owners.is_empty()
            || h.entities().len() != self.state.bodies.len() + self.network.parked.len()
        {
            return Err(Invalid);
        }
        self.state.synchronized = false;
        self.state.active_contacts = Default::default();
        for pair in r.get::<Vec<ContactPair<Vec2>>>()? {
            self.state
                .active_contacts
                .transition(pair, true)
                .ok_or(Invalid)?;
        }
        self.state.active_shape_pairs.clear();
        for _ in 0..r.count()? {
            let (a, b): (Entity, Entity) = r.get()?;
            if self.network.keys[&a] >= self.network.keys[&b] {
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
                c.shapes
                    .iter()
                    .find(|sh| sh.part_index == part)
                    .map(|sh| sh.id)
                    .ok_or(Invalid)
            };
            let mut pairs = BTreeSet::new();
            for _ in 0..r.count()? {
                let (i, j) = r.get()?;
                if !pairs.insert(canonical_shape_pair_2d(shape(a, i)?, shape(b, j)?)) {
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
