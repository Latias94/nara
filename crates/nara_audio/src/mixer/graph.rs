use crate::{AudioMixSource, BusEffectConfig, SendTapPoint};
pub type AudioGraphError = crate::AudioMixError;
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum GraphEdgeKind {
    Dry,
    Return,
    Send(SendTapPoint),
    Sidechain,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GraphEdgeDescription {
    pub source: String,
    pub target: String,
    pub kind: GraphEdgeKind,
}
#[derive(Clone, Debug)]
pub(super) struct Edge {
    pub from: usize,
    pub to: usize,
    pub kind: GraphEdgeKind,
    pub index: usize,
}
#[derive(Clone, Debug)]
pub struct AudioMixGraph {
    pub(super) source: AudioMixSource,
    pub(super) names: Vec<String>,
    pub(super) order: Vec<usize>,
    pub(super) edges: Vec<Edge>,
}
impl AudioMixGraph {
    pub fn source(&self) -> &AudioMixSource {
        &self.source
    }
    pub(crate) fn into_source(self) -> AudioMixSource {
        self.source
    }
    pub fn execution_order(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(|&i| self.names[i].as_str())
    }
    pub(super) fn effects(&self, name: &str) -> &[BusEffectConfig] {
        self.source.node_defaults(name).1
    }
}
impl AudioMixSource {
    pub(super) fn node_defaults(&self, name: &str) -> (f32, &[BusEffectConfig]) {
        if name == "master" {
            return (self.master.volume, &self.master.effects);
        }
        if let Some(bus) = self.buses.iter().find(|b| b.name == name) {
            return (bus.volume, &bus.effects);
        }
        if let Some(aux) = self.auxes.iter().find(|a| a.name == name) {
            return (aux.volume, &aux.effects);
        }
        (1., &[])
    }
}
