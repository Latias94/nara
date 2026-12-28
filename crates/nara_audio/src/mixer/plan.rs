use super::{graph::*, *};
use crate::{MAX_MIXER_DSP_MEMORY_BYTES, SendTapPoint, dsp::DspReservation};
use std::sync::atomic::{AtomicU32, AtomicU64};

pub(super) const MAX_LATENCY: usize = 8192;
pub(super) type Block = [Frame; BLOCK_FRAMES];
#[derive(Debug)]
pub struct RenderPlan {
    pub sample_rate: u32,
    pub latency_frames: usize,
    pub dsp_bytes: usize,
    pub(super) inputs: Vec<usize>,
    pub(super) outputs: Vec<usize>,
    pub(super) scratch: usize,
}
impl AudioMixGraph {
    /// Account for direct voices as well as converging edges. The output safety
    /// limiter has its own telemetry and lies downstream of this graph.
    pub fn prepare(&self, sample_rate: u32) -> Result<RenderPlan, AudioGraphError> {
        if sample_rate == 0 {
            return Err(AudioGraphError::InvalidParameter("sample rate"));
        }
        let mut inputs = vec![0; self.names.len()];
        let mut outputs = inputs.clone();
        let mut inserts = 0usize;
        let format = DspFormat::at_rate(sample_rate);
        for &i in &self.order {
            let effects = self.effects(&self.names[i]);
            inserts = inserts.saturating_add(chain_memory_bytes(effects.iter().copied(), format));
            let latency = effects
                .iter()
                .map(|e| match e {
                    BusEffectConfig::LookaheadLimiter(l) => {
                        ((f64::from(l.lookahead_ms) * f64::from(sample_rate) / 1000.).round()
                            as usize)
                            .clamp(1, 3840)
                    }
                    _ => 0,
                })
                .sum::<usize>();
            for e in self.edges.iter().filter(|e| e.to == i) {
                let frames: usize = outputs[e.from];
                inputs[i] = inputs[i].max(if e.kind == GraphEdgeKind::Sidechain {
                    frames.saturating_sub(latency)
                } else {
                    frames
                });
            }
            outputs[i] = inputs[i] + latency;
            if outputs[i] > MAX_LATENCY {
                return Err(AudioGraphError::LatencyExceeded {
                    frames: outputs[i],
                    limit: MAX_LATENCY,
                });
            }
        }
        let frames = inputs.iter().sum::<usize>()
            + self
                .edges
                .iter()
                .map(|e| {
                    if e.kind == GraphEdgeKind::Sidechain {
                        outputs[e.to] - outputs[e.from]
                    } else {
                        inputs[e.to] - outputs[e.from]
                    }
                })
                .sum::<usize>();
        let scratch = self.names.len() * (size_of::<PlanNode>() + BLOCK_FRAMES * 4 + 2048)
            + self.edges.len() * size_of::<Route>()
            + self.source.sidechains.len() * size_of::<AtomicU64>()
            + (frames + MAX_LATENCY) * size_of::<Frame>();
        let dsp_bytes = inserts.saturating_add(scratch);
        if dsp_bytes > MAX_MIXER_DSP_MEMORY_BYTES {
            return Err(AudioGraphError::DspBudgetExceeded {
                required: dsp_bytes,
                available: MAX_MIXER_DSP_MEMORY_BYTES,
            });
        }
        Ok(RenderPlan {
            sample_rate,
            latency_frames: outputs[*self.order.last().unwrap()],
            inputs,
            outputs,
            dsp_bytes,
            scratch,
        })
    }
    pub(super) fn matches_layout(&self, next: &Self) -> bool {
        self.names == next.names
            && self.source.sidechains.len() == next.source.sidechains.len()
            && self.edges.len() == next.edges.len()
            && self.edges.iter().zip(&next.edges).all(|(a, b)| {
                (a.from, a.to, a.kind) == (b.from, b.to, b.kind)
                    && (a.kind != GraphEdgeKind::Sidechain
                        || (a.index < self.source.sidechains.len())
                            == (b.index < next.source.sidechains.len()))
            })
            && self.names.iter().all(|n| {
                let a = self.effects(n);
                let b = next.effects(n);
                a.len() == b.len()
                    && a.iter().zip(b).all(|(&a, &b)| {
                        a.same_layout(b)
                            && match (a, b) {
                                (
                                    BusEffectConfig::LookaheadLimiter(a),
                                    BusEffectConfig::LookaheadLimiter(b),
                                ) => a.lookahead_ms == b.lookahead_ms,
                                _ => true,
                            }
                    })
            })
    }
}

pub(super) struct Delay {
    samples: Vec<Frame>,
    cursor: usize,
}
impl Delay {
    pub(super) fn new(len: usize) -> Self {
        Self {
            samples: vec![Frame::ZERO; len],
            cursor: 0,
        }
    }
    pub(super) fn push(&mut self, x: Frame) -> Frame {
        if self.samples.is_empty() {
            return x;
        }
        let y = std::mem::replace(&mut self.samples[self.cursor], x);
        self.cursor = (self.cursor + 1) % self.samples.len();
        y
    }
}
#[derive(Clone, Copy)]
pub(super) struct Parameters {
    pub level: f32,
    pub threshold: f32,
    pub attack: f32,
    pub release: f32,
}
impl AudioMixGraph {
    pub(super) fn parameters(&self, rate: u32) -> Vec<Parameters> {
        let coeff = |ms: f32| {
            if ms == 0. {
                0.
            } else {
                (-1000. / (rate as f32 * ms)).exp()
            }
        };
        self.edges
            .iter()
            .map(|e| {
                let mut p = Parameters {
                    level: 1.,
                    threshold: 0.,
                    attack: 0.,
                    release: 0.,
                };
                match e.kind {
                    GraphEdgeKind::Send(_) => p.level = self.source.sends[e.index].gain,
                    GraphEdgeKind::Sidechain => {
                        let (threshold, level, attack, release) =
                            if let Some(sc) = self.source.sidechains.get(e.index) {
                                (
                                    10f32.powf(sc.threshold_db / 20.),
                                    10f32.powf(-sc.reduction_db / 20.),
                                    sc.attack_ms,
                                    sc.release_ms,
                                )
                            } else {
                                let d = self.source.buses[e.index - self.source.sidechains.len()]
                                    .ducking
                                    .as_ref()
                                    .unwrap();
                                (d.threshold, d.duck_gain, d.attack_ms, d.release_ms)
                            };
                        let response = |ms| {
                            if e.index < self.source.sidechains.len() {
                                coeff(ms)
                            } else {
                                (1. - level) / (rate as f32 * ms * 0.001).max(1.)
                            }
                        };
                        p = Parameters {
                            threshold,
                            level,
                            attack: response(attack),
                            release: response(release),
                        };
                    }
                    _ => {}
                }
                p
            })
            .collect()
    }
}
pub(super) struct Route {
    pub detector: Option<Arc<AtomicU64>>,
    pub from: usize,
    pub kind: GraphEdgeKind,
    pub index: usize,
    pub delay: Delay,
    pub current: Parameters,
    pub envelope: f32,
    pub linear: bool,
    pub ancestors: Vec<usize>,
}
pub(super) struct PlanNode {
    pub effects: Vec<Box<dyn Effect>>,
    pub slot: Option<usize>,
    pub tap: Option<SendTap>,
    pub gains: Arc<[AtomicU32; BLOCK_FRAMES]>,
    pub direct: Delay,
    pub incoming: Vec<Route>,
    pub pre: Block,
    pub post: Block,
    pub reduction: Arc<AtomicU32>,
}
pub(super) struct RouteUpdate(pub Vec<Parameters>);
// One handshake per prepared generation. Only the control thread requests
// release and only the audio thread may acknowledge the transfer.
pub(super) const RUNNING: u32 = 0;
pub(super) const RELEASE: u32 = 1;
pub(super) const RELEASING: u32 = 2;
pub(super) const RELEASED: u32 = 3;
pub(super) struct ActiveGraph {
    pub exchange: Arc<AtomicU32>,
    pub fade_in: usize,
    pub format: DspFormat,
    pub budget: DspBudget,
    pub nodes: Vec<PlanNode>,
    pub order: Vec<usize>,
    pub count: usize,
    pub updates: crate::handoff::AudioReceiver<RouteUpdate>,
    pub targets: Option<Box<RouteUpdate>>,
    pub ramp: usize,
    pub latency: usize,
    pub align: Vec<Frame>,
    pub elapsed: usize,
    pub _memory: DspReservation,
}
pub(super) struct GraphControls {
    pub detectors: Vec<Arc<AtomicU64>>,
    pub latency_frames: usize,
    pub exchange: Arc<AtomicU32>,
    pub bytes: usize,
    pub graph: AudioMixGraph,
    pub format: DspFormat,
    pub updates: crate::handoff::AudioSender<RouteUpdate>,
    pub reductions: BTreeMap<String, Arc<AtomicU32>>,
    pub auxes: BTreeMap<AudioBusId, BusMix>,
    pub generation: u64,
}
impl RenderPlan {
    pub(super) fn routes(
        &self,
        graph: &AudioMixGraph,
        i: usize,
        params: &[Parameters],
        detectors: &[Arc<AtomicU64>],
    ) -> Vec<Route> {
        graph
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.to == i)
            .map(|(index, e)| {
                let mut ancestors = vec![];
                if e.kind == GraphEdgeKind::Send(SendTapPoint::PostPathGain) {
                    let mut j = e.from;
                    while let Some(parent) = graph
                        .edges
                        .iter()
                        .find(|a| a.from == j && a.kind == GraphEdgeKind::Dry)
                    {
                        j = parent.to;
                        if graph.names[j] != "master" {
                            ancestors.push(j);
                        }
                    }
                }
                let at = if e.kind == GraphEdgeKind::Sidechain {
                    self.outputs[i]
                } else {
                    self.inputs[i]
                };
                Route {
                    detector: if e.kind == GraphEdgeKind::Sidechain {
                        detectors.get(e.index).cloned()
                    } else {
                        None
                    },
                    from: e.from,
                    kind: e.kind,
                    index,
                    delay: Delay::new(at - self.outputs[e.from]),
                    current: params[index],
                    linear: e.kind == GraphEdgeKind::Sidechain
                        && e.index >= graph.source.sidechains.len(),
                    envelope: 1.,
                    ancestors,
                }
            })
            .collect()
    }
}
