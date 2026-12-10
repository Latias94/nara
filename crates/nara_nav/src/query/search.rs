use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    hash::Hash,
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

pub(crate) struct SearchQueue<Id = ArrivalId> {
    pending: BinaryHeap<Arrival<Id>>,
    discovered: HashMap<Id, (f64, Id)>,
}

impl<Id: Ord> Default for SearchQueue<Id> {
    fn default() -> Self {
        Self {
            pending: BinaryHeap::new(),
            discovered: HashMap::new(),
        }
    }
}

impl<Id: Copy + Hash + Ord> SearchQueue<Id> {
    pub(crate) fn offer(&mut self, id: Id, cost: f64, lower_bound: f64, parent: Id) {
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

    pub(crate) fn pop(&mut self) -> Option<(Id, f64)> {
        while let Some(arrival) = self.pending.pop() {
            if arrival.cost == self.discovered[&arrival.id].0 {
                return Some((arrival.id, arrival.cost));
            }
        }
        None
    }

    pub(crate) fn trace_between(&self, mut id: Id, start: Id, goal: Id) -> Vec<Id> {
        if id == goal {
            id = self.discovered[&id].1;
        }
        let mut arrivals = Vec::new();
        while id != start {
            arrivals.push(id);
            id = self.discovered[&id].1;
        }
        arrivals.reverse();
        arrivals
    }
}

impl SearchQueue {
    pub(crate) fn trace(&self, id: ArrivalId) -> Vec<ArrivalId> {
        self.trace_between(id, ArrivalId::Start, ArrivalId::Goal)
    }
}

#[derive(Debug)]
struct Arrival<Id> {
    id: Id,
    cost: f64,
    estimate: f64,
}

impl<Id: Ord> PartialEq for Arrival<Id> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl<Id: Ord> Eq for Arrival<Id> {}

impl<Id: Ord> Ord for Arrival<Id> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .estimate
            .total_cmp(&self.estimate)
            .then_with(|| other.cost.total_cmp(&self.cost))
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl<Id: Ord> PartialOrd for Arrival<Id> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
