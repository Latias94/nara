use std::{collections::BTreeMap, time::Duration};

use nara_asset::AssetProductRef;
use nara_core::{EntityUuid, Vec2, wire::ByteReader};
use uuid::Uuid;

use super::{
    AnimComparison, AnimParam, AnimParameter, AnimationGraphError, BlendTimeSync, BoneMask,
    ClipNode, LayerMode, StateAlias, TransitionSource,
    blend_space::{BlendSpace2d, Topology},
    definition::{
        Condition, GraphData, MAX_CONDITIONS, MAX_MASK_JOINTS, MAX_NAME_BYTES, MAX_NODES,
        MAX_PARAMETERS, MAX_STATE_EVENTS, MAX_TRANSITIONS, Machine, Node, State, Transition,
        Weight,
    },
};
use crate::PropertyPlaybackMode;

use AnimationGraphError::InvalidCooked;

const MAGIC: [u8; 4] = *b"NAGR";
const VERSION: u16 = 1;
const MAX_COOKED_BYTES: usize = 16 * 1024 * 1024;

type GraphNode = Node<usize, BlendSpace2d>;
type Result<T> = std::result::Result<T, AnimationGraphError>;

/// Validated NAGR v1 data with exact NPAN product references and baked blend-space tables.
#[derive(Debug)]
pub struct CookedAnimationGraph {
    pub(super) data: GraphData<usize, BlendSpace2d>,
    pub(super) clip_dependencies: Vec<AssetProductRef>,
}

impl CookedAnimationGraph {
    /// Decodes one NAGR v1 payload. The header is `NAGR`, version `u16`, and zero flags `u16`.
    /// Three count-prefixed tables follow: sorted unique 32-byte clip product keys, parameters
    /// sorted by name, and node records in postorder (root last). A child occupies one contiguous
    /// subtree. Indices are zero-based `u32`. Variable lists use a `u32` count. Text uses a `u16`
    /// byte length and UTF-8. Numeric payloads are little-endian and durations use `u64` ns.
    /// Option and boolean tags are `u8` values 0 and 1. See the node readers for record layouts.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_COOKED_BYTES {
            return Err(InvalidCooked("payload exceeds the byte limit"));
        }
        let mut reader = Reader(ByteReader::new(bytes));
        if reader.array()? != MAGIC {
            return Err(InvalidCooked("incorrect magic"));
        }
        let version = u16::from_le_bytes(reader.array()?);
        if version != VERSION {
            return Err(AnimationGraphError::UnsupportedVersion(version));
        }
        if reader.array()? != [0, 0] {
            return Err(InvalidCooked("nonzero flags"));
        }
        let clip_dependencies = reader.list(MAX_NODES, 32, |reader| {
            AssetProductRef::from_bytes(reader.array()?)
                .map_err(|_| InvalidCooked("invalid clip product key"))
        })?;
        if clip_dependencies.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(InvalidCooked("clip keys must be sorted and unique"));
        }
        let parameters = reader.list(MAX_PARAMETERS, 4, |reader| {
            Ok(AnimParameter::new(reader.text()?, reader.parameter()?))
        })?;
        let node_count = reader.index()?;
        if node_count > MAX_NODES {
            return Err(InvalidCooked("node count exceeds limit"));
        }
        let mut edges_left = node_count.saturating_sub(1);
        let nodes = reader.items(node_count, 1, |reader| reader.node(&mut edges_left))?;
        if !reader.0.is_empty() {
            return Err(InvalidCooked("trailing bytes"));
        }
        let mut used = vec![false; clip_dependencies.len()];
        for node in &nodes {
            if let Node::Clip(clip) = node {
                *used
                    .get_mut(clip.clip)
                    .ok_or(InvalidCooked("invalid clip dependency index"))? = true;
            }
        }
        if used.contains(&false) {
            return Err(InvalidCooked("unused clip dependency"));
        }
        let data = GraphData::from_nodes(parameters, nodes, |space| space.points.len())?;
        Ok(Self {
            data,
            clip_dependencies,
        })
    }

    /// Encodes the validated graph and its baked topology deterministically.
    pub fn encode_cooked(&self) -> Result<Vec<u8>> {
        let mut writer = Writer(MAGIC.to_vec());
        writer.0.extend(VERSION.to_le_bytes());
        writer.0.extend([0, 0]);
        writer.index(self.clip_dependencies.len());
        for dependency in &self.clip_dependencies {
            writer.0.extend(dependency.to_bytes());
        }
        writer.index(self.data.parameters.len());
        for parameter in &self.data.parameters {
            writer.text(&parameter.name);
            writer.parameter(parameter.default);
        }
        writer.index(self.data.nodes.len());
        for entry in &self.data.nodes {
            writer.node(&entry.kind)?;
            if writer.0.len() > MAX_COOKED_BYTES {
                return Err(InvalidCooked("payload exceeds the byte limit"));
            }
        }
        Ok(writer.0)
    }

    #[must_use]
    pub fn clip_dependencies(&self) -> &[AssetProductRef] {
        &self.clip_dependencies
    }
}

const MODES: [PropertyPlaybackMode; 3] = [
    PropertyPlaybackMode::Once,
    PropertyPlaybackMode::Loop,
    PropertyPlaybackMode::PingPong,
];
const SYNC: [BlendTimeSync; 2] = [BlendTimeSync::Independent, BlendTimeSync::Phase];
const LAYERS: [LayerMode; 2] = [LayerMode::Additive, LayerMode::Override];
const COMPARISONS: [AnimComparison; 6] = [
    AnimComparison::Equal,
    AnimComparison::NotEqual,
    AnimComparison::Less,
    AnimComparison::LessOrEqual,
    AnimComparison::Greater,
    AnimComparison::GreaterOrEqual,
];

struct Reader<'a>(ByteReader<'a>);

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Result<&[u8]> {
        self.0
            .take(len)
            .map_err(|_| InvalidCooked("truncated payload"))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.0
            .array()
            .map_err(|_| InvalidCooked("truncated payload"))
    }

    fn byte(&mut self) -> Result<u8> {
        self.0.u8().map_err(|_| InvalidCooked("truncated payload"))
    }

    fn boolean(&mut self) -> Result<bool> {
        self.0.bool().map_err(|error| match error {
            nara_core::wire::WireError::Truncated => InvalidCooked("truncated payload"),
            _ => InvalidCooked("invalid boolean or option tag"),
        })
    }

    fn tag<T: Copy>(&mut self, tags: &[T]) -> Result<T> {
        tags.get(usize::from(self.byte()?))
            .copied()
            .ok_or(InvalidCooked("invalid enum tag"))
    }

    fn index(&mut self) -> Result<usize> {
        Ok(self
            .0
            .u32()
            .map_err(|_| InvalidCooked("truncated payload"))? as usize)
    }

    fn list<T>(
        &mut self,
        limit: usize,
        minimum_bytes: usize,
        read: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let count = self.index()?;
        if count > limit {
            return Err(InvalidCooked("list exceeds count limit"));
        }
        self.items(count, minimum_bytes, read)
    }

    fn items<T>(
        &mut self,
        count: usize,
        minimum_bytes: usize,
        mut read: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut out = self
            .0
            .reserve_vec::<T>(count, count, minimum_bytes)
            .map_err(|_| InvalidCooked("list exceeds remaining byte limit"))?;
        for _ in 0..count {
            out.push(read(self)?);
        }
        Ok(out)
    }

    fn child_list<T>(
        &mut self,
        edges_left: &mut usize,
        minimum_bytes: usize,
        read: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let count = self.index()?;
        consume_edges(edges_left, count)?;
        self.items(count, minimum_bytes, read)
    }

    fn text(&mut self) -> Result<String> {
        let len = usize::from(u16::from_le_bytes(self.array()?));
        if !(1..=MAX_NAME_BYTES).contains(&len) {
            return Err(InvalidCooked("name exceeds length limit or is empty"));
        }
        std::str::from_utf8(self.take(len)?)
            .map(str::to_owned)
            .map_err(|_| InvalidCooked("invalid UTF-8"))
    }

    fn float(&mut self) -> Result<f32> {
        let value = f32::from_le_bytes(self.array()?);
        value
            .is_finite()
            .then_some(value)
            .ok_or(InvalidCooked("nonfinite float"))
    }

    fn parameter(&mut self) -> Result<AnimParam> {
        Ok(match self.byte()? {
            0 => AnimParam::Bool(self.boolean()?),
            1 => AnimParam::Float(self.float()?),
            2 => AnimParam::Int(i32::from_le_bytes(self.array()?)),
            3 => AnimParam::Trigger,
            _ => return Err(InvalidCooked("invalid animation parameter tag")),
        })
    }

    fn node(&mut self, edges_left: &mut usize) -> Result<GraphNode> {
        Ok(match self.byte()? {
            0 => Node::Clip(ClipNode {
                clip: self.index()?,
                mode: self.boolean()?.then(|| self.tag(&MODES)).transpose()?,
                speed: self.float()?,
                mirror: self.boolean()?,
            }),
            1 => {
                let parameter = self.index()?;
                let time_sync = self.tag(&SYNC)?;
                let (positions, children) = self
                    .child_list(edges_left, 8, |r| Ok((r.float()?, r.index()?)))?
                    .into_iter()
                    .unzip();
                Node::Blend1D {
                    parameter,
                    positions,
                    children,
                    time_sync,
                }
            }
            2 => {
                let x = self.index()?;
                let y = self.index()?;
                let time_sync = self.tag(&SYNC)?;
                let (points, children) = self
                    .child_list(edges_left, 12, |r| {
                        Ok((Vec2::new(r.float()?, r.float()?), r.index()?))
                    })?
                    .into_iter()
                    .unzip();
                let topology = match self.byte()? {
                    0 => Topology::Single,
                    1 => Topology::Collinear {
                        ordered_indices: self
                            .list(MAX_NODES, 4, |r| Ok(u32::from_le_bytes(r.array()?)))?,
                    },
                    2 => Topology::Triangulated {
                        triangles: self.list(2 * MAX_NODES, 12, Reader::indices)?,
                        hull_edges: self.list(MAX_NODES, 8, Reader::indices)?,
                    },
                    _ => return Err(InvalidCooked("invalid blend topology tag")),
                };
                let space = BlendSpace2d::from_tables(points, topology)
                    .ok_or(InvalidCooked("invalid baked blend topology"))?;
                Node::Blend2D {
                    x,
                    y,
                    space,
                    children,
                    time_sync,
                }
            }
            3 => {
                consume_edges(edges_left, 2)?;
                let base = self.index()?;
                let layer = self.index()?;
                let mode = self.tag(&LAYERS)?;
                let weight = if self.boolean()? {
                    Weight::Parameter(self.index()?)
                } else {
                    Weight::Constant(self.float()?)
                };
                let mask = self.boolean()?.then(|| self.mask()).transpose()?;
                Node::Layer {
                    base,
                    layer,
                    mask,
                    mode,
                    weight,
                }
            }
            4 => Node::Machine(self.machine(edges_left)?),
            _ => return Err(InvalidCooked("invalid graph node tag")),
        })
    }

    fn indices<const N: usize>(&mut self) -> Result<[u32; N]> {
        let mut indices = [0; N];
        for index in &mut indices {
            *index = u32::from_le_bytes(self.array()?);
        }
        Ok(indices)
    }

    fn mask(&mut self) -> Result<BoneMask> {
        let owner = self.float()?;
        let mut joints = BTreeMap::new();
        for (joint, weight) in self.list(MAX_MASK_JOINTS, 20, |reader| {
            let joint = EntityUuid::try_from_uuid(Uuid::from_bytes(reader.array()?))
                .map_err(|_| InvalidCooked("nil mask joint"))?;
            Ok((joint, reader.float()?))
        })? {
            if joints
                .last_key_value()
                .is_some_and(|(previous, _)| *previous >= joint)
            {
                return Err(InvalidCooked("mask joints must be sorted and unique"));
            }
            joints.insert(joint, weight);
        }
        Ok(BoneMask { joints, owner })
    }

    fn machine(&mut self, edges_left: &mut usize) -> Result<Machine> {
        let initial = self.index()?;
        let states = self.child_list(edges_left, 15, |r| {
            Ok(State {
                name: r.text()?,
                node: r.index()?,
                on_enter: r.list(MAX_STATE_EVENTS, 3, Reader::text)?,
                on_exit: r.list(MAX_STATE_EVENTS, 3, Reader::text)?,
            })
        })?;
        let aliases = self.list(MAX_NODES, 7, |r| {
            Ok(StateAlias {
                name: r.text()?,
                states: r.list(MAX_NODES, 4, Reader::index)?,
            })
        })?;
        let transitions = self.list(MAX_TRANSITIONS, 18, |r| {
            let from = match r.byte()? {
                0 => TransitionSource::Any,
                1 => TransitionSource::State(r.index()?),
                2 => TransitionSource::Alias(r.index()?),
                _ => return Err(InvalidCooked("invalid transition source tag")),
            };
            Ok(Transition {
                from,
                to: r.index()?,
                exit_time: r.boolean()?.then(|| r.float()).transpose()?,
                crossfade: Duration::from_nanos(u64::from_le_bytes(r.array()?)),
                conditions: r.list(MAX_CONDITIONS, 6, |r| {
                    Ok(Condition {
                        parameter: r.index()?,
                        comparison: r.tag(&COMPARISONS)?,
                        value: r.parameter()?,
                    })
                })?,
            })
        })?;
        Ok(Machine {
            initial,
            states,
            aliases,
            transitions,
        })
    }
}

fn consume_edges(edges_left: &mut usize, count: usize) -> Result<()> {
    *edges_left = edges_left
        .checked_sub(count)
        .ok_or(InvalidCooked("child-edge budget exceeded"))?;
    Ok(())
}

struct Writer(Vec<u8>);

impl Writer {
    fn byte(&mut self, value: u8) {
        self.0.push(value);
    }

    fn index(&mut self, value: usize) {
        self.0.extend((value as u32).to_le_bytes());
    }

    fn float(&mut self, value: f32) {
        self.0.extend(value.to_le_bytes());
    }

    fn tag<T: PartialEq>(&mut self, tags: &[T], tag: T) -> Result<()> {
        let index = tags
            .iter()
            .position(|item| *item == tag)
            .ok_or(InvalidCooked("invalid enum tag"))?;
        self.byte(index as u8);
        Ok(())
    }

    fn text(&mut self, value: &str) {
        self.0.extend((value.len() as u16).to_le_bytes());
        self.0.extend(value.as_bytes());
    }

    fn parameter(&mut self, parameter: AnimParam) {
        match parameter {
            AnimParam::Bool(value) => self.0.extend([0, u8::from(value)]),
            AnimParam::Float(value) => {
                self.byte(1);
                self.float(value);
            }
            AnimParam::Int(value) => {
                self.byte(2);
                self.0.extend(value.to_le_bytes());
            }
            AnimParam::Trigger => self.byte(3),
        }
    }

    fn node(&mut self, node: &GraphNode) -> Result<()> {
        self.write_node(node, |w, c| w.index(*c))
    }
    fn write_node<C>(
        &mut self,
        node: &Node<C, BlendSpace2d>,
        write_clip: impl FnOnce(&mut Self, &C),
    ) -> Result<()> {
        match node {
            Node::Clip(clip) => {
                self.byte(0);
                write_clip(self, &clip.clip);
                self.byte(u8::from(clip.mode.is_some()));
                if let Some(mode) = clip.mode {
                    self.tag(&MODES, mode)?;
                }
                self.float(clip.speed);
                self.byte(u8::from(clip.mirror));
            }
            Node::Blend1D {
                parameter,
                positions,
                children,
                time_sync,
            } => {
                self.byte(1);
                self.index(*parameter);
                self.tag(&SYNC, *time_sync)?;
                self.index(children.len());
                for (&position, &child) in positions.iter().zip(children) {
                    self.float(position);
                    self.index(child);
                }
            }
            Node::Blend2D {
                x,
                y,
                space,
                children,
                time_sync,
            } => {
                self.byte(2);
                self.index(*x);
                self.index(*y);
                self.tag(&SYNC, *time_sync)?;
                self.index(children.len());
                for (point, &child) in space.points.iter().zip(children) {
                    self.float(point.x);
                    self.float(point.y);
                    self.index(child);
                }
                match &space.topology {
                    Topology::Single => self.byte(0),
                    Topology::Collinear { ordered_indices } => {
                        self.byte(1);
                        self.indices(ordered_indices.iter().copied().map(|index| [index]));
                    }
                    Topology::Triangulated {
                        triangles,
                        hull_edges,
                    } => {
                        self.byte(2);
                        self.indices(triangles.iter().copied());
                        self.indices(hull_edges.iter().copied());
                    }
                }
            }
            Node::Layer {
                base,
                layer,
                mask,
                mode,
                weight,
            } => {
                self.byte(3);
                self.index(*base);
                self.index(*layer);
                self.tag(&LAYERS, *mode)?;
                match *weight {
                    Weight::Constant(value) => {
                        self.byte(0);
                        self.float(value);
                    }
                    Weight::Parameter(index) => {
                        self.byte(1);
                        self.index(index);
                    }
                }
                self.byte(u8::from(mask.is_some()));
                if let Some(mask) = mask {
                    self.float(mask.owner);
                    self.index(mask.joints.len());
                    for (joint, &weight) in &mask.joints {
                        self.0.extend(joint.as_uuid().as_bytes());
                        self.float(weight);
                    }
                }
            }
            Node::Machine(machine) => {
                self.byte(4);
                self.machine(machine)?;
            }
        }
        Ok(())
    }

    fn indices<const N: usize>(&mut self, indices: impl ExactSizeIterator<Item = [u32; N]>) {
        self.index(indices.len());
        for record in indices {
            for index in record {
                self.0.extend(index.to_le_bytes());
            }
        }
    }

    fn machine(&mut self, machine: &Machine) -> Result<()> {
        self.index(machine.initial);
        self.index(machine.states.len());
        for state in &machine.states {
            self.text(&state.name);
            self.index(state.node);
            for events in [&state.on_enter, &state.on_exit] {
                self.index(events.len());
                for event in events {
                    self.text(event);
                }
            }
        }
        self.index(machine.aliases.len());
        for alias in &machine.aliases {
            self.text(&alias.name);
            self.index(alias.states.len());
            for &index in &alias.states {
                self.index(index);
            }
        }
        self.index(machine.transitions.len());
        for rule in &machine.transitions {
            match rule.from {
                TransitionSource::Any => self.byte(0),
                TransitionSource::State(index) => {
                    self.byte(1);
                    self.index(index);
                }
                TransitionSource::Alias(index) => {
                    self.byte(2);
                    self.index(index);
                }
            }
            self.index(rule.to);
            self.byte(u8::from(rule.exit_time.is_some()));
            if let Some(time) = rule.exit_time {
                self.float(time);
            }
            let nanoseconds = u64::try_from(rule.crossfade.as_nanos())
                .map_err(|_| InvalidCooked("crossfade exceeds duration limit"))?;
            self.0.extend(nanoseconds.to_le_bytes());
            self.index(rule.conditions.len());
            for condition in &rule.conditions {
                self.index(condition.parameter);
                self.tag(&COMPARISONS, condition.comparison)?;
                self.parameter(condition.value);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/animation/graph/cooked/tests.rs"]
mod tests;

#[cfg(feature = "runtime")]
pub(super) fn encode_runtime(
    handle: nara_asset::Handle<super::AnimationGraph>,
    graph: &super::AnimationGraph,
    world: &nara_ecs::World,
    out: &mut nara_app::FixedBytes<'_>,
) {
    // Direct clips precede the length-framed graph. Cache both in their original order.
    out.cached_asset_bytes(crate::checkpoint::key(world, handle), |out| {
        let encoded = write_runtime(graph, world, out);
        out.encoded_bytes(encoded);
    });
}

#[cfg(feature = "runtime")]
fn write_runtime(
    graph: &super::AnimationGraph,
    world: &nara_ecs::World,
    out: &mut nara_app::FixedBytes<'_>,
) -> Result<Vec<u8>> {
    let mut writer = Writer(Vec::new());
    writer.index(graph.0.parameters.len());
    for p in &graph.0.parameters {
        writer.text(&p.name);
        writer.parameter(p.default);
    }
    writer.index(graph.0.nodes.len());
    for entry in &graph.0.nodes {
        writer.write_node(&entry.kind, |writer, link| match link {
            super::loader::ClipLink::Direct(handle) => {
                writer.byte(0);
                crate::checkpoint::clip(world, *handle, out);
            }
            super::loader::ClipLink::Dependency(index) => {
                writer.byte(1);
                writer.0.extend(graph.1[*index].to_bytes());
            }
            #[cfg(feature = "skeletal-3d")]
            super::loader::ClipLink::Skeletal(handle) => {
                writer.byte(2);
                crate::checkpoint::asset(world, *handle, out);
                if let Some(assets) =
                    world.get_resource::<nara_asset::Assets<crate::SkeletalClipAsset>>()
                    && let Some(clip) = assets.get(*handle)
                {
                    out.bytes(clip.as_bytes());
                }
            }
        })?;
    }
    if !graph.0.sync_groups.is_empty() {
        writer.index(graph.0.sync_groups.len());
        for (&slot, binding) in &graph.0.sync_groups {
            writer.index(slot);
            writer.text(&binding.group);
            writer.byte(binding.role as u8);
        }
    }
    Ok(writer.0)
}
