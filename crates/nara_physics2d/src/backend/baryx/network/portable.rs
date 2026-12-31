//! Versioned continuation data following the native host checkpoint. The candidate App
//! supplies authored collider and joint definitions, indexed by stable keys.
use super::super::areas::AppliedArea;
use super::*;
use crate::area::effects::AreaEffect;
use PhysicsError2d::CheckpointFailed as Invalid;
use std::collections::BTreeSet;
type Result<T> = std::result::Result<T, PhysicsError2d>;
struct Writer<'a> {
    data: Vec<u8>,
    bindings: &'a NetworkBindings,
}
struct Reader<'a> {
    data: &'a [u8],
    entities: &'a HashMap<EntityKey, Entity>,
}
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
        if T::MIN_WIRE_BYTES == 0 || n > self.data.len() / T::MIN_WIRE_BYTES {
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
        let k = w.bindings.require_key(*self)?;
        w.put(k.network_id.get())?;
        w.put(k.spawn_incarnation)
    }
    fn read(r: &mut Reader) -> Result<Self> {
        let k = EntityKey::try_from_raw(r.get()?, r.get()?).ok_or(Invalid)?;
        r.entities.get(&k).copied().ok_or(Invalid)
    }
}
impl<T: Wire> Wire for Option<T> {
    const MIN_WIRE_BYTES: usize = bool::MIN_WIRE_BYTES;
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
    ($t:ty, $n:expr) => {
        impl Wire for $t {
            const MIN_WIRE_BYTES: usize = <[f32; $n]>::MIN_WIRE_BYTES;
            fn write(&self, w: &mut Writer) -> Result<()> {
                w.put(self.to_array())
            }
            fn read(r: &mut Reader) -> Result<Self> {
                Ok(Self::from_array(r.get()?))
            }
        }
    };
}
vector!(Vec2, 2);
vector!(nara_core::Vec3, 3);
vector!(nara_core::Quat, 4);
macro_rules! record {
    ($t:ty, $($f:ident: $ty:ty),+ $(,)?) => {
        impl Wire for $t {
            const MIN_WIRE_BYTES: usize = 0 $(+ <$ty>::MIN_WIRE_BYTES)+;
            fn write(&self, w: &mut Writer) -> Result<()> {
                $(self.$f.write(w)?;)+
                Ok(())
            }
            fn read(r: &mut Reader) -> Result<Self> {
                Ok(Self { $($f: r.get::<$ty>()?,)+ })
            }
        }
    };
}
record!(AreaEffect, gravity_scale: f32, damping: [f32; 2], extra_force: Vec2);
record!(AppliedArea, effect: AreaEffect, resting: f32);
record!(ShapeId, index: u32, generation: u32);
record!(JointId, index: u32, generation: u32);
record!(PhysicsPose2d, translation: Vec2, rotation: f32);
record!(Velocity2d, linear: Vec2, angular: f32);
record!(
    CharacterPush,
    push_dynamic_bodies: bool,
    character_mass: f32,
    max_push_mass: Option<f32>,
    push_impulse_scale: f32,
);
record!(
    PendingCharacterPush<Vec2>,
    target_entity: Entity,
    local_point: Vec2,
    direction: Vec2,
    velocity: Vec2,
    push: CharacterPush,
);
record!(
    ContactPair<Vec2>,
    a: Entity,
    b: Entity,
    point: Vec2,
    normal: Vec2,
    penetration: f32,
    is_sensor: bool,
);
record!(
    Transform,
    translation: nara_core::Vec3,
    rotation: nara_core::Quat,
    scale: nara_core::Vec3,
);
record!(MotorTarget, before: Transform, target: PhysicsPose2d, written: Transform);
record!(BaryxCharPassage, explicit: bool, natural: BTreeSet<usize>);
record!(LockedAxes2d, lock_translation_x: bool, lock_translation_y: bool, lock_rotation: bool);
record!(PhysicsMaterial, friction: f32, restitution: f32);
record!(OneWayCollider2d, normal: Vec2, surface_tolerance: f32);
record!(MassProperties2d, mass: ColliderMass2d, center_of_mass: Option<Vec2>);
impl Wire for ColliderMass2d {
    const MIN_WIRE_BYTES: usize = <(bool, f32)>::MIN_WIRE_BYTES;
    fn write(&self, w: &mut Writer) -> Result<()> {
        match *self {
            Self::Mass(x) => w.put((false, x)),
            Self::Density(x) => w.put((true, x)),
        }
    }
    fn read(r: &mut Reader) -> Result<Self> {
        let (density, x) = r.get::<(bool, f32)>()?;
        if !positive_finite(x) {
            return Err(Invalid);
        }
        Ok(if density {
            Self::Density(x)
        } else {
            Self::Mass(x)
        })
    }
}
impl Wire for Affine2 {
    const MIN_WIRE_BYTES: usize = <[f32; 6]>::MIN_WIRE_BYTES;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.to_cols_array())
    }
    fn read(r: &mut Reader) -> Result<Self> {
        Ok(Self::from_cols_array(&r.get()?))
    }
}
impl Wire for RigidBodyMode {
    const MIN_WIRE_BYTES: usize = u32::MIN_WIRE_BYTES;
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(match self {
            Self::Static => 0u32,
            Self::KinematicPosition => 1,
            Self::Dynamic => 2,
            Self::KinematicVelocity => 3,
        })
    }
    fn read(r: &mut Reader) -> Result<Self> {
        match r.get::<u32>()? {
            0 => Ok(Self::Static),
            1 => Ok(Self::KinematicPosition),
            2 => Ok(Self::Dynamic),
            3 => Ok(Self::KinematicVelocity),
            _ => Err(Invalid),
        }
    }
}
const VERSION: u32 = 1;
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
            out.option(c.mass, |out, properties| {
                match properties.mass {
                    ColliderMass2d::Mass(value) => {
                        out.tag(0);
                        out.f32(value);
                    }
                    ColliderMass2d::Density(value) => {
                        out.tag(1);
                        out.f32(value);
                    }
                }
                out.option(properties.center_of_mass, |out, center| {
                    out.floats(center.to_array())
                });
            });
            out.len_prefix(c.shapes.len());
            for sh in &c.shapes {
                let id = sh.id;
                out.u64(sh.part_index as u64);
                out.flag(sh.zero_density);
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
            bindings: &self.network,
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
            .map(|&(pair, started)| (pair.for_checkpoint(key, Vec2::ZERO), started))
            .collect();
        transitions.sort_by_key(|(pair, _)| (key(pair.a), key(pair.b)));
        transitions.write(&mut w)?;
        self.state.configured.write(&mut w)?;
        self.state.custom_gravity.write(&mut w)?;
        self.state.pixels_per_meter.write(&mut w)?;
        self.state.committed_tick.write(&mut w)?;
        for pairs in [&self.state.one_way_exits, &self.state.solver_passages] {
            w.put(self.network.order_pairs(pairs.iter().copied())?)?;
        }
        let keys = self.ordered_keys();
        w.put(keys.len())?;
        for (_, e) in keys {
            w.put(e)?;
            w.put(self.network.epoch(e)?)?;
            let body = self
                .state
                .bodies
                .get(&e)
                .or_else(|| self.network.parked.get(&e));
            w.put(body.is_some())?;
            if let Some(b) = body {
                w.put(self.network.ecs_parked.contains(&e))?;
                b.deferred_position.write(&mut w)?;
                b.parent_axes.write(&mut w)?;
                b.motion.write(&mut w)?;
                b.locked_axes.write(&mut w)?;
                b.ccd.write(&mut w)?;
                if let Some(c) = &b.collider {
                    w.put(c.sensor)?;
                    w.put((c.groups.memberships.0, c.groups.filters.0))?;
                    w.put(c.material)?;
                    w.put(c.mass)?;
                    w.put(c.one_way)?;
                }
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
                let mut sorted = map
                    .iter()
                    .map(|(&e, p)| Ok((self.network.require_key(e)?, e, p)))
                    .collect::<Result<Vec<_>>>()?;
                sorted.sort_unstable_by_key(|p| p.0);
                for (_, platform, passage) in sorted {
                    w.put(platform)?;
                    passage.write(&mut w)?;
                }
            }
            w.put(self.state.areas.applied.get(&e).copied())?;
        }
        let mut contacts: Vec<_> = self
            .state
            .active_contacts
            .values()
            .map(|p| p.for_checkpoint(key, Vec2::ZERO))
            .collect();
        contacts.sort_unstable_by_key(|p| (key(p.a), key(p.b), p.is_sensor));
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
            entities: &self.network.entities,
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
        let mut seen = EntityHashSet::default();
        self.state.moving_bodies.retain(|&e| seen.insert(e));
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
        if r.count::<(Entity, u32)>()? != r.entities.len() {
            return Err(Invalid);
        }
        self.state.body_entities.clear();
        self.state.shape_entities.clear();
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
                b.deferred_position = r.get()?;
                if b.deferred_position.is_some() && !h.quarantine().is_quarantined(key) {
                    return Err(Invalid);
                }
                b.parent_axes = r.get()?;
                b.motion = r.get()?;
                b.locked_axes = r.get()?;
                b.ccd = r.get()?;
                if let Some(c) = &mut b.collider {
                    c.sensor = r.get()?;
                    c.groups = CollisionGroups2d::new(r.get()?, r.get()?);
                    c.material = r.get()?;
                    c.mass = r.get()?;
                    c.one_way = r.get()?;
                    if !c.material.is_valid() || c.one_way.is_some_and(|ow| ow.surface().is_err()) {
                        return Err(Invalid);
                    }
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
                if ![
                    b.cached_mass,
                    b.cached_inertia,
                    b.damping.0,
                    b.damping.1,
                    b.active_damping.0,
                    b.active_damping.1,
                ]
                .into_iter()
                .all(nonnegative_finite)
                {
                    return Err(Invalid);
                }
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
                    let endpoint = |e| h.body_id(self.network.require_key(e)?).ok_or(Invalid);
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
            for _ in 0..r.count::<(Entity, BaryxCharPassage)>()? {
                let platform = r.get()?;
                if self
                    .state
                    .one_way_passages
                    .entry(e)
                    .or_default()
                    .insert(platform, r.get()?)
                    .is_some()
                {
                    return Err(Invalid);
                }
            }
            if let Some(applied) = r.get::<Option<AppliedArea>>()? {
                if !applied.effect.damping.into_iter().all(nonnegative_finite)
                    || !nonnegative_finite(applied.resting)
                {
                    return Err(Invalid);
                }
                self.state.areas.applied.insert(e, applied);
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
        for _ in 0..r.count::<((Entity, Entity), (bool, BTreeSet<(usize, usize)>))>()? {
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
                c.shapes
                    .iter()
                    .find(|sh| sh.part_index == part)
                    .map(|sh| sh.id)
                    .ok_or(Invalid)
            };
            let mut pairs = BTreeSet::new();
            for _ in 0..r.count::<(usize, usize)>()? {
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
        self.state.rebuild_indices();
        digest.try_into().map_err(|_| Invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_bounds_are_per_element_and_floats_are_finite_in_both_directions() {
        let bindings = NetworkBindings::default();
        let mut w = Writer {
            data: vec![],
            bindings: &bindings,
        };
        assert!(w.put(f32::NAN).is_err());
        assert!(w.put(f64::INFINITY).is_err());
        assert!(w.data.is_empty());
        let bytes = f32::NEG_INFINITY.to_le_bytes();
        let mut r = Reader {
            data: &bytes,
            entities: &bindings.entities,
        };
        assert!(r.get::<f32>().is_err());
        let mut bytes = 2u32.to_le_bytes().to_vec();
        bytes.resize(4 + 2 * ContactPair::<Vec2>::MIN_WIRE_BYTES - 1, 0);
        r.data = &bytes;
        assert!(r.count::<ContactPair<Vec2>>().is_err());
        assert_eq!(r.data.len(), bytes.len() - 4);
    }
}
