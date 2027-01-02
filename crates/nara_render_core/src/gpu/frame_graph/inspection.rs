use super::*;
use std::fmt::Write;

/// The operation recorded by a compiled pass. Arbitrary RenderViewPass steps are opaque.
#[derive(Hash, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderGraphPassKind {
    Clear,
    View,
    Geometry,
    Compute,
    Fullscreen,
    Reconstruct,
    PostProcess,
    Blit,
    Overlay,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RenderGraphPassInfo {
    pub name: &'static str,
    pub kind: RenderGraphPassKind,
    pub reads: Vec<&'static str>,
    pub writes: Vec<&'static str>,
    /// Version-specific decisions in the same order as writes.
    pub attachments: Vec<AttachmentWriteInfo>,
}

/// One logical attachment across all its versions. Pass indices are zero-based and inclusive.
#[derive(Debug, PartialEq, Eq)]
pub struct RenderGraphResourceInfo {
    pub name: &'static str,
    pub first_pass: usize,
    pub last_pass: usize,
    /// Imported attachments have no pool slot. Disjoint lifetimes may share a slot.
    pub alias_group: Option<usize>,
}

/// A producer-to-reader dependency, indexed into the pass and resource tables.
#[derive(Debug, PartialEq, Eq)]
pub struct RenderGraphEdgeInfo {
    pub from: usize,
    pub to: usize,
    pub resource: usize,
}

/// Immutable snapshot of one compiled destination. Only referenced resources are included.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RenderGraphInspection {
    pub passes: Vec<RenderGraphPassInfo>,
    pub culled_passes: Vec<PassId>,
    pub resources: Vec<RenderGraphResourceInfo>,
    pub edges: Vec<RenderGraphEdgeInfo>,
    pub scheduling_layers: Vec<Vec<usize>>,
    pub physical_slot_count: usize,
}

impl RenderGraphInspection {
    /// Slot-safe recording groups indexed into the compiled pass table.
    pub fn scheduling_layers(&self) -> &[Vec<usize>] {
        &self.scheduling_layers
    }

    pub fn to_summary_text(&self) -> String {
        let transient = self
            .resources
            .iter()
            .filter(|r| r.alias_group.is_some())
            .count();
        let mut text = format!(
            "{} passes, {transient} transients, {} physical slots\n",
            self.passes.len(),
            self.physical_slot_count
        );
        for (i, p) in self.passes.iter().enumerate() {
            let _ = writeln!(
                text,
                "{i} {:?} {} reads {:?} writes {:?}",
                p.kind, p.name, p.reads, p.writes
            );
        }
        for (i, r) in self.resources.iter().enumerate() {
            let _ = write!(
                text,
                "r{i} {} [{}..={}] ",
                r.name, r.first_pass, r.last_pass
            );
            if let Some(slot) = r.alias_group {
                let _ = writeln!(text, "slot {slot}");
            } else {
                text.push_str("imported\n");
            }
        }
        text
    }

    pub fn to_mermaid(&self) -> String {
        fn quote(label: &str) -> String {
            label
                .replace('#', "#35;")
                .replace('"', "#quot;")
                .replace(['\r', '\n'], " ")
                .replace('<', "#60;")
                .replace('>', "#62;")
                .replace('|', "#124;")
        }
        let mut text = String::from("flowchart LR\n");
        for (i, p) in self.passes.iter().enumerate() {
            let _ = writeln!(text, "  p{i}[\"{} ({:?})\"]", quote(p.name), p.kind);
        }
        for edge in &self.edges {
            let _ = writeln!(
                text,
                "  p{} -->|\"{}\"| p{}",
                edge.from,
                quote(self.resources[edge.resource].name),
                edge.to
            );
        }
        text
    }
}

// ResourceId is opaque outside nara_render_frame. Retain the declaration names and
// roots here, leaving scheduling, hazard checks and physical allocation to RenderGraph.
#[derive(Default, Debug, PartialEq, Eq)]
pub(in crate::gpu) struct FrameGraph {
    graph: RenderGraph<PooledTextureDescriptor, FrameNode>,
    intents: HashMap<ResourceId, AttachmentIntent>,
    names: HashMap<ResourceId, (ResourceId, &'static str)>,
    write_once: std::collections::HashSet<ResourceId>,
}

// The ordered graph is the structural key. Equality additionally checks the unordered
// attachment annotations, so a hash collision cannot reuse an incompatible plan.
impl std::hash::Hash for FrameGraph {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.graph.hash(state);
    }
}
impl std::ops::Deref for FrameGraph {
    type Target = RenderGraph<PooledTextureDescriptor, FrameNode>;
    fn deref(&self) -> &Self::Target {
        &self.graph
    }
}

impl FrameGraph {
    pub(in crate::gpu) fn import(&mut self, name: &'static str) -> ResourceId {
        let id = self.graph.import(name);
        self.names.insert(id, (id, name));
        id
    }

    pub(super) fn import_write_once(&mut self, name: &'static str) -> ResourceId {
        let id = self.graph.import_write_once(name);
        self.names.insert(id, (id, name));
        self.write_once.insert(id);
        id
    }

    pub(super) fn is_write_once(&self, id: ResourceId) -> bool {
        self.write_once.contains(&id)
    }

    pub(super) fn import_read_only(&mut self, name: &'static str) -> ResourceId {
        let id = self.graph.import_read_only(name);
        self.names.insert(id, (id, name));
        id
    }

    pub(in crate::gpu) fn transient(
        &mut self,
        name: &'static str,
        desc: PooledTextureDescriptor,
    ) -> ResourceId {
        let id = self.graph.transient(name, desc);
        self.names.insert(id, (id, name));
        id
    }

    /// Scratch usage is an explicit opt-in by the overlay or effect that records the pass.
    pub(super) fn scratch(
        &mut self,
        name: &'static str,
        desc: PooledTextureDescriptor,
    ) -> ResourceId {
        let id = self.transient(name, desc.normalized());
        if desc
            .usage
            .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT)
        {
            let role = if desc.format.is_depth_stencil_format() {
                AttachmentRole::Depth
            } else {
                AttachmentRole::Color
            };
            self.intents
                .insert(id, AttachmentIntent::single_clear_discard(role));
        }
        id
    }

    pub(in crate::gpu) fn next_version(&mut self, old: ResourceId) -> ResourceId {
        let id = self.graph.next_version(old);
        if let Some(&entry) = self.names.get(&old) {
            self.names.insert(id, entry);
        }
        id
    }

    pub(in crate::gpu) fn add_pass(
        &mut self,
        id: PassId,
        node: FrameNode,
        reads: &[ResourceId],
        writes: &[ResourceId],
        after: &[PassIndex],
    ) -> PassIndex {
        self.graph.add_pass(id, node, reads, writes, after)
    }

    // A fresh camera layer needs transparent pixels only if a pass loads them.
    pub(super) fn seed_camera_layer(
        &mut self,
        raster: ResourceId,
        after: &[PassIndex],
    ) -> PassIndex {
        self.graph.add_pure_pass(
            PassId("nara.view.layer_clear"),
            FrameNode::ClearTransparent,
            &[],
            &[raster],
            after,
        )
    }

    pub(super) fn set_intent(
        &mut self,
        id: ResourceId,
        intent: AttachmentIntent,
    ) -> Result<(), WgpuRenderError> {
        if self.intents.contains_key(&id) {
            return Err(WgpuRenderError::InvalidTarget(
                "duplicate attachment intent",
            ));
        }
        if intent.escape != AttachmentEscape::Local {
            self.graph.mark_output(id)?;
        }
        self.intents.insert(id, intent);
        Ok(())
    }

    pub(super) fn inspect(
        &self,
        compiled: &CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
        keys: &[GraphResourceKey],
    ) -> RenderGraphInspection {
        use RenderGraphPassKind as Kind;
        let mut indices = HashMap::new();
        let mut producers = HashMap::new();
        let mut resources = Vec::new();
        let mut edges = Vec::new();
        let mut passes = Vec::with_capacity(compiled.passes().len());
        for (i, pass) in compiled.passes().iter().enumerate() {
            let kind = match pass.node {
                FrameNode::Clear(_) | FrameNode::ClearTransparent => Kind::Clear,
                FrameNode::View { kind, .. } => kind,
                FrameNode::Reconstruct { .. } => Kind::Reconstruct,
                FrameNode::ViewOverlay { .. } | FrameNode::Overlay(_) => Kind::Overlay,
                FrameNode::PostProcess { .. } => Kind::PostProcess,
                FrameNode::Effect { .. } => Kind::Fullscreen,
                FrameNode::BlitScene | FrameNode::PresentSrgb => Kind::Blit,
            };
            let mut bindings = |ids: &[ResourceId], write: bool| {
                ids.iter()
                    .map(|id| {
                        let (root, name) = self.names[id];
                        let index = *indices.entry(root).or_insert_with(|| {
                            resources.push(RenderGraphResourceInfo {
                                name,
                                first_pass: i,
                                last_pass: i,
                                alias_group: compiled.slot(root),
                            });
                            resources.len() - 1
                        });
                        resources[index].last_pass = i;
                        if write {
                            producers.insert(*id, i);
                        } else if let Some(&from) = producers.get(id) {
                            edges.push(RenderGraphEdgeInfo {
                                from,
                                to: i,
                                resource: index,
                            });
                        }
                        name
                    })
                    .collect()
            };
            let attachments = pass
                .writes
                .iter()
                .enumerate()
                .map(|(write, &id)| {
                    let key = match pass.node {
                        FrameNode::View { keys_start, .. } => {
                            keys.get(keys_start + pass.reads.len() + write).copied()
                        }
                        _ => None,
                    };
                    let descriptor = compiled
                        .slot(id)
                        .map(|slot| &compiled.slot_descriptors()[slot]);
                    let mut intent = self.intents.get(&id).copied().unwrap_or_else(|| {
                        let role = if descriptor.is_some_and(|d| d.format.is_depth_stencil_format())
                        {
                            AttachmentRole::Depth
                        } else if key == Some(GraphResourceKey::SCENE_COLOR) || kind == Kind::Clear
                        {
                            AttachmentRole::Color
                        } else {
                            AttachmentRole::Aux
                        };
                        AttachmentIntent {
                            role,
                            ..Default::default()
                        }
                    });
                    if descriptor.is_none() {
                        intent.escape = AttachmentEscape::External;
                    }
                    AttachmentWriteInfo::new(
                        key,
                        intent,
                        compiled.write_is_discardable(id),
                        descriptor,
                    )
                })
                .collect();
            passes.push(RenderGraphPassInfo {
                attachments,
                name: pass.id.0,
                kind,
                reads: bindings(&pass.reads, false),
                writes: bindings(&pass.writes, true),
            });
        }
        RenderGraphInspection {
            culled_passes: compiled.culled_passes().to_vec(),
            passes,
            resources,
            edges,
            scheduling_layers: compiled.scheduling_layers().to_vec(),
            physical_slot_count: compiled.slot_descriptors().len(),
        }
    }
}
