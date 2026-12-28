use super::{graph::*, plan::*};
use crate::{SendTapPoint, backend::BLOCK_FRAMES, handoff::AudioReceiver, realtime::routing::Node};
use kira::{Frame, effect::Effect, info::Info};
use std::sync::atomic::Ordering;

#[derive(Default)]
pub(crate) struct GraphRenderer {
    pub(super) receiver: Option<AudioReceiver<ActiveGraph>>,
    active: Option<Box<ActiveGraph>>,
    previous: Option<Box<ActiveGraph>>,
    mute_remaining: usize,
}
impl GraphRenderer {
    pub(crate) fn begin(&mut self) {
        let Some(rx) = &mut self.receiver else { return };
        if self
            .previous
            .as_ref()
            .is_some_and(|p| p.format != p.budget.format())
        {
            rx.retire(self.previous.take().unwrap());
        }
        if self.previous.is_none()
            && let Some(next) = rx.take_pending()
        {
            if next.format != next.budget.format() {
                rx.retire(next)
            } else {
                self.mute_remaining = 0;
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
        for plan in self.previous.iter_mut().chain(&mut self.active) {
            for n in &mut plan.nodes {
                for effect in &mut n.effects {
                    effect.on_start_processing();
                }
                if let Some(tap) = &mut n.tap {
                    tap.read_commands();
                }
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
            let active = self.active.take().unwrap();
            let ack = active.exchange.clone();
            self.mute_remaining = (active.format.sample_rate() / 50) as usize;
            rx.retire(active);
            ack.store(RELEASED, Ordering::Release);
        }
    }
    pub(crate) fn mute_swap(&mut self, out: &mut [Frame]) {
        let count = out.len().min(self.mute_remaining);
        out[..count].fill(Frame::ZERO);
        self.mute_remaining -= count;
    }
    pub(crate) fn count(&self) -> usize {
        self.active
            .as_ref()
            .filter(|p| p.format == p.budget.format())
            .map_or(0, |p| p.count)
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
        for bus in &mut buses[..plan.count] {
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
        let len = out.len();
        for &i in &self.order {
            let master = i == *self.order.last().unwrap();
            let mut samples = [Frame::ZERO; BLOCK_FRAMES];
            let buf = &mut samples[..len];
            let node = &mut self.nodes[i];
            if master {
                buf.copy_from_slice(out);
            } else if let Some(slot) = node.slot {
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
                        sample *= f32::from_bits(get(parent).gains[j].load(Ordering::Relaxed));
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
            node.effects[0].process(buf, dt, info);
            for (y, g) in buf.iter_mut().zip(duck) {
                *y *= g;
            }
            node.reduction
                .store(duck[len - 1].to_bits(), Ordering::Relaxed);
            node.pre[..len].copy_from_slice(buf);
            for effect in &mut node.effects[1..] {
                effect.process(buf, dt, info);
            }
            // Descendant post-path sends and spatial taps also inherit this
            // node's duck envelope. The fader has already applied its own gain.
            for (gain, reduction) in node.gains.iter().zip(duck).take(len) {
                if reduction != 1. {
                    let local = f32::from_bits(gain.load(Ordering::Relaxed));
                    gain.store((local * reduction).to_bits(), Ordering::Relaxed);
                }
            }
            node.post[..len].copy_from_slice(buf);
            if current && let Some(tap) = &mut node.tap {
                for (j, &x) in buf.iter().enumerate() {
                    let gain = f32::from_bits(node.gains[j].load(Ordering::Relaxed));
                    tap.write(j, gain, x);
                }
                tap.publish(dt * len as f64, info);
            }
            if master {
                out.copy_from_slice(buf);
            }
        }
        self.ramp = self.ramp.saturating_sub(len);
    }
}
