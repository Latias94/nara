use super::{graph::*, plan::*};
use crate::{SendTapPoint, backend::BLOCK_FRAMES, handoff::AudioReceiver, realtime::routing::Node};
use kira::{Frame, effect::Effect, info::Info};
use std::sync::atomic::Ordering;

type Chains = Vec<Vec<Box<dyn Effect>>>;
pub(super) struct DryRouting {
    chains: Chains,
    #[cfg(test)]
    pub delay_receipt: std::sync::Arc<std::sync::atomic::AtomicBool>,
    returned: rtrb::Producer<Chains>,
    exchange: std::sync::Arc<std::sync::atomic::AtomicU32>,
}
pub(super) struct DryControl {
    pub exchange: std::sync::Arc<std::sync::atomic::AtomicU32>,
    retired: crate::sync_cell::SyncCell<rtrb::Consumer<Chains>>,
    #[cfg(test)]
    pub delay_receipt: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl DryControl {
    pub fn new() -> (Self, DryRouting) {
        #[cfg(test)]
        let delay_receipt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (returned, retired) = rtrb::RingBuffer::new(1);
        let exchange = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(RUNNING));
        (
            Self {
                #[cfg(test)]
                delay_receipt: delay_receipt.clone(),
                exchange: exchange.clone(),
                retired: crate::sync_cell::SyncCell::new(retired),
            },
            DryRouting {
                chains: Vec::with_capacity(super::MAX_AUDIO_BUSES + 1),
                #[cfg(test)]
                delay_receipt,
                returned,
                exchange,
            },
        )
    }
    pub fn reap(&mut self) {
        let _ = self.retired.get_mut().pop();
    }
}
#[derive(Default)]
pub(crate) struct GraphRenderer {
    pub(super) dry: Option<DryRouting>,
    pub(super) receiver: Option<AudioReceiver<ActiveGraph>>,
    active: Option<Box<ActiveGraph>>,
    previous: Option<Box<ActiveGraph>>,
}
impl GraphRenderer {
    pub(crate) fn begin(&mut self, buses: &mut [Node], master: &mut Vec<Box<dyn Effect>>) {
        let Some(rx) = &mut self.receiver else { return };
        if rx.can_retire()
            && self
                .previous
                .as_ref()
                .is_some_and(|p| p.format != p.budget.format())
        {
            rx.retire(self.previous.take().unwrap());
        }
        if rx.can_retire()
            && self
                .active
                .as_ref()
                .is_some_and(|p| p.format != p.budget.format())
        {
            rx.retire(self.active.take().unwrap());
        }
        if self.previous.is_none()
            && let Some(next) = rx.take_pending()
        {
            if next.format != next.budget.format() {
                rx.retire(next)
            } else {
                self.previous = self.active.replace(next);
                if self
                    .previous
                    .as_ref()
                    .is_some_and(|p| p.format != p.budget.format())
                {
                    rx.retire(self.previous.take().unwrap());
                }
            }
        }
        // The dry tree is a one-time bootstrap. Move its storage back as a unit,
        // keeping sample buffers and the output meter alive for the DAG.
        if let Some(dry) = &mut self.dry
            && dry.exchange.load(Ordering::Acquire) != RELEASED
            && (self.active.is_some()
                || dry
                    .exchange
                    .compare_exchange(RELEASE, RELEASING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok())
        {
            dry.chains.push(std::mem::take(master));
            for bus in buses {
                dry.chains.push(std::mem::take(&mut bus.effects));
            }
            assert!(dry.returned.push(std::mem::take(&mut dry.chains)).is_ok());
            #[cfg(test)]
            if dry.delay_receipt.load(Ordering::Acquire) {
                return;
            }
            dry.exchange.store(RELEASED, Ordering::Release);
        }
        for plan in self.previous.iter_mut().chain(&mut self.active) {
            for n in &mut plan.nodes {
                n.inserts.on_start_processing();
                n.fader.on_start_processing();
            }
            let mut changed = false;
            plan.updates.update(
                &mut plan.targets,
                |_| {
                    changed = true;
                    true
                },
                |_| true,
            );
            if changed {
                plan.ramp = (plan.format.sample_rate() / 100).max(1) as usize;
            }
        }
        if self.previous.is_none()
            && rx.can_retire()
            && let Some(active) = &self.active
            && active.format == active.budget.format()
            && active
                .exchange
                .compare_exchange(RELEASE, RELEASING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            rx.retire(self.active.take().unwrap());
        }
    }
    pub(crate) fn dry_retired(&self) -> bool {
        self.dry
            .as_ref()
            .is_some_and(|dry| dry.exchange.load(Ordering::Acquire) == RELEASED)
    }
    pub(crate) fn ready(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|p| p.format == p.budget.format())
    }
    pub(crate) fn process(
        &mut self,
        buses: &mut [Node],
        sends: &mut [Box<dyn Effect>],
        out: &mut [Frame],
        dt: f64,
        info: &Info,
    ) {
        let plan = self.active.as_mut().unwrap();
        let len = out.len();
        let mut old = [Frame::ZERO; BLOCK_FRAMES];
        if let Some(previous) = &mut self.previous {
            old[..len].copy_from_slice(out);
            previous.render(buses, &mut [], &mut old[..len], dt, info, false);
        }
        plan.render(buses, sends, out, dt, info, true);
        if plan.fade_in > 0 {
            let duration = (plan.format.sample_rate() / 200).max(1) as f32;
            for sample in out.iter_mut().take(plan.fade_in) {
                *sample *= 1. - plan.fade_in as f32 / duration;
                plan.fade_in -= 1;
            }
        }
        plan.budget.record_frames(len);
        for bus in buses {
            bus.samples[..len].fill(Frame::ZERO);
        }
        if let Some(previous) = &self.previous {
            // Prime the longer path, then align both taps for the crossfade. Morph
            // the shorter path into/out of the alignment delay outside the overlap.
            let delta = previous.latency.abs_diff(plan.latency);
            let fade = (plan.format.sample_rate() as usize / 50).max(1);
            let warm = previous.latency.max(plan.latency);
            let blend = |a: Frame, b: Frame, t: usize| {
                let x = t.min(fade) as f32 / fade as f32;
                a * (1. - x) + b * x
            };
            for (y, x) in out.iter_mut().zip(old) {
                let t = plan.elapsed;
                plan.elapsed += 1;
                let delay_old = previous.latency < plan.latency;
                let delayed = if delta == 0 {
                    x
                } else {
                    std::mem::replace(&mut plan.align[t % delta], if delay_old { x } else { *y })
                };
                let a = if delay_old {
                    blend(x, delayed, t.saturating_sub(delta))
                } else {
                    x
                };
                let start = warm + if delay_old { fade } else { 0 };
                let b = if !delay_old && delta != 0 {
                    blend(delayed, *y, t.saturating_sub(start + fade))
                } else {
                    *y
                };
                *y = blend(a, b, t.saturating_sub(start));
            }
            if plan.elapsed >= warm + fade * 2 {
                self.receiver
                    .as_mut()
                    .unwrap()
                    .retire(self.previous.take().unwrap());
            }
        }
    }
}
// All returns, including stale and superseded handoffs, are destroyed on
// control by reap_dsp before sync_graph polls a pending transaction.
impl Drop for ActiveGraph {
    fn drop(&mut self) {
        self.exchange.store(RELEASED, Ordering::Release);
    }
}
impl ActiveGraph {
    fn render(
        &mut self,
        buses: &[Node],
        sends: &mut [Box<dyn Effect>],
        out: &mut [Frame],
        dt: f64,
        info: &Info,
        current: bool,
    ) {
        if out.is_empty() {
            return;
        }
        let len = out.len();
        for &i in &self.order {
            let master = i == *self.order.last().unwrap();
            let mut samples = [Frame::ZERO; BLOCK_FRAMES];
            let buf = &mut samples[..len];
            let node = &mut self.nodes[i];
            if master {
                buf.copy_from_slice(out);
            } else if let Some(slot) = node.slot
                && node.binding.load(Ordering::Acquire)
            {
                buf.copy_from_slice(&buses[slot].samples[..len]);
            }
            for frame in &mut *buf {
                *frame = node.direct.push(*frame);
            }
            let mut duck = [1f32; BLOCK_FRAMES];
            // Only predecessor buffers are read. Split the dense arena once per node.
            let (before, rest) = self.nodes.split_at_mut(i);
            let (node, after) = rest.split_first_mut().unwrap();
            let get = |id: usize| {
                if id < i {
                    &before[id]
                } else {
                    &after[id - i - 1]
                }
            };
            for edge in &mut node.incoming {
                let src = get(edge.from);
                let mut detector = 0.0_f32;
                let pre = edge.kind == GraphEdgeKind::Send(SendTapPoint::PreFader);
                let target = self
                    .targets
                    .as_ref()
                    .map_or(edge.current, |p| p.0[edge.index]);
                for j in 0..len {
                    let p = &mut edge.current;
                    if j < self.ramp {
                        let k = 1. / (self.ramp - j) as f32;
                        p.level += (target.level - p.level) * k;
                        p.threshold += (target.threshold - p.threshold) * k;
                        p.attack += (target.attack - p.attack) * k;
                        p.release += (target.release - p.release) * k;
                    }
                    let mut sample = if pre { src.pre[j] } else { src.post[j] };
                    for &parent in &edge.ancestors {
                        sample *= get(parent).fader.gains[j];
                    }
                    let sample = edge.delay.push(sample);
                    if edge.kind == GraphEdgeKind::Sidechain {
                        let level = sample.left.abs().max(sample.right.abs());
                        detector = detector.max(level);
                        let above = level > p.threshold;
                        let (gain, c) = if above {
                            (p.level, p.attack)
                        } else {
                            (1., p.release)
                        };
                        edge.envelope = if edge.linear {
                            edge.envelope + (gain - edge.envelope).clamp(-c, c)
                        } else {
                            gain + c * (edge.envelope - gain)
                        };
                        duck[j] = duck[j].min(edge.envelope);
                    } else {
                        buf[j] += sample * p.level;
                    }
                }
                if let Some(readout) = &edge.detector {
                    // Publish this edge's peak and final envelope as one coherent pair.
                    readout.store(
                        (u64::from(detector.to_bits()) << 32) | u64::from(edge.envelope.to_bits()),
                        Ordering::Release,
                    );
                }
            }
            if master {
                for send in &mut *sends {
                    let mut wet = [Frame::ZERO; BLOCK_FRAMES];
                    send.process(&mut wet[..len], dt, info);
                    for (y, x) in buf.iter_mut().zip(wet) {
                        *y += x;
                    }
                }
            }
            node.inserts.process(buf, dt, info);
            for (y, g) in buf.iter_mut().zip(duck) {
                *y *= g;
            }
            node.reduction
                .store(duck[len - 1].to_bits(), Ordering::Relaxed);
            node.pre[..len].copy_from_slice(buf);
            node.fader.apply(buf, dt, info, &duck, current);
            if let Some(meter) = &mut node.meter {
                meter.process(buf, dt, info);
            }
            node.post[..len].copy_from_slice(buf);
            if master {
                out.copy_from_slice(buf);
            }
        }
        self.ramp = self.ramp.saturating_sub(len);
    }
}
