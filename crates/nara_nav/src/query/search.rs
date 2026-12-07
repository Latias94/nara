use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
};

use super::OffMeshLinkId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct DirectedLink {
    pub(crate) id: OffMeshLinkId,
    pub(crate) reverse: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ArrivalId {
    Start,
    Goal,
    Portal(usize),
    Link(DirectedLink),
}

#[derive(Default)]
pub(crate) struct SearchQueue {
    pending: BinaryHeap<Arrival>,
    discovered: HashMap<ArrivalId, (f64, ArrivalId)>,
}

impl SearchQueue {
    pub(crate) fn offer(&mut self, id: ArrivalId, cost: f64, lower_bound: f64, parent: ArrivalId) {
        let state = self.discovered.entry(id).or_insert((f64::INFINITY, parent));
        if cost < state.0 {
            *state = (cost, parent);
            self.pending.push(Arrival {
                id,
                cost,
                estimate: cost + lower_bound,
            });
        }
    }

    pub(crate) fn pop(&mut self) -> Option<(ArrivalId, f64)> {
        while let Some(arrival) = self.pending.pop() {
            if arrival.cost == self.discovered[&arrival.id].0 {
                return Some((arrival.id, arrival.cost));
            }
        }
        None
    }

    pub(crate) fn trace(&self, mut id: ArrivalId) -> Vec<ArrivalId> {
        if id == ArrivalId::Goal {
            id = self.discovered[&id].1;
        }
        let mut arrivals = Vec::new();
        while id != ArrivalId::Start {
            arrivals.push(id);
            id = self.discovered[&id].1;
        }
        arrivals.reverse();
        arrivals
    }
}

#[derive(Debug)]
struct Arrival {
    id: ArrivalId,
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
            .then_with(|| other.cost.total_cmp(&self.cost))
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialOrd for Arrival {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
