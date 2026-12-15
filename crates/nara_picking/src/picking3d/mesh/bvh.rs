use std::{cell::RefCell, collections::VecDeque, sync::Weak};

use super::{MeshAsset, Vec3};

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

thread_local! {
    static CACHE: RefCell<VecDeque<(Weak<()>, MeshBvh)>> = const { RefCell::new(VecDeque::new()) };
}

pub(super) fn visit(
    mesh: &MeshAsset,
    origin: [f64; 3],
    direction: [f64; 3],
    mut limit: f64,
    mut test: impl FnMut(u32, [u32; 3], &mut f64),
) {
    CACHE.with_borrow_mut(|cache| {
        let key = mesh.geometry_identity();
        cache.retain(|(owner, _)| owner.strong_count() != 0);
        let entry = cache
            .iter()
            .position(|(owner, _)| owner.ptr_eq(&key))
            .and_then(|index| cache.remove(index))
            .unwrap_or_else(|| (key, MeshBvh::new(mesh)));
        cache.push_front(entry);
        cache.truncate(32);
        cache[0]
            .1
            .visit(0, origin, direction, &mut limit, &mut test);
    });
}
