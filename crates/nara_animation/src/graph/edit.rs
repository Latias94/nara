//! State IDs follow named paths, independently of state order. RON and NAGR stay index-based.
use super::AnimationGraphError::{self as Error, InvalidGraph};
use super::{
    definition::{GraphData, Node, Weight},
    source::{ClipReference, Document},
    *,
};
use nara_asset::AssetProductRef;
use nara_core::Vec2;
use std::{collections::BTreeMap, time::Duration};

/// Stable across permutations, insertions and reloads. Renaming changes the path on reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateEditId(u64);

// FNV-1a over length-prefixed path segments. Reject collisions on admission.
fn child(path: u64, key: &[u8]) -> u64 {
    (key.len() as u64)
        .to_le_bytes()
        .iter()
        .chain(key)
        .fold(path, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}
#[derive(Clone, Debug)]
pub struct EditableState {
    pub id: StateEditId,
    pub name: String,
    pub node: EditableNode,
    pub on_enter: Vec<String>,
    pub on_exit: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct EditableAlias {
    pub name: String,
    pub states: Vec<StateEditId>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditableTransitionSource {
    Any,
    State(StateEditId),
    Alias(String),
}
#[derive(Clone, Debug)]
pub struct EditableTransition {
    pub from: EditableTransitionSource,
    pub to: StateEditId,
    pub conditions: Vec<AnimCondition>,
    pub exit_time: Option<f32>,
    pub crossfade: Duration,
}
#[derive(Clone, Debug)]
pub struct EditableStateMachine {
    path: u64,
    pub initial: StateEditId,
    pub states: Vec<EditableState>,
    pub aliases: Vec<EditableAlias>,
    pub transitions: Vec<EditableTransition>,
}
impl EditableStateMachine {
    pub fn state(&self, id: StateEditId) -> Result<&EditableState, Error> {
        self.states
            .iter()
            .find(|s| s.id == id)
            .ok_or(InvalidGraph("unknown state ID"))
    }
    pub fn insert(
        &mut self,
        index: usize,
        name: String,
        node: EditableNode,
    ) -> Result<StateEditId, Error> {
        let id = StateEditId(child(self.path, name.as_bytes()));
        if index > self.states.len() || name.is_empty() || self.states.iter().any(|s| s.id == id) {
            return Err(InvalidGraph("invalid or duplicate state insertion"));
        }
        self.states.insert(
            index,
            EditableState {
                id,
                name,
                node,
                on_enter: vec![],
                on_exit: vec![],
            },
        );
        Ok(id)
    }
    pub fn reorder(&mut self, order: &[StateEditId]) -> Result<(), Error> {
        let ranks: BTreeMap<_, _> = order
            .iter()
            .copied()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        if order.len() != self.states.len()
            || ranks.len() != order.len()
            || self.states.iter().any(|s| !ranks.contains_key(&s.id))
        {
            return Err(InvalidGraph("expected a permutation of state IDs"));
        }
        self.states.sort_unstable_by_key(|s| ranks[&s.id]);
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub enum EditableNode {
    Clip(ClipNode<AssetProductRef>),
    Blend1D {
        parameter: String,
        samples: Vec<(f32, Self)>,
        time_sync: BlendTimeSync,
    },
    Blend2D {
        x_parameter: String,
        y_parameter: String,
        samples: Vec<(Vec2, Self)>,
        time_sync: BlendTimeSync,
    },
    AddLayer {
        base: Box<Self>,
        layer: Box<Self>,
        mask: Option<BoneMask>,
        mode: LayerMode,
        weight: LayerWeight,
    },
    StateMachine(EditableStateMachine),
}
#[derive(Clone, Debug)]
pub struct EditableAnimationGraph {
    pub parameters: Vec<AnimParameter>,
    pub root: EditableNode,
}
impl EditableAnimationGraph {
    pub fn from_ron(text: &str) -> Result<Self, Error> {
        Self::from_source(&AnimationGraphSource::from_ron(text)?)
    }
    pub fn from_source(source: &AnimationGraphSource) -> Result<Self, Error> {
        let data = &source.data;
        let graph = Self {
            parameters: data.parameters.clone(),
            root: EditableNode::read(data, data.root(), 0xcbf29ce484222325),
        };
        graph.document(&mut BTreeMap::new())?;
        Ok(graph)
    }
    pub fn to_source(&self) -> Result<AnimationGraphSource, Error> {
        AnimationGraphSource::compile(self.document(&mut BTreeMap::new())?)
    }
    pub fn to_ron(&self) -> Result<String, Error> {
        self.to_source()?;
        let pretty = ron::ser::PrettyConfig::new().new_line("\n").depth_limit(6);
        let mut text = ron::Options::default()
            .with_recursion_limit(definition::MAX_DEPTH * 12)
            .to_string_pretty(&self.document(&mut BTreeMap::new())?, pretty)?;
        text.push('\n');
        source::validate_source_size(text.len())?;
        Ok(text)
    }
    pub(super) fn document(
        &self,
        ids: &mut BTreeMap<StateEditId, usize>,
    ) -> Result<Document, Error> {
        Ok(Document {
            parameters: self.parameters.clone(),
            root: self.root.write(ids, &mut 0, 1)?,
        })
    }
}
impl EditableNode {
    fn read(data: &GraphData<AssetProductRef, Vec<Vec2>>, slot: usize, path: u64) -> Self {
        let name = |i: usize| data.parameters[i].name.clone();
        let at = |i: usize, node| Self::read(data, node, child(path, &(i as u64).to_le_bytes()));
        match &data.nodes[slot].kind {
            Node::Clip(c) => Self::Clip(*c),
            Node::Blend1D {
                parameter,
                positions,
                children,
                time_sync,
            } => Self::Blend1D {
                parameter: name(*parameter),
                samples: children
                    .iter()
                    .enumerate()
                    .map(|(i, &n)| (positions[i], at(i, n)))
                    .collect(),
                time_sync: *time_sync,
            },
            Node::Blend2D {
                x,
                y,
                space,
                children,
                time_sync,
            } => Self::Blend2D {
                x_parameter: name(*x),
                y_parameter: name(*y),
                samples: children
                    .iter()
                    .enumerate()
                    .map(|(i, &n)| (space[i], at(i, n)))
                    .collect(),
                time_sync: *time_sync,
            },
            Node::Layer {
                base,
                layer,
                mask,
                mode,
                weight,
            } => Self::AddLayer {
                base: Box::new(at(0, *base)),
                layer: Box::new(at(1, *layer)),
                mask: mask.clone(),
                mode: *mode,
                weight: match weight {
                    Weight::Constant(w) => LayerWeight::Constant(*w),
                    Weight::Parameter(p) => LayerWeight::Parameter(name(*p)),
                },
            },
            Node::Machine(m) => {
                let id = |i: usize| StateEditId(child(path, m.states[i].name.as_bytes()));
                Self::StateMachine(EditableStateMachine {
                    path,
                    initial: id(m.initial),
                    states: m
                        .states
                        .iter()
                        .enumerate()
                        .map(|(i, s)| EditableState {
                            id: id(i),
                            name: s.name.clone(),
                            on_enter: s.on_enter.clone(),
                            on_exit: s.on_exit.clone(),
                            node: Self::read(data, s.node, id(i).0),
                        })
                        .collect(),
                    aliases: m
                        .aliases
                        .iter()
                        .map(|a| EditableAlias {
                            name: a.name.clone(),
                            states: a.states.iter().copied().map(id).collect(),
                        })
                        .collect(),
                    transitions: m
                        .transitions
                        .iter()
                        .map(|t| EditableTransition {
                            from: match t.from {
                                TransitionSource::Any => EditableTransitionSource::Any,
                                TransitionSource::State(i) => {
                                    EditableTransitionSource::State(id(i))
                                }
                                TransitionSource::Alias(i) => {
                                    EditableTransitionSource::Alias(m.aliases[i].name.clone())
                                }
                            },
                            to: id(t.to),
                            exit_time: t.exit_time,
                            crossfade: t.crossfade,
                            conditions: t
                                .conditions
                                .iter()
                                .map(|c| {
                                    let parameter = name(c.parameter);
                                    let comparison = c.comparison;
                                    match c.value {
                                        AnimParam::Bool(value) => {
                                            AnimCondition::Bool { parameter, value }
                                        }
                                        AnimParam::Float(value) => AnimCondition::Float {
                                            parameter,
                                            value,
                                            comparison,
                                        },
                                        AnimParam::Int(value) => AnimCondition::Int {
                                            parameter,
                                            value,
                                            comparison,
                                        },
                                        AnimParam::Trigger => AnimCondition::Trigger { parameter },
                                    }
                                })
                                .collect(),
                        })
                        .collect(),
                })
            }
        }
    }
    // Record each state root's postorder slot while resolving the machine-local references.
    fn write(
        &self,
        ids: &mut BTreeMap<StateEditId, usize>,
        count: &mut usize,
        depth: usize,
    ) -> Result<AnimationNode<ClipReference>, Error> {
        if depth > definition::MAX_DEPTH || *count >= definition::MAX_NODES {
            return Err(InvalidGraph("node count or nesting depth exceeded"));
        }
        let mut emit = |node: &Self| node.write(ids, count, depth + 1);
        let node = match self {
            Self::Clip(c) => AnimationNode::Clip(ClipNode {
                clip: if c.clip.is_primary() {
                    ClipReference::Asset(c.clip.source_id())
                } else {
                    ClipReference::Product(c.clip)
                },
                mode: c.mode,
                speed: c.speed,
                mirror: c.mirror,
            }),
            Self::Blend1D {
                parameter,
                samples,
                time_sync,
            } => AnimationNode::Blend1D(Blend1DNode {
                parameter: parameter.clone(),
                samples: samples
                    .iter()
                    .map(|(p, n)| Ok((*p, emit(n)?)))
                    .collect::<Result<_, Error>>()?,
                time_sync: *time_sync,
            }),
            Self::Blend2D {
                x_parameter,
                y_parameter,
                samples,
                time_sync,
            } => AnimationNode::Blend2D(Blend2DNode {
                x_parameter: x_parameter.clone(),
                y_parameter: y_parameter.clone(),
                samples: samples
                    .iter()
                    .map(|(p, n)| Ok((*p, emit(n)?)))
                    .collect::<Result<_, Error>>()?,
                time_sync: *time_sync,
            }),
            Self::AddLayer {
                base,
                layer,
                mask,
                mode,
                weight,
            } => AnimationNode::AddLayer(AddLayerNode {
                base: Box::new(emit(base)?),
                layer: Box::new(emit(layer)?),
                mask: mask.clone(),
                mode: *mode,
                weight: weight.clone(),
            }),
            Self::StateMachine(m) => {
                let ranks: BTreeMap<_, _> = m
                    .states
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.id, i))
                    .collect();
                let rank = |id: &StateEditId| {
                    ranks
                        .get(id)
                        .copied()
                        .ok_or(InvalidGraph("unknown state ID in machine"))
                };
                let mut states = Vec::new();
                for s in &m.states {
                    let node = s.node.write(ids, count, depth + 1)?;
                    if ids.insert(s.id, *count - 1).is_some() {
                        return Err(InvalidGraph("duplicate state edit ID"));
                    }
                    states.push(AnimationState {
                        name: s.name.clone(),
                        node,
                        on_enter: s.on_enter.clone(),
                        on_exit: s.on_exit.clone(),
                    });
                }
                let aliases = m
                    .aliases
                    .iter()
                    .map(|a| {
                        Ok(StateAlias {
                            name: a.name.clone(),
                            states: a.states.iter().map(rank).collect::<Result<_, _>>()?,
                        })
                    })
                    .collect::<Result<_, Error>>()?;
                let transitions = m
                    .transitions
                    .iter()
                    .map(|t| {
                        if t.crossfade.as_nanos() > u128::from(u64::MAX) {
                            return Err(InvalidGraph("crossfade exceeds RON nanosecond range"));
                        }
                        let from = match &t.from {
                            EditableTransitionSource::Any => TransitionSource::Any,
                            EditableTransitionSource::State(id) => {
                                TransitionSource::State(rank(id)?)
                            }
                            EditableTransitionSource::Alias(name) => TransitionSource::Alias(
                                m.aliases
                                    .iter()
                                    .position(|a| a.name == *name)
                                    .ok_or(InvalidGraph("unknown alias"))?,
                            ),
                        };
                        Ok(StateTransition {
                            from,
                            to: rank(&t.to)?,
                            conditions: t.conditions.clone(),
                            exit_time: t.exit_time,
                            crossfade: t.crossfade,
                        })
                    })
                    .collect::<Result<_, Error>>()?;
                AnimationNode::StateMachine(StateMachineNode {
                    initial: rank(&m.initial)?,
                    states,
                    aliases,
                    transitions,
                })
            }
        };
        *count += 1;
        Ok(node)
    }
}
