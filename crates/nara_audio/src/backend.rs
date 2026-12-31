#[cfg(any(
    test,
    all(feature = "device", target_arch = "wasm32", target_os = "unknown")
))]
use std::sync::{Arc, OnceLock};
use std::{convert::Infallible, sync::Mutex, time::Duration};

#[cfg(all(feature = "device", not(target_family = "wasm")))]
mod native;
use kira::{
    AudioManager, AudioManagerSettings, Capacities,
    backend::{Backend as KiraBackend, Renderer},
    track::MainTrackBuilder,
};
#[cfg(all(feature = "device", not(target_family = "wasm")))]
use native::NativeBackend as DeviceBackend;

use crate::{AudioOutput, stream::PcmPump};
mod lifecycle;
pub(crate) mod pending;
pub(crate) use lifecycle::{Lifecycle, update_output};

#[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
mod web;
#[cfg(any(
    test,
    all(feature = "device", target_arch = "wasm32", target_os = "unknown")
))]
mod web_state;
#[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
use web::WebAudioBackend as DeviceBackend;

/// Browser context lifecycle. Native and mock mixers have no browser context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioContextState {
    #[default]
    Suspended,
    Running,
    Interrupted,
    Closed,
}

/// Native output counts driver xruns. Buffer timing and silent frame counts
/// are only available for browser worklets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioBackendDiagnostics {
    pub output: AudioOutput,
    pub native_connected: Option<bool>,
    pub reopens: Option<u64>,
    pub reopen_failures: Option<u64>,
    pub sample_rate: u32,
    /// Stereo frames mixed since startup, including PCM rendered ahead of playback.
    pub rendered_frames: u64,
    pub context_state: Option<AudioContextState>,
    /// A worklet node is connected, including while the context is suspended.
    pub worklet_active: bool,
    /// Native xruns or contiguous silence episodes since worklet attachment.
    /// A prolonged stall reports once, then refreshes counters when PCM resumes.
    pub underrun_count: u64,
    /// True only for connected native output or a running worklet with a valid report.
    pub underruns_measured: bool,
    pub underrun_frames: u64,
    /// Last reported worklet ring fill, excluding in-transit chunks.
    pub buffered_frames: usize,
    /// High watermark for outstanding PCM, including in-transit chunks.
    pub target_buffer_frames: usize,
    /// Worklet fill plus available browser base and device latency estimates.
    pub estimated_output_latency_ms: Option<f64>,
}

impl AudioBackendDiagnostics {
    pub fn measured_underruns(&self) -> Option<u64> {
        self.underruns_measured.then_some(self.underrun_count)
    }

    pub(super) fn new(output: AudioOutput, sample_rate: u32, rendered_frames: u64) -> Self {
        Self {
            output,
            native_connected: None,
            reopens: None,
            reopen_failures: None,
            sample_rate,
            rendered_frames,
            context_state: None,
            worklet_active: false,
            underrun_count: 0,
            underruns_measured: false,
            underrun_frames: 0,
            buffered_frames: 0,
            target_buffer_frames: 0,
            estimated_output_latency_ms: None,
        }
    }
}

pub(super) enum OutputBackend {
    #[cfg(all(
        feature = "device",
        any(
            not(target_family = "wasm"),
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    Device {
        manager: Box<AudioManager<DeviceBackend>>,
        #[cfg(not(target_family = "wasm"))]
        monitor: std::sync::Arc<native::Monitor>,
        #[cfg(target_family = "wasm")]
        startup_error: Arc<OnceLock<String>>,
        #[cfg(target_family = "wasm")]
        monitor: web::WebMonitor,
    },
    Mock(Box<AudioManager<MockBackend>>),
    #[cfg(test)]
    StartingWebAudio(Box<AudioManager<MockBackend>>, Arc<OnceLock<String>>),
}

impl OutputBackend {
    #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
    pub(crate) fn bind_epoch(&mut self, counter: Arc<std::sync::atomic::AtomicU64>) {
        if let Self::Device { manager, .. } = self {
            manager.backend_mut().bind_epoch(counter);
        }
    }
    pub(crate) fn recover_output(&mut self) {
        #[cfg(all(feature = "device", not(target_family = "wasm")))]
        if let Self::Device { manager, .. } = self {
            manager.backend_mut().wake();
        }
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        if let Self::Device { manager, .. } = self {
            manager.backend_mut().recover();
        }
    }
    pub(crate) fn now_ms(&self) -> u64 {
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        if let Self::Device { monitor, .. } = self {
            return monitor.now_ms();
        }
        0
    }
    pub(crate) fn waiting(&self) -> bool {
        #[cfg(test)]
        if let Self::StartingWebAudio(_, failure) = self {
            return failure.get().is_none();
        }
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        if let Self::Device {
            monitor,
            startup_error,
            ..
        } = self
        {
            return startup_error.get().is_none() && !monitor.ready();
        }
        false
    }

    #[cfg(all(
        feature = "device",
        any(
            not(target_family = "wasm"),
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    pub(super) fn device(main: MainTrackBuilder, send_capacity: usize) -> Result<Self, String> {
        let mut manager = AudioManager::<DeviceBackend>::new(settings(main, send_capacity))
            .map_err(|error| error.to_string())?;

        Ok(Self::Device {
            #[cfg(target_family = "wasm")]
            startup_error: manager.backend_mut().startup_error(),
            #[cfg(target_family = "wasm")]
            monitor: manager.backend_mut().monitor(),
            #[cfg(not(target_family = "wasm"))]
            monitor: manager.backend_mut().monitor.clone(),
            manager: Box::new(manager),
        })
    }

    #[cfg(all(
        feature = "device",
        target_family = "wasm",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    pub(super) fn device(_: MainTrackBuilder, _: usize) -> Result<Self, String> {
        Err("audio device output is unavailable on this target".to_owned())
    }

    pub(super) fn mock(main: MainTrackBuilder, send_capacity: usize) -> Self {
        match AudioManager::new(settings(main, send_capacity)) {
            Ok(manager) => Self::Mock(Box::new(manager)),
            Err(never) => match never {},
        }
    }

    pub(super) fn diagnostics(
        &self,
        sample_rate: u32,
        rendered_frames: u64,
    ) -> AudioBackendDiagnostics {
        let snapshot = AudioBackendDiagnostics::new(self.output(), sample_rate, rendered_frames);
        #[cfg(all(feature = "device", not(target_family = "wasm")))]
        if let Self::Device { monitor, .. } = self {
            return monitor.snapshot(snapshot);
        }
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        if let Self::Device { monitor, .. } = self
            && snapshot.output == AudioOutput::Device
        {
            return monitor.snapshot(snapshot);
        }
        snapshot
    }

    pub(super) fn set_web_target(&mut self, frames: usize) -> Option<usize> {
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        if let Self::Device {
            manager,
            startup_error,
            ..
        } = self
            && startup_error.get().is_none()
        {
            return manager.backend_mut().set_target(frames);
        }
        let _ = frames;
        None
    }

    pub(super) fn output(&self) -> AudioOutput {
        #[cfg(all(feature = "device", not(target_family = "wasm")))]
        if let Self::Device { monitor, .. } = self {
            return if monitor.startup_mock() {
                AudioOutput::Mock
            } else {
                AudioOutput::Device
            };
        }
        if self.device_error().is_some() {
            return AudioOutput::Mock;
        }
        match self {
            #[cfg(all(
                feature = "device",
                any(
                    not(target_family = "wasm"),
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            Self::Device { .. } => AudioOutput::Device,
            Self::Mock(_) => AudioOutput::Mock,
            #[cfg(test)]
            Self::StartingWebAudio(..) => AudioOutput::Device,
        }
    }

    /// A native renderer can resume on a device at any point, including while
    /// its startup mock is advancing. Its streams always require native workers.
    pub(crate) fn stream_output(&self) -> AudioOutput {
        #[cfg(all(feature = "device", not(target_family = "wasm")))]
        if matches!(self, Self::Device { .. }) {
            return AudioOutput::Device;
        }
        self.output()
    }
    pub(super) fn device_error(&self) -> Option<&str> {
        match self {
            #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
            Self::Device { startup_error, .. } => startup_error.get().map(String::as_str),
            #[cfg(all(feature = "device", not(target_family = "wasm")))]
            Self::Device { monitor, .. } => monitor.error(),
            #[cfg(test)]
            Self::StartingWebAudio(_, error) => error.get().map(String::as_str),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn starting_web_audio(
        builder: MainTrackBuilder,
        send_capacity: usize,
        failure: Arc<OnceLock<String>>,
    ) -> Self {
        match Self::mock(builder, send_capacity) {
            Self::Mock(manager) => Self::StartingWebAudio(manager, failure),
            _ => unreachable!("mock constructor returns a mock mixer"),
        }
    }

    pub(super) fn mock_renderer(&mut self) -> &mut Renderer {
        let manager = match self {
            Self::Mock(manager) => manager,
            #[cfg(any(
                test,
                all(
                    feature = "device",
                    any(
                        not(target_family = "wasm"),
                        all(target_arch = "wasm32", target_os = "unknown")
                    )
                )
            ))]
            _ => panic!("expected mock output"),
        };
        manager
            .backend_mut()
            .renderer
            .as_mut()
            .unwrap()
            .get_mut()
            .unwrap()
    }

    pub(super) fn is_mock(&self) -> bool {
        matches!(self, Self::Mock(_))
    }
    pub(super) fn attach_pump(&mut self, pump: PcmPump) {
        match self {
            #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
            Self::Device { manager, .. } => manager.backend_mut().attach_pump(pump),
            #[cfg(all(feature = "device", not(target_family = "wasm")))]
            Self::Device { .. } => (),
            Self::Mock(manager) => manager.backend_mut().clock.pump = pump,
            #[cfg(test)]
            Self::StartingWebAudio(manager, _) => manager.backend_mut().clock.pump = pump,
        }
    }
    pub(super) fn graph_boundary(&mut self, rate: u32) {
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        if let Self::Device { manager, .. } = self {
            manager.backend_mut().graph_boundary();
            return;
        }
        self.advance_mock(Duration::ZERO, rate);
    }
    pub(super) fn advance_mock(&mut self, elapsed: Duration, rate: u32) {
        if self.output() == AudioOutput::Device {
            return;
        }
        match self {
            #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
            Self::Device { manager, .. } => manager.backend_mut().advance_mock(elapsed),
            #[cfg(all(feature = "device", not(target_family = "wasm")))]
            Self::Device { monitor, .. } => monitor.advance_mock(elapsed),
            Self::Mock(manager) => manager.backend_mut().advance(elapsed, rate),
            #[cfg(test)]
            Self::StartingWebAudio(manager, _) => manager.backend_mut().advance(elapsed, rate),
        }
    }
}

fn settings<B: KiraBackend>(
    main_track_builder: MainTrackBuilder,
    _send_track_capacity: usize,
) -> AudioManagerSettings<B>
where
    B::Settings: Default,
{
    AudioManagerSettings {
        capacities: Capacities {
            sub_track_capacity: 0,
            send_track_capacity: 0,
            ..Default::default()
        },
        main_track_builder,
        internal_buffer_size: BLOCK_FRAMES,
        ..Default::default()
    }
}

const MOCK_SAMPLE_RATE: u32 = 48_000;
pub(super) const BLOCK_FRAMES: usize = 128;
const NANOS_PER_SECOND: u128 = 1_000_000_000;

#[derive(Default)]
pub(super) struct MockBackend {
    renderer: Option<Mutex<Renderer>>,
    clock: SilentClock,
}

#[derive(Default)]
struct SilentClock {
    remainder: u128,
    pump: PcmPump,
}

impl MockBackend {
    fn advance(&mut self, elapsed: Duration, rate: u32) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let renderer = renderer
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.clock.advance(renderer, rate, elapsed);
    }
}

impl SilentClock {
    fn advance(&mut self, renderer: &mut Renderer, rate: u32, elapsed: Duration) {
        let remainder = &mut self.remainder;
        let sample_nanos = elapsed.as_nanos() * u128::from(rate) + *remainder;
        let mut remaining_frames = sample_nanos / NANOS_PER_SECOND;
        *remainder = sample_nanos % NANOS_PER_SECOND;

        let mut samples = [0.0; BLOCK_FRAMES * 2];
        renderer.on_start_processing();
        if remaining_frames == 0 {
            return;
        }
        let mut work = crate::stream::DecodeBudget::default();
        while remaining_frames != 0 {
            let count = remaining_frames.min(BLOCK_FRAMES as u128) as usize;
            self.pump.fill_with(&mut work);
            renderer.process(&mut samples[..count * 2], 2);
            remaining_frames -= count as u128;
        }
        // Publish playback positions after the last rendered block.
        renderer.on_start_processing();
    }
}

impl KiraBackend for MockBackend {
    type Settings = ();
    type Error = Infallible;

    fn setup(_: Self::Settings, _: usize) -> Result<(Self, u32), Self::Error> {
        Ok((Self::default(), MOCK_SAMPLE_RATE))
    }

    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        self.renderer = Some(Mutex::new(renderer));
        Ok(())
    }
}
