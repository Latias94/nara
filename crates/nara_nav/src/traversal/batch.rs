//! Atomic planning for moving links. Two faces fit inline in the common case.
//! Planar anchors on shared vertices may contribute more incident faces.
use crate::OffMeshLinkId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlacementFaces<F: Copy + Eq> {
    first: F,
    second: Option<F>,
    additional: Vec<F>,
}

impl<F: Copy + Eq> PlacementFaces<F> {
    pub(crate) fn from_iter(mut faces: impl Iterator<Item = F>) -> Self {
        let first = faces
            .next()
            .expect("off-mesh link must touch at least one face");
        let second = faces.find(|&face| face != first);
        let mut unique = Self {
            first,
            second,
            additional: Vec::new(),
        };
        for face in faces {
            if !unique.contains(face) {
                unique.additional.push(face);
            }
        }
        unique
    }

    pub(crate) fn contains(&self, face: F) -> bool {
        self.first == face || self.second == Some(face) || self.additional.contains(&face)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = F> {
        std::iter::once(self.first)
            .chain(self.second)
            .chain(self.additional.iter().copied())
    }

    pub(crate) fn entered_from(&self, other: &Self) -> impl Iterator<Item = F> {
        self.iter().filter(move |&face| !other.contains(face))
    }

    pub(crate) fn entered_count(&self, other: &Self) -> usize {
        self.entered_from(other).count()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PlacementSpec<K, F: Copy + Eq> {
    pub key: K,
    pub faces: PlacementFaces<F>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatchConflict<F> {
    Duplicate,
    FaceDegree(F),
}

/// Plan moves against the committed indices. Discount moving keys and face counts
/// without removing them until the graph transaction succeeds.
///
/// Phase 1 models exact key-occupancy dependencies as a functional graph (each mover depends on
/// at most one other mover whose `old` key equals its `next` key), so:
/// - directed swap cycles commit atomically regardless of ID order, while off-cycle spoilers
///   feeding into a cycle are rejected without poisoning the cycle;
/// - stationary collisions propagate backwards along dependency chains in a single `O(N)` pass.
///
/// Phase 2 verifies face-degree caps across the planned set and monotonically reverts any
/// overflowing net-entrants (preferring clean reverts that do not trigger secondary overflows
/// or key cascades) together with their active key dependents.
///
pub(crate) fn plan_link_batch<S, L, K, F, E>(
    state: &S,
    batch: &[(OffMeshLinkId, L, L)],
    face_cap: usize,
    mut describe: impl FnMut(&L) -> PlacementSpec<K, F>,
    (mut has_key, mut face_degree): (impl FnMut(&S, &K) -> bool, impl FnMut(&S, F) -> usize),
    mut map_error: impl FnMut(BatchConflict<F>) -> E,
) -> (
    std::collections::BTreeSet<OffMeshLinkId>,
    Vec<(OffMeshLinkId, E)>,
)
where
    K: Copy + Eq + std::hash::Hash,
    F: Copy + Eq + std::hash::Hash,
{
    use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

    let n = batch.len();
    if n == 0 {
        return (BTreeSet::new(), Vec::new());
    }

    let mut old_specs = Vec::with_capacity(n);
    let mut next_specs = Vec::with_capacity(n);
    let mut old_owner: HashMap<K, usize> = HashMap::with_capacity(n);
    for (index, (_, old, next)) in batch.iter().enumerate() {
        let old_spec = describe(old);
        let next_spec = describe(next);
        let prior = old_owner.insert(old_spec.key, index);
        debug_assert!(
            prior.is_none(),
            "batch links must have distinct original keys"
        );
        old_specs.push(old_spec);
        next_specs.push(next_spec);
    }

    let mut departing = HashMap::<F, usize>::new();
    for spec in &old_specs {
        for face in spec.faces.iter() {
            *departing.entry(face).or_default() += 1;
        }
    }
    let mut stationary_face_degree =
        |face| face_degree(state, face) - departing.get(&face).copied().unwrap_or(0);

    // Phase 1a: direct stationary collisions and functional-graph dependency edges.
    let mut rejected_reason: Vec<Option<BatchConflict<F>>> = vec![None; n];
    let mut rejected: Vec<(OffMeshLinkId, E)> = Vec::new();
    let mut dep: Vec<Option<usize>> = vec![None; n];

    for i in 0..n {
        let next_key = next_specs[i].key;
        if !old_owner.contains_key(&next_key) && has_key(state, &next_key) {
            rejected_reason[i] = Some(BatchConflict::Duplicate);
            rejected.push((batch[i].0, map_error(BatchConflict::Duplicate)));
        } else if let Some(&owner) = old_owner.get(&next_key) {
            dep[i] = Some(owner);
        }
    }

    // Phase 1b: classify cycles, propagate stationary blocks, and reject off-cycle feeders into
    // cycles. Because every cycle vertex already claims its successor's old key, no off-cycle
    // vertex feeding into a cycle can succeed in any valid assignment.
    let mut visit_state = vec![0u8; n]; // 0 = unvisited, 1 = on path, 2 = done
    let mut in_cycle = vec![false; n];
    let mut path = Vec::new();

    for start in 0..n {
        if visit_state[start] != 0 || rejected_reason[start].is_some() {
            visit_state[start] = 2;
            continue;
        }
        path.clear();
        let mut cur = start;
        let reject_prefix_until: Option<usize> = loop {
            visit_state[cur] = 1;
            path.push(cur);
            match dep[cur] {
                None => break None,
                Some(next) => {
                    if rejected_reason[next].is_some() || in_cycle[next] {
                        break Some(path.len());
                    }
                    match visit_state[next] {
                        0 => cur = next,
                        1 => {
                            let cycle_start = path
                                .iter()
                                .position(|&node| node == next)
                                .expect("visiting node must lie on current path");
                            for &node in &path[cycle_start..] {
                                in_cycle[node] = true;
                            }
                            break (cycle_start > 0).then_some(cycle_start);
                        }
                        _ => break None,
                    }
                }
            }
        };
        if let Some(prefix_len) = reject_prefix_until {
            for &node in path[..prefix_len].iter().rev() {
                rejected_reason[node] = Some(BatchConflict::Duplicate);
                rejected.push((batch[node].0, map_error(BatchConflict::Duplicate)));
            }
        }
        for &node in &path {
            visit_state[node] = 2;
        }
    }

    // Phase 1c: resolve contention among remaining non-cycle movers targeting the same `next` key.
    // Prefer a contender that does not enter a stationary-saturated face, then fewer newly entered
    // faces, then deterministic batch order.
    let mut winner_by_next_key: HashMap<K, (bool, usize, usize)> = HashMap::new();
    for i in 0..n {
        if rejected_reason[i].is_some() || in_cycle[i] {
            continue;
        }
        let hits_stationary_full = next_specs[i]
            .faces
            .entered_from(&old_specs[i].faces)
            .any(|face| stationary_face_degree(face) >= face_cap);
        let entered = next_specs[i].faces.entered_count(&old_specs[i].faces);
        let rank = (hits_stationary_full, entered, i);
        winner_by_next_key
            .entry(next_specs[i].key)
            .and_modify(|best| {
                if rank < *best {
                    *best = rank;
                }
            })
            .or_insert(rank);
    }

    let mut forest_losers = false;
    for i in 0..n {
        if rejected_reason[i].is_some() || in_cycle[i] {
            continue;
        }
        if winner_by_next_key[&next_specs[i].key].2 != i {
            rejected_reason[i] = Some(BatchConflict::Duplicate);
            rejected.push((batch[i].0, map_error(BatchConflict::Duplicate)));
            forest_losers = true;
        }
    }

    if forest_losers {
        // Every surviving non-cycle mover now has a unique `next` key, so each node has at most
        // one active predecessor in the forest; propagate loser blocks backwards in O(N).
        let mut pred: Vec<Option<usize>> = vec![None; n];
        let mut queue = VecDeque::new();
        for i in 0..n {
            if rejected_reason[i].is_some() {
                if !in_cycle[i] {
                    queue.push_back(i);
                }
            } else if !in_cycle[i]
                && let Some(target) = dep[i]
            {
                debug_assert!(pred[target].is_none());
                pred[target] = Some(i);
            }
        }
        while let Some(blocked) = queue.pop_front() {
            if let Some(dependent) = pred[blocked]
                && rejected_reason[dependent].is_none()
            {
                rejected_reason[dependent] = Some(BatchConflict::Duplicate);
                rejected.push((batch[dependent].0, map_error(BatchConflict::Duplicate)));
                queue.push_back(dependent);
            }
        }
    }

    // Phase 2: verify face-degree caps and monotonically repair any overflowing faces.
    let mut in_m: Vec<bool> = rejected_reason.iter().map(Option::is_none).collect();
    let mut next_claimant: HashMap<K, usize> = HashMap::with_capacity(n);
    let mut face_deg: HashMap<F, usize> = HashMap::new();
    let mut entrants: HashMap<F, Vec<usize>> = HashMap::new();

    for i in 0..n {
        for face in old_specs[i].faces.iter() {
            face_deg
                .entry(face)
                .or_insert_with(|| stationary_face_degree(face));
        }
        for face in next_specs[i].faces.iter() {
            face_deg
                .entry(face)
                .or_insert_with(|| stationary_face_degree(face));
        }
        let active_faces = if in_m[i] {
            let prev = next_claimant.insert(next_specs[i].key, i);
            debug_assert!(
                prev.is_none(),
                "surviving movers must claim pairwise distinct next keys"
            );
            for face in next_specs[i].faces.entered_from(&old_specs[i].faces) {
                entrants.entry(face).or_default().push(i);
            }
            &next_specs[i].faces
        } else {
            &old_specs[i].faces
        };
        for face in active_faces.iter() {
            *face_deg.get_mut(&face).expect("initialized face") += 1;
        }
    }

    let mut overflow_queue = VecDeque::new();
    let mut in_queue: HashSet<F> = HashSet::new();
    for spec in &next_specs {
        for face in spec.faces.iter() {
            if face_deg[&face] > face_cap && in_queue.insert(face) {
                overflow_queue.push_back(face);
            }
        }
    }

    let mut revert_queue = VecDeque::new();
    let revert = |root: usize,
                  reason: BatchConflict<F>,
                  in_m: &mut [bool],
                  rejected: &mut Vec<(OffMeshLinkId, E)>,
                  face_deg: &mut HashMap<F, usize>,
                  overflow_queue: &mut VecDeque<F>,
                  in_queue: &mut HashSet<F>,
                  revert_queue: &mut VecDeque<(usize, BatchConflict<F>)>,
                  map_error: &mut dyn FnMut(BatchConflict<F>) -> E| {
        revert_queue.clear();
        revert_queue.push_back((root, reason));
        while let Some((idx, conflict)) = revert_queue.pop_front() {
            if !in_m[idx] {
                continue;
            }
            in_m[idx] = false;
            rejected.push((batch[idx].0, map_error(conflict)));
            for f in next_specs[idx].faces.iter() {
                *face_deg.get_mut(&f).expect("initialized face") -= 1;
            }
            for f in old_specs[idx].faces.iter() {
                let deg = face_deg.get_mut(&f).expect("initialized face");
                *deg += 1;
                if *deg > face_cap && in_queue.insert(f) {
                    overflow_queue.push_back(f);
                }
            }
            if let Some(&dependent) = next_claimant.get(&old_specs[idx].key)
                && in_m[dependent]
            {
                revert_queue.push_back((dependent, BatchConflict::Duplicate));
            }
        }
    };

    while let Some(face) = overflow_queue.pop_front() {
        in_queue.remove(&face);
        if face_deg[&face] <= face_cap {
            continue;
        }
        let list = entrants
            .get_mut(&face)
            .expect("overflowing face must have at least one active net entrant");
        list.retain(|&idx| in_m[idx]);

        // Pass 1: revert clean entrants whose old faces have slack and no active key dependent.
        let mut cursor = list.len();
        while face_deg[&face] > face_cap && cursor > 0 {
            cursor -= 1;
            let idx = list[cursor];
            if !in_m[idx] {
                continue;
            }
            let old_has_slack = old_specs[idx]
                .faces
                .entered_from(&next_specs[idx].faces)
                .all(|old_f| face_deg[&old_f] < face_cap);
            let has_key_dep = next_claimant
                .get(&old_specs[idx].key)
                .is_some_and(|&dep_idx| in_m[dep_idx]);
            if old_has_slack && !has_key_dep {
                revert(
                    idx,
                    BatchConflict::FaceDegree(face),
                    &mut in_m,
                    &mut rejected,
                    &mut face_deg,
                    &mut overflow_queue,
                    &mut in_queue,
                    &mut revert_queue,
                    &mut map_error,
                );
            }
        }

        // Pass 2: revert entrants whose old faces have slack (even with a key dependent).
        let mut cursor = list.len();
        while face_deg[&face] > face_cap && cursor > 0 {
            cursor -= 1;
            let idx = list[cursor];
            if !in_m[idx] {
                continue;
            }
            let old_has_slack = old_specs[idx]
                .faces
                .entered_from(&next_specs[idx].faces)
                .all(|old_f| face_deg[&old_f] < face_cap);
            if old_has_slack {
                revert(
                    idx,
                    BatchConflict::FaceDegree(face),
                    &mut in_m,
                    &mut rejected,
                    &mut face_deg,
                    &mut overflow_queue,
                    &mut in_queue,
                    &mut revert_queue,
                    &mut map_error,
                );
            }
        }

        // Pass 3: revert any remaining active net-entrants on `face`.
        let mut cursor = list.len();
        while face_deg[&face] > face_cap && cursor > 0 {
            cursor -= 1;
            let idx = list[cursor];
            if !in_m[idx] {
                continue;
            }
            revert(
                idx,
                BatchConflict::FaceDegree(face),
                &mut in_m,
                &mut rejected,
                &mut face_deg,
                &mut overflow_queue,
                &mut in_queue,
                &mut revert_queue,
                &mut map_error,
            );
        }

        list.retain(|&idx| in_m[idx]);
        debug_assert!(face_deg[&face] <= face_cap);
    }

    let moved = batch
        .iter()
        .zip(in_m)
        .filter_map(|(&(id, _, _), accept)| accept.then_some(id))
        .collect();
    (moved, rejected)
}

#[cfg(test)]
mod tests {
    #[test]
    fn shared_vertices_charge_each_incident_face_once() {
        let faces = PlacementFaces::from_iter([3, 3, 1, 3, 1, 4, 2, 4, 1, 2].into_iter());
        assert_eq!(faces.iter().collect::<Vec<_>>(), [3, 1, 4, 2]);
    }
    use super::*;
    use crate::NavQueryError;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Slot {
        dock: u32,
        face: u32,
    }

    #[derive(Default)]
    struct MockTable {
        entries: BTreeMap<OffMeshLinkId, Slot>,
        max_per_face: usize,
        insert_calls: usize,
    }

    impl MockTable {
        fn new(max_per_face: usize) -> Self {
            Self {
                entries: BTreeMap::new(),
                max_per_face,
                insert_calls: 0,
            }
        }

        fn has_dock(&self, dock: &u32) -> bool {
            self.entries.values().any(|other| other.dock == *dock)
        }

        fn face_degree(&self, face: u32) -> usize {
            self.entries
                .values()
                .filter(|other| other.face == face)
                .count()
        }

        fn insert(&mut self, id: OffMeshLinkId, slot: Slot) -> Result<(), NavQueryError> {
            self.insert_calls += 1;
            if self.has_dock(&slot.dock) {
                return Err(NavQueryError::DuplicateLink);
            }
            if self.face_degree(slot.face) >= self.max_per_face {
                return Err(NavQueryError::LinkDegree(slot.face));
            }
            self.entries.insert(id, slot);
            Ok(())
        }
    }

    fn run_mock_batch(
        table: &mut MockTable,
        batch: &[(OffMeshLinkId, Slot, Slot)],
    ) -> (BTreeSet<OffMeshLinkId>, Vec<(OffMeshLinkId, NavQueryError)>) {
        for &(id, old, _) in batch {
            table.entries.insert(id, old);
        }
        let result = plan_link_batch(
            table,
            batch,
            table.max_per_face,
            |slot| PlacementSpec {
                key: slot.dock,
                faces: PlacementFaces::from_iter(std::iter::once(slot.face)),
            },
            (MockTable::has_dock, MockTable::face_degree),
            |conflict| match conflict {
                BatchConflict::Duplicate => NavQueryError::DuplicateLink,
                BatchConflict::FaceDegree(face) => NavQueryError::LinkDegree(face),
            },
        );
        for &(id, _, _) in batch {
            table.entries.remove(&id);
        }
        for &(id, old, next) in batch {
            table
                .insert(id, if result.0.contains(&id) { next } else { old })
                .unwrap();
        }
        result
    }

    #[test]
    fn commit_link_batch_isolates_simple_and_chained_conflicts_while_preserving_swaps() {
        let a = OffMeshLinkId::allocate().unwrap();
        let b = OffMeshLinkId::allocate().unwrap();
        let c = OffMeshLinkId::allocate().unwrap();
        let stationary = OffMeshLinkId::allocate().unwrap();

        // 1. Atomic swap between two links succeeds without conflict.
        let mut table = MockTable::new(4);
        let s1 = Slot { dock: 1, face: 0 };
        let s2 = Slot { dock: 2, face: 0 };
        let batch = [(a, s1, s2), (b, s2, s1)];
        let (moved, rejected) = run_mock_batch(&mut table, &batch);
        assert_eq!(moved, BTreeSet::from([a, b]));
        assert!(rejected.is_empty());
        assert_eq!(table.entries[&a], s2);
        assert_eq!(table.entries[&b], s1);

        // 2. Chain conflict: `c` moves cleanly (10 -> 11), `a` tries to take `b`'s old dock (1 -> 3),
        //    and `b` tries to take `stationary`'s dock (3 -> 4). Only `a` and `b` revert; `c` commits.
        let mut table = MockTable::new(4);
        let s4 = Slot { dock: 4, face: 0 };
        let s3 = Slot { dock: 3, face: 0 };
        let s10 = Slot { dock: 10, face: 1 };
        let s11 = Slot { dock: 11, face: 1 };
        table.insert(stationary, s4).unwrap();
        let batch = [(c, s10, s11), (a, s1, s3), (b, s3, s4)];
        let (moved, rejected) = run_mock_batch(&mut table, &batch);
        assert_eq!(moved, BTreeSet::from([c]));
        assert_eq!(
            rejected,
            vec![
                (b, NavQueryError::DuplicateLink),
                (a, NavQueryError::DuplicateLink),
            ]
        );
        assert_eq!(table.entries[&c], s11);
        assert_eq!(table.entries[&a], s1);
        assert_eq!(table.entries[&b], s3);
        assert_eq!(table.entries[&stationary], s4);

        // 3. Face degree cap rejects only the overflowing move while committing the unrelated move.
        let mut table = MockTable::new(1);
        table
            .insert(stationary, Slot { dock: 99, face: 2 })
            .unwrap();
        let batch = [
            (a, Slot { dock: 1, face: 0 }, Slot { dock: 2, face: 0 }),
            (b, Slot { dock: 3, face: 1 }, Slot { dock: 4, face: 2 }),
        ];
        let (moved, rejected) = run_mock_batch(&mut table, &batch);
        assert_eq!(moved, BTreeSet::from([a]));
        assert_eq!(rejected, vec![(b, NavQueryError::LinkDegree(2))]);
        assert_eq!(table.entries[&a], Slot { dock: 2, face: 0 });
        assert_eq!(table.entries[&b], Slot { dock: 3, face: 1 });
    }

    #[test]
    fn commit_link_batch_resolves_swap_cycle_with_spoiler_across_all_permutations() {
        let a = OffMeshLinkId::allocate().unwrap();
        let b = OffMeshLinkId::allocate().unwrap();
        let c = OffMeshLinkId::allocate().unwrap();

        let s1 = Slot { dock: 1, face: 0 };
        let s2 = Slot { dock: 2, face: 0 };
        let s3 = Slot { dock: 3, face: 0 };
        // Counterexample: A (1 -> 3), B (2 -> 3), C (3 -> 2).
        // B and C form a valid atomic swap; only A conflicts regardless of batch ordering.
        let items = [(a, s1, s3), (b, s2, s3), (c, s3, s2)];
        let permutations = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for perm in permutations {
            let mut table = MockTable::new(4);
            let batch = [items[perm[0]], items[perm[1]], items[perm[2]]];
            let (moved, rejected) = run_mock_batch(&mut table, &batch);
            assert_eq!(moved, BTreeSet::from([b, c]), "perm={perm:?}");
            assert_eq!(
                rejected,
                vec![(a, NavQueryError::DuplicateLink)],
                "perm={perm:?}"
            );
            assert_eq!(table.entries[&a], s1);
            assert_eq!(table.entries[&b], s3);
            assert_eq!(table.entries[&c], s2);
            assert_eq!(table.insert_calls, 3);
        }

        // Face-degree swap with spoiler: cap=1, A (f0 -> f2), B (f1 -> f2), C (f2 -> f1).
        let face_items = [
            (a, Slot { dock: 1, face: 0 }, Slot { dock: 4, face: 2 }),
            (b, Slot { dock: 2, face: 1 }, Slot { dock: 5, face: 2 }),
            (c, Slot { dock: 3, face: 2 }, Slot { dock: 6, face: 1 }),
        ];
        for perm in permutations {
            let mut table = MockTable::new(1);
            let batch = [
                face_items[perm[0]],
                face_items[perm[1]],
                face_items[perm[2]],
            ];
            let (moved, rejected) = run_mock_batch(&mut table, &batch);
            assert_eq!(moved, BTreeSet::from([b, c]), "face perm={perm:?}");
            assert_eq!(
                rejected,
                vec![(a, NavQueryError::LinkDegree(2))],
                "face perm={perm:?}"
            );
            assert_eq!(table.entries[&a], Slot { dock: 1, face: 0 });
            assert_eq!(table.entries[&b], Slot { dock: 5, face: 2 });
            assert_eq!(table.entries[&c], Slot { dock: 6, face: 1 });
        }
    }

    #[test]
    fn commit_link_batch_conflict_chain_is_linear_in_insert_calls() {
        const CHAIN_LEN: usize = 512;
        let ids: Vec<_> = (0..CHAIN_LEN)
            .map(|_| OffMeshLinkId::allocate().unwrap())
            .collect();
        let stationary = OffMeshLinkId::allocate().unwrap();

        for reverse_order in [false, true] {
            let mut table = MockTable::new(CHAIN_LEN + 2);
            table
                .insert(
                    stationary,
                    Slot {
                        dock: CHAIN_LEN as u32,
                        face: 0,
                    },
                )
                .unwrap();
            table.insert_calls = 0;

            let mut batch: Vec<_> = (0..CHAIN_LEN)
                .map(|i| {
                    (
                        ids[i],
                        Slot {
                            dock: i as u32,
                            face: 0,
                        },
                        Slot {
                            dock: (i + 1) as u32,
                            face: 0,
                        },
                    )
                })
                .collect();
            if reverse_order {
                batch.reverse();
            }

            let (moved, rejected) = run_mock_batch(&mut table, &batch);
            assert!(moved.is_empty());
            assert_eq!(rejected.len(), CHAIN_LEN);
            assert_eq!(
                table.insert_calls, CHAIN_LEN,
                "conflict chain must take linear O(N) inserts (reverse={reverse_order})"
            );
            for (i, &id) in ids.iter().enumerate() {
                assert_eq!(
                    table.entries[&id],
                    Slot {
                        dock: i as u32,
                        face: 0,
                    }
                );
            }
        }
    }
}
