use std::sync::{
    Arc, Mutex, TryLockError,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use kira::{Frame, effect::Effect, info::Info};

use crate::backend::BLOCK_FRAMES;

use super::{BusEffectConfig, EffectControl};

/// Kira tracks have a fixed list of effects. This insert owns a replaceable chain, so applying a
/// mix preserves track and voice handles. Build, initialize, and reclaim effects on the caller.
pub(crate) struct EffectChainControl {
    exchange: Arc<Exchange>,
    pub(crate) controls: Vec<EffectControl>,
}

impl EffectChainControl {
    pub(crate) fn new(silent_when_empty: bool) -> (Box<dyn Effect>, Self) {
        let exchange = Arc::new(Exchange::default());
        let chain = EffectChain {
            exchange: exchange.clone(),
            effects: Vec::new(),
            sample_rate: 0,
            silent_when_empty,
        };
        let control = Self {
            exchange,
            controls: Vec::new(),
        };
        (Box::new(chain), control)
    }

    pub(crate) fn configure(&mut self, configs: &[BusEffectConfig]) {
        let (effects, controls) = configs.iter().copied().map(BusEffectConfig::build).unzip();
        self.replace(effects);
        self.controls = controls;
    }

    pub(crate) fn replace(&self, mut effects: Vec<Box<dyn Effect>>) {
        let sample_rate = self.exchange.sample_rate.load(Ordering::Acquire);
        for effect in &mut effects {
            effect.init(sample_rate, BLOCK_FRAMES);
        }
        let mut slot = self
            .exchange
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::swap(&mut slot.effects, &mut effects);
        slot.sample_rate = sample_rate;
        self.exchange.pending.store(true, Ordering::Release);
        // `slot` unlocks before the displaced (retired or superseded) effects are dropped.
    }
}

#[derive(Default)]
struct Exchange {
    pending: AtomicBool,
    sample_rate: AtomicU32,
    slot: Mutex<ChainSlot>,
}

#[derive(Default)]
struct ChainSlot {
    effects: Vec<Box<dyn Effect>>,
    sample_rate: u32,
}

struct EffectChain {
    exchange: Arc<Exchange>,
    effects: Vec<Box<dyn Effect>>,
    sample_rate: u32,
    silent_when_empty: bool,
}

impl EffectChain {
    fn take_pending(&mut self) {
        if !self.exchange.pending.load(Ordering::Acquire) {
            return;
        }
        let mut slot = match self.exchange.slot.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        std::mem::swap(&mut self.effects, &mut slot.effects);
        let prepared_rate = slot.sample_rate;
        self.exchange.pending.store(false, Ordering::Relaxed);
        drop(slot);

        // A device format change can race preparation. Kira's rate-change hook resizes the
        // built-in delay and reverb buffers in this case.
        if prepared_rate != self.sample_rate {
            for effect in &mut self.effects {
                effect.on_change_sample_rate(self.sample_rate);
            }
        }
    }
}

impl Effect for EffectChain {
    fn init(&mut self, sample_rate: u32, _: usize) {
        self.on_change_sample_rate(sample_rate);
    }

    fn on_change_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate;
        self.exchange
            .sample_rate
            .store(sample_rate, Ordering::Release);
        for effect in &mut self.effects {
            effect.on_change_sample_rate(sample_rate);
        }
    }

    fn on_start_processing(&mut self) {
        self.take_pending();
        for effect in &mut self.effects {
            effect.on_start_processing();
        }
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        if self.silent_when_empty && self.effects.is_empty() {
            input.fill(Frame::ZERO);
        }
        for effect in &mut self.effects {
            effect.process(input, dt, info);
        }
    }
}
