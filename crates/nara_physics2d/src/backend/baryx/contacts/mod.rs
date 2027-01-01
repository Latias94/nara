use super::one_way::OneWayShape;
use super::*;
use nara_physics::{canonical_entity_pair, prefer_contact};

use nara_physics::contacts::{ContactSource, contact_source};
pub(super) type ShapeKey2d = (u32, u32);
pub(super) type ShapePairKey2d = (ShapeKey2d, ShapeKey2d);

#[inline]
pub(super) fn shape_key_2d(id: ShapeId) -> ShapeKey2d {
    (id.index, id.generation)
}

#[inline]
pub(super) fn canonical_shape_pair_2d(a: ShapeId, b: ShapeId) -> ShapePairKey2d {
    let ka = shape_key_2d(a);
    let kb = shape_key_2d(b);
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

mod query;
mod telemetry;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
struct PairForceAccum2d {
    point: Vec2,
    strongest_normal: Vec2,
    force_vec: Vec2,
    total_n: f32,
    max_n: f32,
    total_t: f32,
}

struct ManifoldSample {
    pair: (Entity, Entity),
    parts: (u32, u32),
    point: Vec2,
    deepest_point: Vec2,
    normal: Vec2,
    penetration: f32,
    normal_sum: f32,
    peak: f32,
    tangent_sum: f32,
    awake: bool,
}

#[derive(Default)]
pub(super) struct ContactScratch {
    pub(super) retiring: EntityHashSet,
    pub(super) old_motion: EntityHashMap<RigidBodyMode>,
    samples: Vec<ManifoldSample>,
    sample_by_shape: HashMap<ShapePairKey2d, usize>,
    force_pairs: Vec<((Entity, Entity), PairForceAccum2d)>,
    manifold_geom: HashMap<(Entity, Entity), (Vec2, Vec2, f32)>,
    active_forces: HashMap<(Entity, Entity), PairForceAccum2d>,
}

impl BaryxWorld2d {
    pub(super) fn flush_contact_retirements(&mut self) {
        let retiring = &mut self.scratch.contacts.retiring;
        self.state.active_contacts.retire_entities(
            retiring,
            &mut self.state.active_shape_pairs,
            &mut self.state.pending_rebase_contacts,
        );
        retiring.clear();
        let edits = &mut self.scratch.contacts.old_motion;
        self.state.active_contacts.retire_changed_sources(
            edits,
            |entity| {
                let body = self.state.bodies.get(&entity)?;
                Some((body.motion, body.collider.as_ref()?.sensor))
            },
            &mut self.state.active_shape_pairs,
            &mut self.state.pending_rebase_contacts,
        );
        edits.clear();
    }
}
