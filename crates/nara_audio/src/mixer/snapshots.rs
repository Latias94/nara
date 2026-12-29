use super::*;
use crate::{AudioGraphError, AudioMixAsset, AudioMixSnapshot};
#[derive(Clone, Copy, Debug)]
pub struct SnapshotLayer<'a> {
    pub name: &'a str,
    pub priority: i32,
    pub weight: f32,
}
fn gain(a: f32, b: f32, w: f32) -> f32 {
    if w == 1. {
        return b;
    }
    if w == 0. {
        return a;
    }
    if a == 0. || b == 0. {
        return a + (b - a) * w;
    }
    (a.ln() + (b.ln() - a.ln()) * w)
        .exp()
        .clamp(a.min(b), a.max(b))
}
fn wet(config: BusEffectConfig) -> f32 {
    use BusEffectConfig::*;
    match config {
        Filter { mix, .. }
        | Compressor { mix, .. }
        | Delay { mix, .. }
        | Distortion { mix, .. }
        | Reverb { mix, .. } => mix,
        LookaheadLimiter(s) => f32::from(s.enabled),
        EqBand { .. } => 1.,
    }
}
impl AudioMixer {
    /// Compose sparse layers in ascending priority. Equal priorities retain input
    /// order. The renderer starts interrupted ramps at the audible value.
    pub fn blend_snapshots(
        &mut self,
        asset: &AudioMixAsset,
        layers: &[SnapshotLayer<'_>],
        duration: Duration,
    ) -> Result<(), AudioError> {
        crate::mix_asset::check_count("snapshot layers", layers.len(), 4)?;
        let mut indices = [0, 1, 2, 3];
        let order = &mut indices[..layers.len()];
        order.sort_unstable_by_key(|&i| (layers[i].priority, i));
        let mut result = AudioMixSnapshot::default();
        for &i in order.iter() {
            let layer = layers[i];
            let w = layer.weight;
            crate::dsp::finite_range("snapshot weight", w, 0.0..=1.0)?;
            let s = asset
                .snapshot(layer.name)
                .ok_or_else(|| AudioError::UnknownSnapshot(layer.name.into()))?;
            self.check_snapshot_targets(asset, s)?;
            if w == 0. {
                continue;
            }
            if w >= 0.5 && s.master_limiter_enabled.is_some() {
                result.master_limiter_enabled = s.master_limiter_enabled;
            }
            for (name, b) in &s.buses {
                let target = result.buses.entry(name.clone()).or_default();
                // Compose from the authored baseline so repeating a layer does
                // not compound the previous target. Ramps start at live values.
                let (base, effects) = asset.source().node_defaults(name);
                if b.volume.is_some() || b.muted.is_some() {
                    let from = target.volume.unwrap_or(base);
                    let to = if b.muted == Some(true) {
                        0.
                    } else {
                        b.volume.unwrap_or(base)
                    };
                    let value = gain(from, to, w);
                    target.volume = Some(value);
                    target.muted = Some(value == 0.);
                }
                for (&i, e) in &b.effects {
                    let cfg = effects[i as usize];
                    let t = target.effects.entry(i).or_default();
                    if let Some(hz) = e.cutoff_hz {
                        let BusEffectConfig::Filter { cutoff_hz, .. } = cfg else {
                            return Err(AudioGraphError::InvalidParameter("cutoff").into());
                        };
                        t.cutoff_hz = Some(gain(t.cutoff_hz.unwrap_or(cutoff_hz), hz, w));
                    }
                    if e.mix.is_some() || e.bypassed.is_some() {
                        let a = t.mix.unwrap_or(wet(cfg));
                        let b = if e.bypassed == Some(true) {
                            0.
                        } else {
                            e.mix.unwrap_or(wet(cfg))
                        };
                        t.mix = Some(a + (b - a) * w);
                        t.bypassed = Some(false);
                    }
                }
                for (send, &level) in &b.send_levels {
                    let base = asset
                        .source()
                        .buses
                        .iter()
                        .find(|b| b.name == *name)
                        .and_then(|b| b.send_levels.get(send))
                        .copied()
                        .unwrap_or_default();
                    let v = target.send_levels.entry(send.clone()).or_insert(base);
                    *v = gain(*v, level, w);
                }
            }
        }
        self.apply_snapshot(asset, &result, duration)
    }
}
