use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use kira::{Frame, effect::Effect, info::Info};

use crate::{
    backend::BLOCK_FRAMES,
    handoff::{AudioReceiver, AudioSender, handoff},
    mixer::tween,
};

use super::{
    BusEffectConfig, DspBudget, DspFormat, EffectControl, budget::DspReservation,
    effects::EffectState, sanitize_frame,
};

const EFFECT_UPDATE_FADE: Duration = Duration::from_millis(10);
// Covers each effect, its handles and command buffers, and per-effect chain storage.
const EFFECT_OVERHEAD_BYTES: usize = 4096;

pub(crate) fn chain_memory_bytes(
    configs: impl IntoIterator<Item = BusEffectConfig>,
    format: DspFormat,
) -> usize {
    configs.into_iter().fold(0_usize, |bytes, config| {
        bytes
            .saturating_add(EFFECT_OVERHEAD_BYTES)
            .saturating_add(config.buffer_bytes(format.sample_rate()))
    })
}

#[derive(Clone)]
pub(crate) enum ChainKind {
    Master,
    Bus,
    Send(Arc<AtomicU64>),
}

impl ChainKind {
    fn revision(&self) -> u64 {
        match self {
            Self::Send(revision) => revision.load(Ordering::Acquire),
            _ => 0,
        }
    }
}

/// Kira tracks have a fixed effect list. Prepared chains move through that list's one insert
/// and displaced chains return to the control thread for destruction.
pub(crate) struct EffectChainControl {
    sender: AudioSender<PreparedChain>,
    kind: ChainKind,
    budget: DspBudget,
    prepared: Option<DspFormat>,
    pub(crate) controls: Vec<EffectControl>,
}

impl EffectChainControl {
    pub(crate) fn new(kind: ChainKind, budget: &DspBudget) -> (Box<dyn Effect>, Self) {
        let (sender, receiver) = handoff();
        let chain = EffectChain {
            receiver,
            active: None,
            budget: budget.clone(),
            kind: kind.clone(),
        };
        let control = Self {
            sender,
            kind,
            budget: budget.clone(),
            prepared: None,
            controls: Vec::new(),
        };
        (Box::new(chain), control)
    }

    pub(crate) fn budget(&self) -> &DspBudget {
        &self.budget
    }

    fn same_topology(&self, configs: &[BusEffectConfig], format: DspFormat) -> bool {
        !self.is_stale(format)
            && self.controls.len() == configs.len()
            && self
                .controls
                .iter()
                .zip(configs)
                .all(|(control, config)| control.config().same_kind(*config))
    }

    pub(crate) fn replacement_bytes(
        &self,
        configs: &[BusEffectConfig],
        format: DspFormat,
    ) -> usize {
        if self.same_topology(configs, format) {
            0
        } else {
            chain_memory_bytes(configs.iter().copied(), format)
        }
    }

    pub(crate) fn configure(
        &mut self,
        configs: &[BusEffectConfig],
        format: DspFormat,
        input: impl FnOnce() -> Option<Box<dyn Effect>>,
    ) {
        if self.same_topology(configs, format) {
            for (control, &config) in self.controls.iter_mut().zip(configs) {
                control.configure(config, tween(EFFECT_UPDATE_FADE));
            }
        } else {
            let states = configs.iter().copied().map(EffectState::from);
            self.prepare(states, format, input());
        }
    }

    fn is_stale(&self, format: DspFormat) -> bool {
        self.prepared.is_some_and(|prepared| prepared != format)
    }

    pub(crate) fn reprepare_bytes(&self, format: DspFormat) -> usize {
        if self.is_stale(format) {
            chain_memory_bytes(self.controls.iter().map(EffectControl::config), format)
        } else {
            0
        }
    }

    pub(crate) fn reprepare(
        &mut self,
        format: DspFormat,
        input: impl FnOnce() -> Option<Box<dyn Effect>>,
    ) {
        if self.is_stale(format) {
            let states: Vec<_> = self.controls.iter().map(|control| control.state).collect();
            self.prepare(states.into_iter(), format, input());
        }
    }

    pub(crate) fn reap(&mut self) {
        self.sender.reap();
    }

    pub(crate) fn discard_stale_pending(&mut self, format: DspFormat) {
        if self.is_stale(format) {
            // The format revision is monotonic, so a stale pending chain cannot become valid.
            self.sender.discard_pending();
        }
    }

    fn prepare(
        &mut self,
        states: impl Iterator<Item = EffectState> + Clone,
        format: DspFormat,
        input: Option<Box<dyn Effect>>,
    ) {
        let memory = self.budget.reserve(chain_memory_bytes(
            states.clone().map(|state| state.config),
            format,
        ));
        let (effects, controls): (Vec<_>, Vec<_>) = states
            .map(|state| {
                let (mut effect, control) = state.build(format.sample_rate());
                // Kira's shortest reverb line needs at least one sample. Every supported output
                // device is already above this minimum.
                let rate = if matches!(state.config, BusEffectConfig::Reverb { .. }) {
                    format.sample_rate().max(200)
                } else {
                    format.sample_rate()
                };
                effect.init(rate, BLOCK_FRAMES);
                (effect, control)
            })
            .unzip();
        self.sender.publish(Box::new(PreparedChain {
            format,
            revision: self.kind.revision(),
            input,
            effects,
            _memory: memory,
        }));
        self.prepared = Some(format);
        self.controls = controls;
    }
}

struct PreparedChain {
    format: DspFormat,
    revision: u64,
    input: Option<Box<dyn Effect>>,
    effects: Vec<Box<dyn Effect>>,
    _memory: DspReservation,
}

impl PreparedChain {
    fn matches(&self, format: DspFormat, revision: u64) -> bool {
        self.format == format && self.revision == revision
    }
}

struct EffectChain {
    receiver: AudioReceiver<PreparedChain>,
    active: Option<Box<PreparedChain>>,
    budget: DspBudget,
    kind: ChainKind,
}

impl Effect for EffectChain {
    fn init(&mut self, sample_rate: u32, _: usize) {
        self.on_change_sample_rate(sample_rate);
    }

    fn on_change_sample_rate(&mut self, sample_rate: u32) {
        if matches!(&self.kind, ChainKind::Master) {
            self.budget.publish_sample_rate(sample_rate);
        }
    }

    fn on_start_processing(&mut self) {
        let format = self.budget.format();
        let revision = self.kind.revision();
        let matches = |chain: &PreparedChain| chain.matches(format, revision);
        self.receiver.update(&mut self.active, matches, matches);
        if let Some(active) = self.active.as_deref_mut().filter(|chain| matches(chain)) {
            for effect in &mut active.effects {
                effect.on_start_processing();
            }
        }
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        if matches!(self.kind, ChainKind::Master) {
            self.budget.record_frames(input.len());
        }
        let format = self.budget.format();
        let revision = self.kind.revision();
        let active = self
            .active
            .as_deref_mut()
            .filter(|chain| chain.matches(format, revision));
        for frame in &mut *input {
            *frame = sanitize_frame(*frame);
        }
        if let Some(chain) = active {
            if let Some(source) = &mut chain.input {
                source.process(input, dt, info);
                for frame in &mut *input {
                    *frame = sanitize_frame(*frame);
                }
            }
            for effect in &mut chain.effects {
                effect.process(input, dt, info);
                for frame in &mut *input {
                    *frame = sanitize_frame(*frame);
                }
            }
        } else if matches!(&self.kind, ChainKind::Send(_)) {
            input.fill(Frame::ZERO);
        }
    }
}
