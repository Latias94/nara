use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use nara_asset::{AssetSlotRevision, model::MorphDelta3d};
use nara_render_data_3d::MultiMesh3dInstance;

use super::{
    Aabb3d, Affine3A, Candidate, Closest, MeshAsset, MorphWeights3d, MultiMesh3d, SkinnedMesh, Vec3,
};
use crate::cache::ByteLru;

const CHUNK: usize = 64;

#[cfg(test)]
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Counters {
    pub builds: usize,
    pub morph_scans: usize,
    pub chunks: usize,
    pub candidates: usize,
}

#[cfg(test)]
thread_local! {
    pub(super) static COUNTERS: std::cell::Cell<Counters> = std::cell::Cell::default();
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    revision: u64,
    visible: usize,
    min: [u32; 3],
    max: [u32; 3],
}

struct Group {
    host: Option<LocalBounds>,
    chunks: Vec<Option<LocalBounds>>,
}

#[derive(Clone, Copy)]
struct LocalBounds {
    bounds: Aabb3d,
    magnitude: Vec3,
    // Component-wise maxima of the absolute instance basis columns. They map a change in
    // mesh-local pose extents to conservative host-local padding without rescanning instances.
    basis: [Vec3; 3],
}

fn absolute_transform(transform: Affine3A, extent: Vec3) -> Vec3 {
    let matrix = transform.matrix3;
    (matrix.x_axis.abs() * extent.x
        + matrix.y_axis.abs() * extent.y
        + matrix.z_axis.abs() * extent.z
        + transform.translation.abs())
    .into()
}

impl LocalBounds {
    fn union(self, other: Self) -> Self {
        Self {
            bounds: self.bounds.union(other.bounds),
            magnitude: self.magnitude.max(other.magnitude),
            basis: std::array::from_fn(|i| self.basis[i].max(other.basis[i])),
        }
    }

    fn world(self, parent: Affine3A, padding: Vec3, underflow: f32) -> Option<Aabb3d> {
        let mut bounds = self.bounds;
        let mut magnitude = self.magnitude;
        if padding != Vec3::ZERO {
            let [x, y, z] = self.basis;
            let amount =
                (x * padding.x + y * padding.y + z * padding.z) * (1.0 + 4.0 * f32::EPSILON);
            bounds = expand(bounds, amount)?;
            magnitude += amount;
        }
        // The narrow phase multiplies the affine matrices in f32 before transforming the box.
        // Bound dot-product rounding using absolute terms, even when translations cancel.
        let error =
            absolute_transform(parent, magnitude) * (8.0 * f32::EPSILON) + Vec3::splat(underflow);
        expand(bounds.transformed(parent)?, error)
    }
}

fn expand(bounds: Aabb3d, amount: Vec3) -> Option<Aabb3d> {
    if amount == Vec3::ZERO {
        return Some(bounds);
    }
    Aabb3d::new(
        Vec3::from_array((bounds.min() - amount).to_array().map(f32::next_down)),
        Vec3::from_array((bounds.max() + amount).to_array().map(f32::next_up)),
    )
}

// A reload preview can reuse an address and a published revision. Pin the geometry identity
// as well. Clones may share that identity but have different morph streams.
struct MorphExtents {
    _geometry: Weak<()>,
    revision: Option<AssetSlotRevision>,
    _inline: Option<Weak<MeshAsset>>,
    extents: Arc<[Vec3]>,
}

type ExtentsCache = ByteLru<(usize, usize), MorphExtents>;
static EXTENTS: LazyLock<Mutex<ExtentsCache>> =
    LazyLock::new(|| Mutex::new(ByteLru::new(1024 * 1024)));
static GROUPS: LazyLock<Mutex<ByteLru<Key, Arc<Group>>>> =
    LazyLock::new(|| Mutex::new(ByteLru::new(16 * 1024 * 1024)));
pub(super) fn clear_caches() {
    let old_extents = {
        let mut extents = EXTENTS.lock().unwrap_or_else(PoisonError::into_inner);
        let budget = extents.budget;
        std::mem::replace(&mut *extents, ByteLru::new(budget))
    };
    let old_groups = {
        let mut groups = GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
        let budget = groups.budget;
        std::mem::replace(&mut *groups, ByteLru::new(budget))
    };
    drop(old_extents);
    drop(old_groups);
}
fn morph_extents(
    mesh: &MeshAsset,
    multi: &MultiMesh3d,
    revision: Option<AssetSlotRevision>,
) -> Arc<[Vec3]> {
    let cache = || EXTENTS.lock().unwrap_or_else(PoisonError::into_inner);
    let geometry = mesh.geometry_identity();
    let key = (geometry.as_ptr().addr(), std::ptr::from_ref(mesh).addr());
    if let Some(entry) = cache().get(key)
        && entry.revision == revision
        && entry.extents.len() == mesh.morph_targets().len()
    {
        return Arc::clone(&entry.extents);
    }
    #[cfg(test)]
    COUNTERS.update(|c| Counters {
        morph_scans: c.morph_scans + 1,
        ..c
    });
    let extents: Arc<[Vec3]> = mesh
        .morph_targets()
        .iter()
        .map(|target| match &target.positions {
            None => Vec3::ZERO,
            Some(MorphDelta3d::Dense(values) | MorphDelta3d::Sparse { values, .. }) => values
                .iter()
                .fold(Vec3::ZERO, |max, delta| max.max(delta.abs())),
        })
        .collect();
    let bytes = 2 * size_of::<[usize; 2]>() + size_of_val(extents.as_ref());
    let mut evicted = Vec::new();
    {
        let mut guard = cache();
        guard.insert(
            key,
            MorphExtents {
                _geometry: geometry,
                revision,
                _inline: multi.mesh.inline_asset().map(Arc::downgrade),
                extents: Arc::clone(&extents),
            },
            bytes,
            &mut evicted,
        );
    }
    drop(evicted);
    extents
}

// Picking tests bind-pose geometry. Never let a displaced pose or an authored override
// shrink the broad phase below the original mesh. Sparse deltas implicitly include zero.
fn mesh_padding(
    mesh: &MeshAsset,
    multi: &MultiMesh3d,
    weights: Option<&MorphWeights3d>,
    skin: Option<&SkinnedMesh>,
    revision: Option<AssetSlotRevision>,
) -> Option<Vec3> {
    let mut bounds = mesh.bounds();
    if !mesh.morph_targets().is_empty() {
        let extents = morph_extents(mesh, multi, revision);
        for (i, &extent) in extents.iter().enumerate() {
            let weight = weights
                .and_then(|w| w.weights.get(i))
                .copied()
                .filter(|w| w.is_finite())
                .unwrap_or_else(|| mesh.default_morph_weights().get(i).copied().unwrap_or(0.0));
            if weight != 0.0 && extent != Vec3::ZERO {
                bounds = expand(
                    bounds,
                    Vec3::from_array((extent * weight.abs()).to_array().map(f32::next_up)),
                )?;
            }
        }
    }
    if mesh.attributes().skin.is_some()
        && let Some(skin) = skin
    {
        let bind = bounds;
        for joint in skin.joint_matrices() {
            bounds = bounds.union(bind.transformed(Affine3A::from_mat4(*joint))?);
        }
    }
    let base = mesh.bounds();
    let padding = (base.min() - bounds.min()).max(bounds.max() - base.max())
        + Vec3::splat(multi.displacement_margin.max(0.0));
    padding.is_finite().then_some(padding)
}

fn chunk_bounds(records: &[MultiMesh3dInstance], mesh: Aabb3d) -> Option<LocalBounds> {
    let mut aggregate: Option<LocalBounds> = None;
    for record in records {
        let bounds = record.bounds.map_or(mesh, |extra| mesh.union(extra));
        let matrix = record.transform.matrix3;
        let local = LocalBounds {
            basis: [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|v| v.abs().into()),
            bounds: bounds.transformed(record.transform)?,
            magnitude: absolute_transform(
                record.transform,
                bounds.min().abs().max(bounds.max().abs()),
            ),
        };
        aggregate = Some(aggregate.map_or(local, |prior| prior.union(local)));
    }
    aggregate
}

fn group(multi: &MultiMesh3d, bounds: Aabb3d) -> Arc<Group> {
    let records = multi.visible_instances();
    let key = Key {
        revision: multi.instances.revision(),
        visible: records.len(),
        min: bounds.min().to_array().map(|v| (v + 0.0).to_bits()),
        max: bounds.max().to_array().map(|v| (v + 0.0).to_bits()),
    };
    let cache = || GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(group) = cache().get(key) {
        return Arc::clone(group);
    }
    #[cfg(test)]
    COUNTERS.update(|c| Counters {
        builds: c.builds + 1,
        ..c
    });
    let chunks: Vec<_> = records
        .chunks(CHUNK)
        .map(|chunk| chunk_bounds(chunk, bounds))
        .collect();
    // One unbounded chunk disables host rejection, but other chunks can still be culled.
    let host = chunks
        .iter()
        .copied()
        .reduce(|a, b| Some(a?.union(b?)))
        .flatten();
    let bytes = size_of::<Group>()
        + 2 * size_of::<usize>()
        + chunks.capacity() * size_of::<Option<LocalBounds>>();
    let group = Arc::new(Group { host, chunks });
    let mut evicted = Vec::new();
    {
        let mut guard = cache();
        guard.insert(key, Arc::clone(&group), bytes, &mut evicted);
    }
    drop(evicted);
    group
}

pub(super) fn visit(
    closest: &mut Closest,
    host: Candidate<'_>,
    multi: &MultiMesh3d,
    weights: Option<&MorphWeights3d>,
    skin: Option<&SkinnedMesh>,
    revision: Option<AssetSlotRevision>,
) {
    let bounds = host.mesh.bounds();
    let group = group(multi, bounds);
    let padding = mesh_padding(host.mesh, multi, weights, skin, revision);
    // Each of four composed affine coefficients can lose subnormal terms in its dot product.
    // A lost coefficient is multiplied by a mesh coordinate in the narrow phase. Include the
    // homogeneous 1 for translation and allow eight minimum subnormal steps per coefficient.
    let coordinate = bounds
        .min()
        .abs()
        .max(bounds.max().abs())
        .max_element()
        .max(1.0);
    let underflow = (32.0 * f64::from(f32::from_bits(1)) * f64::from(coordinate)) as f32;
    let world = |bounds: LocalBounds| bounds.world(host.transform, padding?, underflow);
    if !closest.overlaps(group.host.and_then(world)) {
        return;
    }
    for (chunk_index, chunk) in multi.visible_instances().chunks(CHUNK).enumerate() {
        #[cfg(test)]
        COUNTERS.update(|c| Counters {
            chunks: c.chunks + 1,
            ..c
        });
        if !closest.overlaps(group.chunks[chunk_index].and_then(world)) {
            continue;
        }
        for (offset, record) in chunk.iter().enumerate() {
            #[cfg(test)]
            COUNTERS.update(|c| Counters {
                candidates: c.candidates + 1,
                ..c
            });
            closest.test(
                Candidate {
                    transform: host.transform * record.transform,
                    ..host
                },
                Some((chunk_index * CHUNK + offset, multi.instances.revision())),
            );
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/picking3d/mesh/morph.rs"]
mod tests;
