//! CPU-side pass scheduling and transient resource allocation.
//!
//! Each resource ID names one logical version. Updating an attachment in place writes its
//! next version. The compiler keeps versions in the same physical slot and orders the update
//! after all readers of the previous version. The caller owns imported bindings and leases.

use std::collections::BTreeSet;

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
#[derive(Hash, Debug, PartialEq, Eq)]
pub struct RenderGraph<D = (), N = ()> {
    resources: Vec<Resource<D>>,
    passes: Vec<Pass<N>>,
}

#[derive(Hash, Debug, PartialEq, Eq)]
struct Resource<D> {
    label: &'static str,
    previous: Option<ResourceId>,
    root: Option<usize>,
    descriptor: Option<D>,
    access: WriteAccess,
    output: bool,
}

#[derive(Hash, Debug, PartialEq, Eq)]
enum WriteAccess {
    ReadOnly,
    WriteOnce,
    Versioned,
}

#[derive(Hash, Debug, PartialEq, Eq)]
struct Pass<N> {
    side_effect: bool,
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

    /// Imports a resource whose producer lives outside this graph. Its versions are read-only.
    pub fn import_read_only(&mut self, label: &'static str) -> ResourceId {
        let id = self.import(label);
        self.resources[id.0].access = WriteAccess::ReadOnly;
        id
    }

    /// Import a candidate that one graph pass stores and all subsequent passes may only read.
    pub fn import_write_once(&mut self, label: &'static str) -> ResourceId {
        let id = self.import(label);
        self.resources[id.0].access = WriteAccess::WriteOnce;
        id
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
            access: WriteAccess::Versioned,
            output: false,
        });
        id
    }

    /// Retains this version's producer and pins the slot through graph completion.
    /// Caller-owned imports already escape without an explicit declaration.
    pub fn mark_output(&mut self, resource: ResourceId) -> Result<(), GraphError> {
        let entry = self
            .resources
            .get_mut(resource.0)
            .filter(|entry| entry.label == resource.1)
            .ok_or(GraphError::UndeclaredOutput(resource))?;
        entry.output = true;
        Ok(())
    }

    /// Declares a producer whose only observable effects are its declared writes.
    /// Ordering constraints alone do not retain it. Declare loads as explicit reads.
    pub fn add_pure_pass(
        &mut self,
        id: PassId,
        node: N,
        reads: &[ResourceId],
        writes: &[ResourceId],
        after: &[PassIndex],
    ) -> PassIndex {
        let index = self.add_pass(id, node, reads, writes, after);
        self.passes[index.0].side_effect = false;
        index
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
            side_effect: true,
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

struct Schedule {
    order: Vec<usize>,
    culled: Vec<PassId>,
    predecessors: Vec<Vec<usize>>,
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
    pub fn compile_with_reuse(
        &self,
        can_reuse: impl Fn(&D) -> bool,
    ) -> Result<CompiledRenderGraph<D, N>, GraphError> {
        let roots = self.attachment_roots()?;
        let schedule = self.schedule(&roots)?;
        Ok(self.allocate_slots(schedule, &roots, can_reuse))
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

    fn schedule(&self, roots: &[usize]) -> Result<Schedule, GraphError> {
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
                let root = roots[index];
                let writable = match self.resources[root].access {
                    WriteAccess::Versioned => true,
                    WriteAccess::WriteOnce => index == root,
                    WriteAccess::ReadOnly => false,
                };
                if !writable {
                    return Err(GraphError::ReadOnlyWrite {
                        pass: pass.id,
                        resource,
                    });
                }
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

        let mut order =
            topological_order(&successors, indegrees).map_err(|cycle| GraphError::Cycle {
                passes: cycle
                    .into_iter()
                    .map(|index| self.passes[index].record.id)
                    .collect(),
            })?;

        // Validate even dead declarations. Only data dependencies require a producer to run.
        let mut culled = Vec::new();
        if self.passes.iter().any(|pass| !pass.side_effect) {
            let mut live = vec![false; self.passes.len()];
            for &index in order.iter().rev() {
                let pass = &self.passes[index];
                live[index] |= pass.side_effect
                    || pass.record.writes.iter().any(|id| {
                        self.resources[id.0].output
                            || self.resources[roots[id.0]].descriptor.is_none()
                    });
                if live[index] {
                    for id in &pass.record.reads {
                        if let Some(producer) = producers[id.0] {
                            live[producer] = true;
                        }
                    }
                }
            }
            order.retain(|&index| {
                if !live[index] {
                    culled.push(self.passes[index].record.id);
                }
                live[index]
            });
        }
        // Invert unique live edges in compiled order to keep predecessors sorted.
        let mut steps = vec![None; self.passes.len()];
        for (step, &index) in order.iter().enumerate() {
            steps[index] = Some(step);
        }
        let mut predecessors = vec![Vec::new(); order.len()];
        // Contract paths through dead passes. A culled version writer must still
        // order the previous writer and its readers before the next write.
        let mut pending = Vec::new();
        let mut visited = vec![None; self.passes.len()];
        for (step, &index) in order.iter().enumerate() {
            pending.push(index);
            while let Some(from) = pending.pop() {
                for &successor in &successors[from] {
                    if visited[successor] == Some(step) {
                        continue;
                    }
                    visited[successor] = Some(step);
                    if let Some(to) = steps[successor] {
                        predecessors[to].push(step);
                    } else {
                        pending.push(successor);
                    }
                }
            }
        }
        Ok(Schedule {
            order,
            culled,
            predecessors,
        })
    }

    fn allocate_slots(
        &self,
        schedule: Schedule,
        roots: &[usize],
        can_reuse: impl Fn(&D) -> bool,
    ) -> CompiledRenderGraph<D, N> {
        let Schedule {
            order,
            culled,
            predecessors,
        } = schedule;
        let mut discardable = vec![false; self.resources.len()];
        let mut last_uses = vec![0; self.resources.len()];
        for (step, &pass_index) in order.iter().enumerate() {
            let pass = &self.passes[pass_index].record;
            for resource in &pass.writes {
                let root = roots[resource.0];
                last_uses[root] = step;
                discardable[resource.0] =
                    self.resources[root].descriptor.is_some() && !self.resources[resource.0].output;
            }
            for resource in &pass.reads {
                last_uses[roots[resource.0]] = step;
                discardable[resource.0] = false;
            }
        }

        for (index, resource) in self.resources.iter().enumerate() {
            if resource.output {
                last_uses[roots[index]] = order.len();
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

        // Allocation assumes serial lifetimes. Track the next safe layer per slot
        // so even a deep reader precedes the next occupant. Keep physical fences
        // separate from the original logical DAG.
        let mut depths = Vec::with_capacity(order.len());
        let mut slot_ready = vec![0; slot_descriptors.len()];
        let mut layers = Vec::new();
        for (step, &index) in order.iter().enumerate() {
            let pass = &self.passes[index].record;
            let bindings = pass
                .reads
                .iter()
                .chain(&pass.writes)
                .filter_map(|id| slots[roots[id.0]]);
            let depth = predecessors[step]
                .iter()
                .map(|&p| depths[p] + 1)
                .chain(bindings.clone().map(|slot| slot_ready[slot]))
                .max()
                .unwrap_or(0);
            for slot in bindings {
                slot_ready[slot] = depth + 1;
            }
            depths.push(depth);
            if depth == layers.len() {
                layers.push(Vec::new());
            }
            layers[depth].push(step);
        }
        CompiledRenderGraph {
            predecessors,
            layers,
            culled,
            discardable,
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
#[derive(Hash, Clone, Debug, PartialEq, Eq)]
pub struct CompiledPass<N> {
    pub id: PassId,
    pub node: N,
    pub reads: Vec<ResourceId>,
    pub writes: Vec<ResourceId>,
}

/// The command order and transient bindings used to execute a graph.
#[derive(Debug)]
pub struct CompiledRenderGraph<D, N = ()> {
    culled: Vec<PassId>,
    discardable: Vec<bool>,
    passes: Vec<CompiledPass<N>>,
    predecessors: Vec<Vec<usize>>,
    layers: Vec<Vec<usize>>,
    slots: Vec<Option<usize>>,
    slot_descriptors: Vec<D>,
}

impl<D, N> CompiledRenderGraph<D, N> {
    /// Pure passes omitted from execution, in their original scheduled order.
    pub fn culled_passes(&self) -> &[PassId] {
        &self.culled
    }

    /// True only for a live write to a transient version with no live reader or export.
    /// This describes the end of the logical step, independent of physical render passes.
    pub fn write_is_discardable(&self, version: ResourceId) -> bool {
        self.discardable.get(version.0).copied().unwrap_or(false)
    }

    /// Returns the pass instances in command recording order.
    pub fn passes(&self) -> &[CompiledPass<N>] {
        &self.passes
    }

    /// Direct live data and ordering dependencies, sorted by compiled step.
    /// Panics if the step is outside the compiled pass table.
    pub fn pass_predecessors(&self, step: usize) -> &[usize] {
        &self.predecessors[step]
    }

    /// Concurrent recording groups in dependency order. Each physical transient
    /// slot is exclusive within a layer, including read-only uses. Submission
    /// still follows the deterministic order of [Self::passes].
    pub fn scheduling_layers(&self) -> &[Vec<usize>] {
        &self.layers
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
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    #[error("duplicate render pass {:?}", .0.0)]
    DuplicatePass(PassId),
    #[error("undeclared graph output {0:?}")]
    UndeclaredOutput(ResourceId),
    #[error("undeclared previous render resource version {0:?}")]
    InvalidPreviousVersion(ResourceId),
    #[error("render resource version {0:?} has multiple successors")]
    BranchedVersion(ResourceId),
    #[error("render pass {:?} must run after undeclared pass {after:?}", .pass.0)]
    UndeclaredPass { pass: PassId, after: PassIndex },
    #[error("render pass {:?} uses undeclared resource {resource:?}", .pass.0)]
    UndeclaredResource { pass: PassId, resource: ResourceId },
    #[error("render pass {:?} reads resource version {resource:?} without a producer", .pass.0)]
    MissingProducer { pass: PassId, resource: ResourceId },
    #[error("render pass {:?} writes read-only resource {resource:?}", .pass.0)]
    ReadOnlyWrite { pass: PassId, resource: ResourceId },
    #[error("render resource version {resource:?} has multiple producers {:?} and {:?}", .first.0, .second.0)]
    MultipleProducers {
        resource: ResourceId,
        first: PassId,
        second: PassId,
    },
    /// The path follows dependencies forward and repeats the starting pass at the end.
    #[error("render pass dependency cycle{}", cycle_suffix(.passes))]
    Cycle { passes: Vec<PassId> },
}

fn cycle_suffix(passes: &[PassId]) -> String {
    let mut suffix = String::new();
    let mut separator = " ";
    for pass in passes {
        use std::fmt::Write;
        let _ = write!(suffix, "{separator}{:?}", pass.0);
        separator = " -> ";
    }
    suffix
}

#[test]
fn e24_stored_candidate_is_exclusive_and_cannot_be_overwritten() {
    let mut graph = RenderGraph::<(), ()>::new();
    let candidate = graph.import_write_once("candidate");
    graph.add_pass(PassId("store"), (), &[], &[candidate], &[]);
    graph.add_pass(PassId("sample"), (), &[candidate], &[], &[]);
    assert_eq!(graph.compile().unwrap().slot(candidate), None);
    let illegal = graph.next_version(candidate);
    graph.add_pass(PassId("overwrite"), (), &[candidate], &[illegal], &[]);
    assert!(
        matches!(graph.compile(), Err(GraphError::ReadOnlyWrite { resource, .. }) if resource == illegal)
    );
}

#[test]
fn e24_random_intervals_match_exclusive_slot_oracle() {
    let mut state = 0x156a_9d1bu32;
    let mut random = |n| {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state % n
    };
    for _ in 0..128 {
        let mut graph = RenderGraph::new();
        let history = graph.import_read_only("pending history");
        let live: Vec<_> = (0..40)
            .map(|_| {
                let start = random(24);
                let end = start + random(24 - start);
                let format = random(4);
                (graph.transient("slot", format), format, start, end)
            })
            .collect();
        let mut last = None;
        for step in 0..24 {
            let mut reads = vec![history];
            let mut writes = vec![];
            for &(id, _, start, end) in &live {
                if step == start {
                    writes.push(id);
                } else if step == end {
                    reads.push(id);
                }
            }
            last = Some(graph.add_pass(PassId("step"), step, &reads, &writes, last.as_slice()));
        }
        let exclusive = graph.compile_with_reuse(|_| false).unwrap();
        let compiled = graph.compile_with_reuse(|&format| format != 3).unwrap();
        assert_eq!(exclusive.slot_descriptors().len(), live.len());
        assert_eq!(compiled.slot(history), None);
        for (i, &(id, format, start, end)) in live.iter().enumerate() {
            let slot = compiled.slot(id).unwrap();
            assert_eq!(
                compiled.slot_descriptors()[slot],
                exclusive.slot_descriptors()[exclusive.slot(id).unwrap()]
            );
            for &(other, _, a, b) in &live[..i] {
                if compiled.slot(other) == Some(slot) {
                    assert!(format != 3 && (end < a || b < start));
                }
            }
        }
    }
}
