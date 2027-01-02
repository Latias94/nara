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

#[cfg(test)]
thread_local! {
    static BVH_DROP_PROBE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
impl Drop for MeshBvh {
    fn drop(&mut self) {
        let _ = BVH_DROP_PROBE.try_with(|slot| {
            if let Some(callback) = slot.borrow().as_ref() {
                callback();
            }
        });
    }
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
        // Both arrays are immutable from here on. Release growth slack before admission.
        tree.nodes.shrink_to_fit();
        tree.triangles.shrink_to_fit();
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
            (center(a) + 0.0)
                .total_cmp(&(center(b) + 0.0))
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
    /// Builds too large to retain, including builds with retention disabled.
    pub over_budget_builds: u64,
    /// Minimum budget needed for the most recently rejected tree, including its cache record.
    pub last_over_budget_bytes: Option<usize>,
    pub evictions: u64,
    pub entry_count: usize,
    /// Vector capacities, BVH, tree and geometry control blocks, and occupied cache records.
    /// Excludes allocator bookkeeping, spare hash buckets, in-flight builds and trees held
    /// only by active queries.
    pub resident_bytes: usize,
    pub budget_bytes: usize,
}

#[derive(Clone)]
struct Resident {
    // Keep the identity allocation alive without retaining the source geometry. This prevents
    // address reuse even after all copies of the source mesh have been dropped.
    owner: Weak<()>,
    tree: Arc<MeshBvh>,
}

struct Build {
    owner: Weak<()>,
    tree: OnceLock<Arc<MeshBvh>>,
}

struct PendingGuard<'a> {
    key: usize,
    build: &'a Arc<Build>,
    armed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            cache().remove_pending(self.key, self.build);
        }
    }
}

struct BvhCache {
    trees: ByteLru<usize, Resident>,
    pending: HashMap<usize, Arc<Build>>,
    hits: u64,
    misses: u64,
    builds: u64,
    over_budget_builds: u64,
    last_over_budget_bytes: Option<usize>,
}

impl BvhCache {
    fn new(budget: usize) -> Self {
        Self {
            trees: ByteLru::new(budget),
            pending: HashMap::new(),
            hits: 0,
            misses: 0,
            builds: 0,
            over_budget_builds: 0,
            last_over_budget_bytes: None,
        }
    }

    // A clear followed by a new request can install another build under the same key.
    fn remove_pending(&mut self, key: usize, build: &Arc<Build>) -> bool {
        if self
            .pending
            .get(&key)
            .is_some_and(|active| Arc::ptr_eq(active, build))
        {
            self.pending.remove(&key);
            true
        } else {
            false
        }
    }

    fn publish(
        &mut self,
        key: usize,
        build: &Arc<Build>,
        tree: &Arc<MeshBvh>,
        evicted: &mut Vec<Resident>,
    ) -> bool {
        if !self.remove_pending(key, build) {
            // A waiter or a stale build after clear must not refresh the newer entry.
            return self
                .trees
                .peek(key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.tree, tree));
        }
        self.builds += 1;
        // Both the tree Arc and the geometry Weak keep their control blocks allocated.
        let bytes = size_of::<MeshBvh>()
            + 2 * size_of::<[usize; 2]>()
            + tree.nodes.capacity() * size_of::<Node>()
            + tree.triangles.capacity() * size_of::<Triangle>();
        let retained = self.trees.insert(
            key,
            Resident {
                owner: build.owner.clone(),
                tree: Arc::clone(tree),
            },
            bytes,
            evicted,
        );
        if !retained {
            self.over_budget_builds += 1;
            self.last_over_budget_bytes = Some(ByteLru::<usize, Resident>::entry_bytes(bytes));
        }
        retained
    }
}

static CACHE: LazyLock<Mutex<BvhCache>> =
    LazyLock::new(|| Mutex::new(BvhCache::new(64 * 1024 * 1024)));

fn cache() -> MutexGuard<'static, BvhCache> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Changes the process-wide BVH budget (default 64 MiB), evicting oldest entries immediately.
/// A zero budget disables retention. Active queries keep their immutable trees.
pub fn set_mesh_bvh_cache_budget_bytes(bytes: usize) {
    let mut evicted = Vec::new();
    {
        let mut guard = cache();
        guard.trees.set_budget(bytes, &mut evicted);
    }
    drop(evicted);
}

/// Drops resident trees and resets counters, preserving the budget. Builds already in progress
/// may finish for their callers but cannot repopulate the cleared cache.
pub fn clear_mesh_bvh_cache() {
    super::multi::clear_caches();
    let old = {
        let mut guard = cache();
        let budget = guard.trees.budget;
        std::mem::replace(&mut *guard, BvhCache::new(budget))
    };
    drop(old);
}

/// Returns a consistent snapshot of the process-wide mesh picking cache.
#[must_use]
pub fn mesh_bvh_cache_stats() -> MeshBvhCacheStats {
    let cache = cache();
    MeshBvhCacheStats {
        hits: cache.hits,
        misses: cache.misses,
        builds: cache.builds,
        over_budget_builds: cache.over_budget_builds,
        last_over_budget_bytes: cache.last_over_budget_bytes,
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
/// See [`mesh_bvh_cache_stats`] for over-budget counts and the last rejected size.
#[must_use]
pub fn prepare_mesh_bvh(mesh: &MeshAsset) -> bool {
    eligible(mesh) && acquire(mesh.geometry_identity(), || MeshBvh::new(mesh)).1
}

fn acquire(owner: Weak<()>, build_tree: impl FnOnce() -> MeshBvh) -> (Arc<MeshBvh>, bool) {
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
    let tree = build.tree.get_or_init(|| {
        // Remove a failed initializer before OnceLock releases waiting callers.
        let mut guard = PendingGuard {
            key,
            build: &build,
            armed: true,
        };
        let tree = Arc::new(build_tree());
        guard.armed = false;
        tree
    });
    let mut evicted = Vec::new();
    let retained = {
        let mut guard = cache();
        guard.publish(key, &build, tree, &mut evicted)
    };
    drop(evicted);
    (Arc::clone(tree), retained)
}

const INLINE_PINNED: usize = 8;
const MAX_PINNED: usize = 64;

/// Keep a bounded set of coarse hits alive. Once full, new identities use the
/// exact linear visitor, so no geometry can trigger a second build in this ray.
#[derive(Default)]
pub(super) struct QueryBvhs {
    // One pin per distinct coarse hit for this ray, independent of global LRU eviction.
    // Common rays hit <= 8 distinct meshes without heap allocation.
    inline: [Option<(usize, Resident)>; INLINE_PINNED],
    inline_len: usize,
    overflow: Option<HashMap<usize, Resident>>,
}
impl QueryBvhs {
    fn len(&self) -> usize {
        self.inline_len + self.overflow.as_ref().map_or(0, HashMap::len)
    }

    fn contains(&self, key: usize) -> bool {
        self.inline[..self.inline_len]
            .iter()
            .any(|slot| slot.as_ref().is_some_and(|(k, _)| *k == key))
            || self
                .overflow
                .as_ref()
                .is_some_and(|map| map.contains_key(&key))
    }

    fn tree(&mut self, mesh: &MeshAsset) -> &MeshBvh {
        let owner = mesh.geometry_identity();
        let key = owner.as_ptr() as usize;
        if let Some(pos) = self.inline[..self.inline_len]
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|(k, _)| *k == key))
        {
            let entry = &self.inline[pos].as_ref().unwrap().1;
            debug_assert!(entry.owner.ptr_eq(&owner));
            return &entry.tree;
        }
        if self.inline_len < INLINE_PINNED {
            let (tree, _) = acquire(owner.clone(), || MeshBvh::new(mesh));
            let pos = self.inline_len;
            self.inline[pos] = Some((key, Resident { owner, tree }));
            self.inline_len += 1;
            let entry = &self.inline[pos].as_ref().unwrap().1;
            debug_assert!(entry.owner.ptr_eq(&mesh.geometry_identity()));
            return &entry.tree;
        }
        let entry = self
            .overflow
            .get_or_insert_with(HashMap::new)
            .entry(key)
            .or_insert_with(|| {
                let (tree, _) = acquire(owner.clone(), || MeshBvh::new(mesh));
                Resident { owner, tree }
            });
        debug_assert!(entry.owner.ptr_eq(&mesh.geometry_identity()));
        &entry.tree
    }
    pub(super) fn visit(
        &mut self,
        mesh: &MeshAsset,
        origin: [f64; 3],
        direction: [f64; 3],
        mut limit: f64,
        mut test: impl FnMut(u32, [u32; 3], &mut f64),
    ) {
        let key = mesh.geometry_identity().as_ptr() as usize;
        if self.len() >= MAX_PINNED && !self.contains(key) {
            for (ordinal, vertices) in mesh.draw_triangles().enumerate() {
                test(ordinal as u32, vertices, &mut limit);
            }
            return;
        }
        self.tree(mesh)
            .visit(0, origin, direction, &mut limit, &mut test);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/picking3d/mesh/bvh.rs"]
mod tests;
