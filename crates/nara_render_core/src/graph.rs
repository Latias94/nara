//! CPU-side pass scheduling and transient resource allocation.
//!
//! Each resource ID names one logical version. Updating an attachment in place writes its
//! next version. The compiler keeps versions in the same physical slot and orders the update
//! after all readers of the previous version. The caller owns imported bindings and leases.

use std::{collections::BTreeSet, fmt};

#[cfg(test)]
mod tests;

/// A registration name and diagnostic label. Multiple instances can share a label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PassId(pub &'static str);

/// A version of an attachment, local to the graph that declared it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceId(usize, &'static str);

/// A pass instance, local to the graph that declared it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PassIndex(usize);

/// Pass and resource declarations for one command sequence.
#[derive(Debug, PartialEq, Eq)]
pub struct RenderGraph<D = (), N = ()> {
    resources: Vec<Resource<D>>,
    passes: Vec<Pass<N>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Resource<D> {
    label: &'static str,
    previous: Option<ResourceId>,
    root: Option<usize>,
    descriptor: Option<D>,
}

#[derive(Debug, PartialEq, Eq)]
struct Pass<N> {
    record: CompiledPass<N>,
    after: Vec<PassIndex>,
}

impl<D, N> Default for RenderGraph<D, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D, N> RenderGraph<D, N> {
    pub fn new() -> Self {
        Self {
            resources: Vec::new(),
            passes: Vec::new(),
        }
    }

    /// Declares a caller-owned attachment. Reads use its initial contents when there is no writer.
    pub fn import(&mut self, label: &'static str) -> ResourceId {
        self.resource(label, None, None)
    }

    /// Declares a temporary resource whose descriptor encodes physical slot compatibility.
    pub fn transient(&mut self, label: &'static str, descriptor: D) -> ResourceId {
        self.resource(label, Some(descriptor), None)
    }

    /// Declares the next version of an attachment. A pass must write it before it is read.
    pub fn next_version(&mut self, previous: ResourceId) -> ResourceId {
        self.resource(previous.1, None, Some(previous))
    }

    /// Returns whether two declared versions name the same attachment before slot aliasing.
    pub fn same_root(&self, a: ResourceId, b: ResourceId) -> bool {
        self.attachment_root(a)
            .is_some_and(|root| self.attachment_root(b) == Some(root))
    }

    fn attachment_root(&self, id: ResourceId) -> Option<usize> {
        self.resources
            .get(id.0)
            .filter(|resource| resource.label == id.1)?
            .root
    }

    fn resource(
        &mut self,
        label: &'static str,
        descriptor: Option<D>,
        previous: Option<ResourceId>,
    ) -> ResourceId {
        let id = ResourceId(self.resources.len(), label);
        let root = match previous {
            Some(previous) => self.attachment_root(previous),
            None => Some(id.0),
        };
        self.resources.push(Resource {
            label,
            previous,
            root,
            descriptor,
        });
        id
    }

    /// Declares a pass and its dependencies. References may point to later declarations.
    pub fn add_pass(
        &mut self,
        id: PassId,
        node: N,
        reads: &[ResourceId],
        writes: &[ResourceId],
        after: &[PassIndex],
    ) -> PassIndex {
        let index = PassIndex(self.passes.len());
        self.passes.push(Pass {
            record: CompiledPass {
                id,
                node,
                reads: reads.to_vec(),
                writes: writes.to_vec(),
            },
            after: after.to_vec(),
        });
        index
    }
}

impl<D: Clone + Eq, N: Clone> RenderGraph<D, N> {
    /// Orders passes and assigns transient slots. Ready passes run in declaration order.
    ///
    /// A transient occupies its slot from its writer through its last use, inclusive.
    /// Slots can be reused by later transients with equal descriptors. Unused declarations
    /// receive no slot.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError`] for invalid versions, undeclared dependencies, missing or
    /// conflicting producers, or dependency cycles.
    pub fn compile(&self) -> Result<CompiledRenderGraph<D, N>, GraphError> {
        self.compile_with_reuse(|_| true)
    }

    /// Compiles a graph while keeping attachments with non-ordered producers in exclusive slots.
    pub(crate) fn compile_with_reuse(
        &self,
        can_reuse: impl Fn(&D) -> bool,
    ) -> Result<CompiledRenderGraph<D, N>, GraphError> {
        let roots = self.attachment_roots()?;
        let order = self.schedule()?;
        Ok(self.allocate_slots(&order, &roots, can_reuse))
    }

    fn attachment_roots(&self) -> Result<Vec<usize>, GraphError> {
        let mut roots = Vec::with_capacity(self.resources.len());
        let mut versioned = vec![false; self.resources.len()];
        for (index, entry) in self.resources.iter().enumerate() {
            let root = if let Some(previous) = entry.previous {
                let root = entry
                    .root
                    .ok_or(GraphError::InvalidPreviousVersion(previous))?;
                if std::mem::replace(&mut versioned[previous.0], true) {
                    return Err(GraphError::BranchedVersion(previous));
                }
                root
            } else {
                index
            };
            roots.push(root);
        }
        Ok(roots)
    }

    fn contains(&self, id: ResourceId) -> bool {
        self.resources
            .get(id.0)
            .is_some_and(|resource| resource.label == id.1)
    }

    fn schedule(&self) -> Result<Vec<usize>, GraphError> {
        let resource_index = |pass, resource: ResourceId| {
            if self.contains(resource) {
                Ok(resource.0)
            } else {
                Err(GraphError::UndeclaredResource { pass, resource })
            }
        };
        let mut producers: Vec<Option<usize>> = vec![None; self.resources.len()];
        let mut readers = vec![Vec::new(); self.resources.len()];
        for (pass_index, entry) in self.passes.iter().enumerate() {
            let pass = &entry.record;
            for &resource in &pass.reads {
                readers[resource_index(pass.id, resource)?].push(pass_index);
            }
            for &resource in &pass.writes {
                let index = resource_index(pass.id, resource)?;
                if let Some(first) = producers[index]
                    && first != pass_index
                {
                    return Err(GraphError::MultipleProducers {
                        resource,
                        first: self.passes[first].record.id,
                        second: pass.id,
                    });
                }
                producers[index] = Some(pass_index);
            }
        }

        let mut successors = vec![Vec::new(); self.passes.len()];
        let mut indegrees = vec![0; self.passes.len()];
        let mut dependencies = Vec::new();
        for (pass_index, entry) in self.passes.iter().enumerate() {
            let pass = &entry.record;
            for &resource in &pass.reads {
                let index = resource.0;
                if let Some(producer) = producers[index] {
                    dependencies.push(producer);
                } else if self.resources[index].descriptor.is_some()
                    || self.resources[index].previous.is_some()
                {
                    return Err(GraphError::MissingProducer {
                        pass: pass.id,
                        resource,
                    });
                }
            }
            for &resource in &pass.writes {
                let mut previous = self.resources[resource.0].previous;
                while let Some(version) = previous {
                    dependencies.extend(
                        readers[version.0]
                            .iter()
                            .copied()
                            .filter(|&read| read != pass_index),
                    );
                    if let Some(writer) = producers[version.0] {
                        if writer != pass_index {
                            dependencies.push(writer);
                        }
                        break;
                    }
                    previous = self.resources[version.0].previous;
                }
            }
            for &after in &entry.after {
                if after.0 >= self.passes.len() {
                    return Err(GraphError::UndeclaredPass {
                        pass: pass.id,
                        after,
                    });
                }
                dependencies.push(after.0);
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
                .map(|index| self.passes[index].record.id)
                .collect(),
        })
    }

    fn allocate_slots(
        &self,
        order: &[usize],
        roots: &[usize],
        can_reuse: impl Fn(&D) -> bool,
    ) -> CompiledRenderGraph<D, N> {
        let mut last_uses = vec![0; self.resources.len()];
        for (step, &pass_index) in order.iter().enumerate() {
            let pass = &self.passes[pass_index].record;
            for resource in pass.reads.iter().chain(&pass.writes) {
                last_uses[roots[resource.0]] = step;
            }
        }

        let mut slots = vec![None; self.resources.len()];
        let mut slot_descriptors = Vec::new();
        let mut slot_last_uses = Vec::new();
        for (step, &pass_index) in order.iter().enumerate() {
            for resource in &self.passes[pass_index].record.writes {
                let index = roots[resource.0];
                if slots[index].is_some() {
                    continue;
                }
                let Some(descriptor) = self.resources[index].descriptor.as_ref() else {
                    continue;
                };
                let available = can_reuse(descriptor)
                    .then(|| {
                        slot_descriptors
                            .iter()
                            .zip(&slot_last_uses)
                            .position(|(key, end)| *end < step && key == descriptor)
                    })
                    .flatten();
                let slot = if let Some(slot) = available {
                    slot_last_uses[slot] = last_uses[index];
                    slot
                } else {
                    let slot = slot_descriptors.len();
                    slot_descriptors.push(descriptor.clone());
                    slot_last_uses.push(last_uses[index]);
                    slot
                };
                slots[index] = Some(slot);
            }
        }

        CompiledRenderGraph {
            passes: order
                .iter()
                .map(|&index| self.passes[index].record.clone())
                .collect(),
            slots: roots.iter().map(|&root| slots[root]).collect(),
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

/// A pass instance and its ordered attachment bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledPass<N> {
    pub id: PassId,
    pub node: N,
    pub reads: Vec<ResourceId>,
    pub writes: Vec<ResourceId>,
}

/// The command order and transient bindings used to execute a graph.
#[derive(Debug)]
pub struct CompiledRenderGraph<D, N = ()> {
    passes: Vec<CompiledPass<N>>,
    slots: Vec<Option<usize>>,
    slot_descriptors: Vec<D>,
}

impl<D, N> CompiledRenderGraph<D, N> {
    /// Returns the pass instances in command recording order.
    pub fn passes(&self) -> &[CompiledPass<N>] {
        &self.passes
    }

    /// Returns the physical slot index for a transient used by the graph.
    pub fn slot(&self, resource: ResourceId) -> Option<usize> {
        self.slots.get(resource.0).copied().flatten()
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
    InvalidPreviousVersion(ResourceId),
    BranchedVersion(ResourceId),
    UndeclaredPass {
        pass: PassId,
        after: PassIndex,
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
            Self::InvalidPreviousVersion(resource) => {
                write!(
                    f,
                    "undeclared previous render resource version {resource:?}"
                )
            }
            Self::BranchedVersion(resource) => {
                write!(
                    f,
                    "render resource version {resource:?} has multiple successors"
                )
            }
            Self::UndeclaredPass { pass, after } => write!(
                f,
                "render pass {:?} must run after undeclared pass {after:?}",
                pass.0
            ),
            Self::UndeclaredResource { pass, resource } => write!(
                f,
                "render pass {:?} uses undeclared resource {resource:?}",
                pass.0
            ),
            Self::MissingProducer { pass, resource } => write!(
                f,
                "render pass {:?} reads resource version {resource:?} without a producer",
                pass.0
            ),
            Self::MultipleProducers {
                resource,
                first,
                second,
            } => write!(
                f,
                "render resource version {resource:?} has multiple producers {:?} and {:?}",
                first.0, second.0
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
