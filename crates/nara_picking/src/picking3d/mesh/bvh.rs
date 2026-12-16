use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
};

use super::{MeshAsset, MeshTopology, Vec3};
use crate::cache::ByteLru;

struct Node {
    min: Vec3,
    max: Vec3,
    // Internal nodes have adjacent children, leaves have a contiguous triangle range.
    first: u32,
    count: u32,
}

impl Node {
    const EMPTY: Self = Self {
        min: Vec3::INFINITY,
        max: Vec3::NEG_INFINITY,
        first: 0,
        count: 0,
    };

    fn entry(&self, origin: [f64; 3], direction: [f64; 3], limit: f64) -> f64 {
        let mut near = 0.0_f64;
        let mut far = limit;
        for i in 0..3 {
            let lo = f64::from(self.min[i]);
            let hi = f64::from(self.max[i]);
            // Expand flat boxes too. Shared edges must survive cancellation in the ray frame.
            let pad = 64.0 * f64::EPSILON * (origin[i].abs() + lo.abs() + hi.abs());
            let a = lo - origin[i] - pad;
            let b = hi - origin[i] + pad;
            if direction[i] == 0.0 {
                if a > 0.0 || b < 0.0 {
                    return f64::INFINITY;
                }
            } else {
                let (a, b) = (a / direction[i], b / direction[i]);
                near = near.max(a.min(b));
                far = far.min(a.max(b));
                if near > far {
                    return f64::INFINITY;
                }
            }
        }
        near
    }
}

struct Triangle {
    vertices: [u32; 3],
    ordinal: u32,
}

struct MeshBvh {
    nodes: Vec<Node>,
    triangles: Vec<Triangle>,
}

impl MeshBvh {
    fn new(mesh: &MeshAsset) -> Self {
        let mut tree = Self {
            nodes: vec![Node::EMPTY],
            triangles: mesh
                .draw_triangles()
                .enumerate()
                .map(|(i, vertices)| Triangle {
                    vertices,
                    ordinal: i as u32,
                })
                .collect(),
        };
        tree.split(0, mesh.positions(), 0, tree.triangles.len());
        tree
    }

    fn split(&mut self, node: usize, positions: &[Vec3], start: usize, count: usize) {
        let triangles = &mut self.triangles[start..start + count];
        let mut bounds = Node::EMPTY;
        for tri in triangles.iter() {
            for vertex in tri.vertices {
                let p = positions[vertex as usize];
                bounds.min = bounds.min.min(p);
                bounds.max = bounds.max.max(p);
            }
        }
        if count <= 8 {
            bounds.first = start as u32;
            bounds.count = count as u32;
            self.nodes[node] = bounds;
            return;
        }
        let axis = (bounds.max - bounds.min).max_position();
        let center = |t: &Triangle| {
            t.vertices
                .iter()
                .map(|&v| f64::from(positions[v as usize][axis]))
                .sum::<f64>()
        };
        let mid = count / 2;
        triangles.select_nth_unstable_by(mid, |a, b| {
            center(a)
                .total_cmp(&center(b))
                .then(a.ordinal.cmp(&b.ordinal))
        });
        let child = self.nodes.len();
        bounds.first = child as u32;
        self.nodes[node] = bounds;
        self.nodes.extend([Node::EMPTY, Node::EMPTY]);
        self.split(child, positions, start, mid);
        self.split(child + 1, positions, start + mid, count - mid);
    }

    fn visit(
        &self,
        node: usize,
        origin: [f64; 3],
        direction: [f64; 3],
        limit: &mut f64,
        test: &mut impl FnMut(u32, [u32; 3], &mut f64),
    ) {
        let node = &self.nodes[node];
        let first = node.first as usize;
        if node.count > 0 {
            for tri in &self.triangles[first..first + node.count as usize] {
                test(tri.ordinal, tri.vertices, limit);
            }
            return;
        }
        let mut children = [first, first + 1]
            .map(|index| (self.nodes[index].entry(origin, direction, *limit), index));
        if children[1].0 < children[0].0 {
            children.swap(0, 1);
        }
        for (entry, index) in children {
            if entry.is_finite() && entry <= *limit {
                self.visit(index, origin, direction, limit, test);
            }
        }
    }
}

/// Counts since the last clear. A concurrent request joining an in-flight build is a hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshBvhCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub builds: u64,
    pub evictions: u64,
    pub entry_count: usize,
    /// Vector capacities, BVH, Arc counters and occupied cache records. Excludes allocator
    /// bookkeeping, spare hash buckets, in-flight builds and trees held only by active queries.
    pub resident_bytes: usize,
    pub budget_bytes: usize,
}

struct Resident {
    // Keep the identity allocation alive without retaining the source geometry. This prevents
    // address reuse even after all copies of the source mesh have been dropped.
    _owner: Weak<()>,
    tree: Arc<MeshBvh>,
}

struct Build {
    owner: Weak<()>,
    tree: OnceLock<Arc<MeshBvh>>,
}

struct BvhCache {
    trees: ByteLru<usize, Resident>,
    pending: HashMap<usize, Arc<Build>>,
    hits: u64,
    misses: u64,
    builds: u64,
}

impl BvhCache {
    fn new(budget: usize) -> Self {
        Self {
            trees: ByteLru::new(budget),
            pending: HashMap::new(),
            hits: 0,
            misses: 0,
            builds: 0,
        }
    }
}

fn cache() -> MutexGuard<'static, BvhCache> {
    static CACHE: LazyLock<Mutex<BvhCache>> =
        LazyLock::new(|| Mutex::new(BvhCache::new(64 * 1024 * 1024)));
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Changes the process-wide BVH budget (default 64 MiB), evicting oldest entries immediately.
/// A zero budget disables retention. Active queries keep their immutable trees.
pub fn set_mesh_bvh_cache_budget_bytes(bytes: usize) {
    cache().trees.set_budget(bytes);
}

/// Drops resident trees and resets counters, preserving the budget. Builds already in progress
/// may finish for their callers but cannot repopulate the cleared cache.
pub fn clear_mesh_bvh_cache() {
    let mut cache = cache();
    *cache = BvhCache::new(cache.trees.budget);
}

/// Returns a consistent snapshot of the process-wide mesh picking cache.
#[must_use]
pub fn mesh_bvh_cache_stats() -> MeshBvhCacheStats {
    let cache = cache();
    MeshBvhCacheStats {
        hits: cache.hits,
        misses: cache.misses,
        builds: cache.builds,
        evictions: cache.trees.evictions,
        entry_count: cache.trees.len(),
        resident_bytes: cache.trees.resident,
        budget_bytes: cache.trees.budget,
    }
}

pub(super) fn eligible(mesh: &MeshAsset) -> bool {
    mesh.topology() == MeshTopology::TriangleList && mesh.indices().len() >= 64 * 3
}

/// Synchronously warms the same BVH used by picking. May be called from a loader or worker.
/// Returns false for meshes picked linearly, oversized trees or a concurrent clear.
#[must_use]
pub fn prepare_mesh_bvh(mesh: &MeshAsset) -> bool {
    eligible(mesh) && acquire(mesh).1
}

fn acquire(mesh: &MeshAsset) -> (Arc<MeshBvh>, bool) {
    let owner = mesh.geometry_identity();
    let key = owner.as_ptr() as usize;
    let build = {
        let mut cache = cache();
        if let Some(tree) = cache.trees.get(key).map(|entry| Arc::clone(&entry.tree)) {
            cache.hits += 1;
            return (tree, true);
        }
        if let Some(build) = cache.pending.get(&key).cloned() {
            cache.hits += 1;
            build
        } else {
            cache.misses += 1;
            let build = Arc::new(Build {
                owner,
                tree: OnceLock::new(),
            });
            cache.pending.insert(key, Arc::clone(&build));
            build
        }
    };
    // Only callers for this exact geometry share a OnceLock. Neither construction nor
    // traversal takes place under the global mutex.
    let tree = build.tree.get_or_init(|| Arc::new(MeshBvh::new(mesh)));
    let mut cache = cache();
    let retained = if cache
        .pending
        .get(&key)
        .is_some_and(|active| Arc::ptr_eq(active, &build))
    {
        cache.pending.remove(&key);
        cache.builds += 1;
        let bytes = size_of::<MeshBvh>()
            + 2 * size_of::<usize>()
            + tree.nodes.capacity() * size_of::<Node>()
            + tree.triangles.capacity() * size_of::<Triangle>();
        cache.trees.insert(
            key,
            Resident {
                _owner: build.owner.clone(),
                tree: Arc::clone(tree),
            },
            bytes,
        )
    } else {
        cache
            .trees
            .get(key)
            .is_some_and(|entry| Arc::ptr_eq(&entry.tree, tree))
    };
    (Arc::clone(tree), retained)
}

pub(super) fn visit(
    mesh: &MeshAsset,
    origin: [f64; 3],
    direction: [f64; 3],
    mut limit: f64,
    mut test: impl FnMut(u32, [u32; 3], &mut f64),
) {
    acquire(mesh)
        .0
        .visit(0, origin, direction, &mut limit, &mut test);
}
