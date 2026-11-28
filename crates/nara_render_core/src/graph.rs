//! CPU-side pass scheduling and transient resource allocation.
//!
//! Each resource ID names one logical version. To load and update an imported attachment in
//! place, bind two IDs to the same attachment, read the previous version, and write the next.
//! Use an explicit `after` dependency to finish any other reads of the previous version before
//! overwriting it. The caller owns imported bindings and transient leases.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
};

#[cfg(test)]
mod tests;

/// A named pass that the renderer can dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PassId(pub &'static str);

/// A named version of a logical resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceId(pub &'static str);

/// Pass and resource declarations for one command sequence.
pub struct RenderGraph<D = ()> {
    resources: Vec<Resource<D>>,
    passes: Vec<Pass>,
}

struct Resource<D> {
    id: ResourceId,
    descriptor: Option<D>,
}

struct Pass {
    id: PassId,
    reads: Vec<ResourceId>,
    writes: Vec<ResourceId>,
    after: Vec<PassId>,
}

impl<D> Default for RenderGraph<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D> RenderGraph<D> {
    pub fn new() -> Self {
        Self {
            resources: Vec::new(),
            passes: Vec::new(),
        }
    }

    /// Declares a caller-owned attachment. Reads use its initial contents when there is no writer.
    pub fn import(&mut self, id: ResourceId) {
        self.resources.push(Resource {
            id,
            descriptor: None,
        });
    }

    /// Declares a temporary resource whose descriptor encodes physical slot compatibility.
    pub fn transient(&mut self, id: ResourceId, descriptor: D) {
        self.resources.push(Resource {
            id,
            descriptor: Some(descriptor),
        });
    }

    /// Declares a pass and its dependencies. References may point to later declarations.
    pub fn add_pass(
        &mut self,
        id: PassId,
        reads: &[ResourceId],
        writes: &[ResourceId],
        after: &[PassId],
    ) {
        self.passes.push(Pass {
            id,
            reads: reads.to_vec(),
            writes: writes.to_vec(),
            after: after.to_vec(),
        });
    }
}

impl<D: Eq> RenderGraph<D> {
    /// Orders passes and assigns transient slots. Ready passes run in declaration order.
    ///
    /// A transient occupies its slot from its writer through its last use, inclusive.
    /// Slots can be reused by later transients with equal descriptors. Unused declarations
    /// receive no slot.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError`] for duplicate IDs, undeclared dependencies, missing or conflicting
    /// producers, or dependency cycles.
    pub fn compile(self) -> Result<CompiledRenderGraph<D>, GraphError> {
        let mut resource_indices = HashMap::with_capacity(self.resources.len());
        for (index, resource) in self.resources.iter().enumerate() {
            if resource_indices.insert(resource.id, index).is_some() {
                return Err(GraphError::DuplicateResource(resource.id));
            }
        }

        let order = self.schedule(&resource_indices)?;
        Ok(self.allocate_slots(&order, &resource_indices))
    }

    fn schedule(
        &self,
        resource_indices: &HashMap<ResourceId, usize>,
    ) -> Result<Vec<usize>, GraphError> {
        let mut pass_indices = HashMap::with_capacity(self.passes.len());
        for (index, pass) in self.passes.iter().enumerate() {
            if pass_indices.insert(pass.id, index).is_some() {
                return Err(GraphError::DuplicatePass(pass.id));
            }
        }

        let resource_index = |pass, resource| {
            resource_indices
                .get(&resource)
                .copied()
                .ok_or(GraphError::UndeclaredResource { pass, resource })
        };
        let mut producers: Vec<Option<usize>> = vec![None; self.resources.len()];
        for (pass_index, pass) in self.passes.iter().enumerate() {
            for &resource in &pass.writes {
                let index = resource_index(pass.id, resource)?;
                if let Some(first) = producers[index]
                    && first != pass_index
                {
                    return Err(GraphError::MultipleProducers {
                        resource,
                        first: self.passes[first].id,
                        second: pass.id,
                    });
                }
                producers[index] = Some(pass_index);
            }
        }

        let mut successors = vec![Vec::new(); self.passes.len()];
        let mut indegrees = vec![0; self.passes.len()];
        let mut dependencies = Vec::new();
        for (pass_index, pass) in self.passes.iter().enumerate() {
            for &resource in &pass.reads {
                let index = resource_index(pass.id, resource)?;
                if let Some(producer) = producers[index] {
                    dependencies.push(producer);
                } else if self.resources[index].descriptor.is_some() {
                    return Err(GraphError::MissingProducer {
                        pass: pass.id,
                        resource,
                    });
                }
            }
            for &after in &pass.after {
                let dependency = pass_indices.get(&after).ok_or(GraphError::UndeclaredPass {
                    pass: pass.id,
                    after,
                })?;
                dependencies.push(*dependency);
            }
            dependencies.sort_unstable();
            dependencies.dedup();
            indegrees[pass_index] = dependencies.len();
            for dependency in dependencies.drain(..) {
                successors[dependency].push(pass_index);
            }
        }

        topological_order(&successors, indegrees).map_err(|cycle| GraphError::Cycle {
            passes: cycle
                .into_iter()
                .map(|index| self.passes[index].id)
                .collect(),
        })
    }

    fn allocate_slots(
        mut self,
        order: &[usize],
        resource_indices: &HashMap<ResourceId, usize>,
    ) -> CompiledRenderGraph<D> {
        let mut last_uses = vec![0; self.resources.len()];
        for (step, &pass_index) in order.iter().enumerate() {
            let pass = &self.passes[pass_index];
            for resource in pass.reads.iter().chain(&pass.writes) {
                last_uses[resource_indices[resource]] = step;
            }
        }

        let mut slots = HashMap::new();
        let mut slot_descriptors = Vec::new();
        let mut slot_last_uses = Vec::new();
        for (step, &pass_index) in order.iter().enumerate() {
            for &resource in &self.passes[pass_index].writes {
                let index = resource_indices[&resource];
                let Some(descriptor) = self.resources[index].descriptor.take() else {
                    continue;
                };
                let available = slot_descriptors
                    .iter()
                    .zip(&slot_last_uses)
                    .position(|(key, end)| *end < step && key == &descriptor);
                let slot = if let Some(slot) = available {
                    slot_last_uses[slot] = last_uses[index];
                    slot
                } else {
                    let slot = slot_descriptors.len();
                    slot_descriptors.push(descriptor);
                    slot_last_uses.push(last_uses[index]);
                    slot
                };
                slots.insert(resource, slot);
            }
        }

        CompiledRenderGraph {
            pass_order: order.iter().map(|&index| self.passes[index].id).collect(),
            slots,
            slot_descriptors,
        }
    }
}

pub(crate) fn topological_order(
    successors: &[Vec<usize>],
    mut indegrees: Vec<usize>,
) -> Result<Vec<usize>, Vec<usize>> {
    let mut ready: BTreeSet<_> = indegrees
        .iter()
        .enumerate()
        .filter_map(|(index, &degree)| (degree == 0).then_some(index))
        .collect();
    let mut order = Vec::with_capacity(successors.len());
    while let Some(index) = ready.pop_first() {
        order.push(index);
        for &successor in &successors[index] {
            indegrees[successor] -= 1;
            if indegrees[successor] == 0 {
                ready.insert(successor);
            }
        }
    }
    if let Some(blocked) = indegrees.iter().position(|&degree| degree > 0) {
        return Err(dependency_cycle(successors, &indegrees, blocked));
    }
    Ok(order)
}

fn dependency_cycle(
    successors: &[Vec<usize>],
    indegrees: &[usize],
    mut current: usize,
) -> Vec<usize> {
    // Every remaining pass has a predecessor among the remaining passes.
    let mut predecessors = vec![0; successors.len()];
    for (index, dependents) in successors.iter().enumerate() {
        if indegrees[index] > 0 {
            for &dependent in dependents {
                predecessors[dependent] = index;
            }
        }
    }

    let mut path = Vec::new();
    let mut positions = vec![None; successors.len()];
    loop {
        path.push(current);
        if let Some(index) = positions[current] {
            let mut cycle = path.split_off(index);
            cycle.reverse();
            return cycle;
        }
        positions[current] = Some(path.len() - 1);
        current = predecessors[current];
    }
}

/// The command order and transient bindings used to execute a graph.
#[derive(Debug)]
pub struct CompiledRenderGraph<D> {
    pass_order: Vec<PassId>,
    slots: HashMap<ResourceId, usize>,
    slot_descriptors: Vec<D>,
}

impl<D> CompiledRenderGraph<D> {
    /// Returns the IDs in command recording order.
    pub fn pass_order(&self) -> &[PassId] {
        &self.pass_order
    }

    /// Returns the physical slot index for a transient used by the graph.
    pub fn slot(&self, resource: ResourceId) -> Option<usize> {
        self.slots.get(&resource).copied()
    }

    /// Returns the allocation descriptor for each slot, in slot index order.
    pub fn slot_descriptors(&self) -> &[D] {
        &self.slot_descriptors
    }
}

/// An invalid graph declaration or dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphError {
    DuplicatePass(PassId),
    DuplicateResource(ResourceId),
    UndeclaredPass {
        pass: PassId,
        after: PassId,
    },
    UndeclaredResource {
        pass: PassId,
        resource: ResourceId,
    },
    MissingProducer {
        pass: PassId,
        resource: ResourceId,
    },
    MultipleProducers {
        resource: ResourceId,
        first: PassId,
        second: PassId,
    },
    /// The path follows dependencies forward and repeats the starting pass at the end.
    Cycle {
        passes: Vec<PassId>,
    },
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicatePass(pass) => write!(f, "duplicate render pass {:?}", pass.0),
            Self::DuplicateResource(resource) => {
                write!(f, "duplicate render resource {:?}", resource.0)
            }
            Self::UndeclaredPass { pass, after } => write!(
                f,
                "render pass {:?} must run after undeclared pass {:?}",
                pass.0, after.0
            ),
            Self::UndeclaredResource { pass, resource } => write!(
                f,
                "render pass {:?} uses undeclared resource {:?}",
                pass.0, resource.0
            ),
            Self::MissingProducer { pass, resource } => write!(
                f,
                "render pass {:?} reads transient resource {:?} without a producer",
                pass.0, resource.0
            ),
            Self::MultipleProducers {
                resource,
                first,
                second,
            } => write!(
                f,
                "render resource {:?} has multiple producers {:?} and {:?}",
                resource.0, first.0, second.0
            ),
            Self::Cycle { passes } => {
                f.write_str("render pass dependency cycle")?;
                let mut separator = " ";
                for pass in passes {
                    write!(f, "{separator}{:?}", pass.0)?;
                    separator = " -> ";
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for GraphError {}
