use super::*;

impl AudioMixer {
    /// Read device health without touching the renderer or blocking the audio callback.
    #[must_use]
    pub fn backend_diagnostics(&self) -> crate::AudioBackendDiagnostics {
        let budget = self.master.effects.budget();
        self.backend
            .diagnostics(budget.format().sample_rate(), budget.rendered_frames())
    }
    /// Returns the device diagnostic when startup fell back to silent playback.
    #[must_use]
    pub fn device_error(&self) -> Option<&str> {
        self.device_error
            .as_deref()
            .or_else(|| self.backend.device_error())
    }
    pub(crate) fn graph_latency_frames(&self) -> u64 {
        self.graph.as_ref().map_or(0, |g| g.latency_frames as u64)
    }
    pub fn master_meter(&self) -> crate::MasterMeterSnapshot {
        self.render_control().map(|r| r.meter()).unwrap_or_default()
    }
    #[must_use]
    pub fn meter_snapshot(&self) -> BTreeMap<AudioBusId, AudioBusMeter> {
        std::iter::once((AudioBusId::MASTER, self.master.meter.read()))
            .chain(
                self.buses
                    .iter()
                    .map(|(id, bus)| (id.clone(), bus.mix.meter.read())),
            )
            .chain(
                self.graph
                    .iter()
                    .flat_map(|g| g.auxes.iter().map(|(id, m)| (id.clone(), m.meter.read()))),
            )
            .collect()
    }
}

#[derive(Clone, Default)]
pub(super) struct PeakMeter(Arc<AtomicU64>);

impl PeakMeter {
    fn read(&self) -> AudioBusMeter {
        let peaks = self.0.load(Ordering::Relaxed);
        AudioBusMeter {
            peak_left: f32::from_bits(peaks as u32),
            peak_right: f32::from_bits((peaks >> 32) as u32),
        }
    }
}

impl Effect for PeakMeter {
    fn process(&mut self, frames: &mut [Frame], _: f64, _: &Info) {
        let (left, right) = frames
            .iter()
            .fold((0.0_f32, 0.0_f32), |(left, right), frame| {
                (left.max(frame.left.abs()), right.max(frame.right.abs()))
            });
        self.0.store(
            u64::from(left.to_bits()) | (u64::from(right.to_bits()) << 32),
            Ordering::Relaxed,
        );
    }
}
