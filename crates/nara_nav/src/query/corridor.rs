use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
};

use glam::DVec3;

use super::{NavMeshAsset, Projection};

/// A directed edge is `3 * triangle + side`. Each link names the entry edge of the neighbor.
#[derive(Debug)]
pub(super) struct TriangleGraph {
    opposite: Vec<[Option<usize>; 3]>,
    component: Vec<usize>,
}

fn edge(asset: &NavMeshAsset, id: usize) -> [u32; 2] {
    let triangle = asset.triangles()[id / 3];
    [triangle[id % 3], triangle[(id + 1) % 3]]
}

fn midpoint(asset: &NavMeshAsset, id: usize) -> DVec3 {
    let [a, b] = edge(asset, id).map(|v| asset.vertices()[v as usize].as_dvec3());
    (a + b) * 0.5
}

impl TriangleGraph {
    pub(super) fn new(asset: &NavMeshAsset) -> Self {
        let count = asset.triangles().len();
        let mut opposite = vec![[None; 3]; count];
        let mut unmatched = HashMap::<[u32; 2], usize>::new();
        for id in 0..count * 3 {
            let [a, b] = edge(asset, id);
            if let Some(other) = unmatched.remove(&[b, a]) {
                opposite[id / 3][id % 3] = Some(other);
                opposite[other / 3][other % 3] = Some(id);
            } else {
                unmatched.insert([a, b], id);
            }
        }
        let mut component = vec![usize::MAX; count];
        let mut stack = Vec::new();
        for root in 0..count {
            if component[root] != usize::MAX {
                continue;
            }
            component[root] = root;
            stack.push(root);
            while let Some(triangle) = stack.pop() {
                for other in opposite[triangle].iter().flatten().map(|id| id / 3) {
                    if component[other] == usize::MAX {
                        component[other] = root;
                        stack.push(other);
                    }
                }
            }
        }
        Self {
            opposite,
            component,
        }
    }

    /// Search arrivals at directed portals. Entering the same triangle through a different
    /// edge can improve the route even if reaching that triangle costs more.
    pub(super) fn corridor(
        &self,
        asset: &NavMeshAsset,
        start: Projection,
        goal: Projection,
    ) -> Option<Vec<[u32; 2]>> {
        let (first, last) = (start.triangle as usize, goal.triangle as usize);
        if self.component[first] != self.component[last] {
            return None;
        }
        let goal = goal.position;
        let origin = self.opposite.len() * 3;
        let mut discovered = HashMap::from([(
            origin,
            SearchState {
                cost: 0.0,
                parent: origin,
                settled: false,
            },
        )]);
        let mut pending = BinaryHeap::from([Arrival {
            id: origin,
            cost: 0.0,
            estimate: start.position.distance(goal),
        }]);
        while let Some(Arrival { id, cost, .. }) = pending.pop() {
            let state = discovered.get_mut(&id)?;
            if state.settled || cost != state.cost {
                continue;
            }
            state.settled = true;
            let (triangle, position) = if id == origin {
                (first, start.position)
            } else {
                (id / 3, midpoint(asset, id))
            };
            if triangle == last {
                let mut portals = Vec::new();
                let mut incoming = id;
                while incoming != origin {
                    // The entry half-edge is directed left to right in CCW XZ winding.
                    portals.push(edge(asset, incoming));
                    incoming = discovered.get(&incoming)?.parent;
                }
                portals.reverse();
                return Some(portals);
            }
            for &next in self.opposite[triangle].iter().flatten() {
                if id != origin && self.opposite[triangle][id % 3] == Some(next) {
                    continue;
                }
                let portal = midpoint(asset, next);
                let cost = cost + position.distance(portal);
                let state = discovered.entry(next).or_insert(SearchState {
                    cost: f64::INFINITY,
                    parent: id,
                    settled: false,
                });
                if !state.settled && cost < state.cost {
                    state.cost = cost;
                    state.parent = id;
                    pending.push(Arrival {
                        id: next,
                        cost,
                        estimate: cost + portal.distance(goal),
                    });
                }
            }
        }
        None
    }
}

struct SearchState {
    cost: f64,
    parent: usize,
    settled: bool,
}

#[derive(Debug)]
struct Arrival {
    id: usize,
    cost: f64,
    estimate: f64,
}

impl PartialEq for Arrival {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Arrival {}

impl Ord for Arrival {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .estimate
            .total_cmp(&self.estimate)
            .then_with(|| other.id.cmp(&self.id))
            .then_with(|| other.cost.total_cmp(&self.cost))
    }
}

impl PartialOrd for Arrival {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
