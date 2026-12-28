use crate::backend::BLOCK_FRAMES;
use kira::{Frame, effect::Effect, info::Info};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

/// Parents are allocated before children, so reverse insertion order is topological.
/// The active prefix only grows. All buffers and effects are built before Kira starts.
pub(crate) struct Node {
    pub effects: Vec<Box<dyn Effect>>,
    pub parent: Arc<AtomicUsize>,
    pub samples: [Frame; BLOCK_FRAMES],
}

#[derive(Default)]
pub(crate) struct Routing {
    pub budget: Option<crate::dsp::DspBudget>,
    pub graph: crate::mixer::routing::GraphRenderer,
    pub buses: Vec<Node>,
    pub active: Arc<AtomicUsize>,
    pub sends: Vec<Box<dyn Effect>>,
    pub master: Vec<Box<dyn Effect>>,
    pub meter: Option<Box<dyn Effect>>,
}

impl Routing {
    pub fn all_effects(&mut self) -> impl Iterator<Item = &mut Box<dyn Effect>> {
        self.prefix(self.buses.len())
    }

    pub fn effects(&mut self) -> impl Iterator<Item = &mut Box<dyn Effect>> {
        self.prefix(self.active.load(Ordering::Acquire))
    }

    fn prefix(&mut self, count: usize) -> impl Iterator<Item = &mut Box<dyn Effect>> {
        self.buses[..count]
            .iter_mut()
            .flat_map(|bus| bus.effects.iter_mut())
            .chain(&mut self.sends)
            .chain(&mut self.master)
            .chain(&mut self.meter)
    }

    pub fn process(&mut self, output: &mut [Frame], dt: f64, info: &Info) {
        if self.graph.dry_retired() {
            if self.graph.ready() {
                self.graph
                    .process(&mut self.buses, &mut self.sends, output, dt, info);
            } else {
                // A stale or released plan must never expose unprocessed audio.
                output.fill(Frame::ZERO);
                for bus in &mut self.buses {
                    bus.samples[..output.len()].fill(Frame::ZERO);
                }
            }
            return;
        }
        for index in (0..self.active.load(Ordering::Acquire)).rev() {
            let (previous, rest) = self.buses.split_at_mut(index);
            let node = &mut rest[0];
            let samples = &mut node.samples[..output.len()];
            for effect in &mut node.effects {
                effect.process(samples, dt, info);
            }
            let len = output.len();
            let target = previous
                .get_mut(node.parent.load(Ordering::Relaxed))
                .map_or(&mut *output, |parent| &mut parent.samples[..len]);
            for (out, sample) in target.iter_mut().zip(samples.iter()) {
                *out += *sample;
            }
            samples.fill(Frame::ZERO);
        }
        for send in &mut self.sends {
            let mut scratch = [Frame::ZERO; BLOCK_FRAMES];
            send.process(&mut scratch[..output.len()], dt, info);
            for (out, sample) in output.iter_mut().zip(scratch) {
                *out += sample;
            }
        }
        for effect in &mut self.master {
            effect.process(output, dt, info);
        }
    }
}
