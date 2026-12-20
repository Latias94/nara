#[cfg(any(
    test,
    all(feature = "device", target_arch = "wasm32", target_os = "unknown")
))]
use std::sync::{Arc, OnceLock};
use std::{convert::Infallible, sync::Mutex, time::Duration};

#[cfg(all(feature = "device", not(target_family = "wasm")))]
use kira::backend::cpal::CpalBackend as DeviceBackend;
use kira::{
    AudioManager, AudioManagerSettings, Capacities, ResourceLimitReached,
    backend::{Backend as KiraBackend, Renderer},
    track::{MainTrackBuilder, SendTrackBuilder, SendTrackHandle, TrackBuilder, TrackHandle},
};

use crate::{AudioClockMode, AudioOutput};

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

/// Snapshot available from the audio mixer on every target. Queue and underrun fields
/// are zero where no worklet is present. Native device queue timing is unavailable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioBackendDiagnostics {
    pub output: AudioOutput,
    pub sample_rate: u32,
    /// Stereo frames mixed since startup, including PCM rendered ahead of playback.
    pub rendered_frames: u64,
    pub context_state: Option<AudioContextState>,
    /// A worklet node is connected, including while the context is suspended.
    pub worklet_active: bool,
    /// Contiguous silence episodes and silent frames since this worklet was attached.
    /// A prolonged stall reports once, then refreshes counters when PCM resumes.
    pub underrun_count: u64,
    pub underrun_frames: u64,
    /// Last reported worklet ring fill, excluding in-transit chunks.
    pub buffered_frames: usize,
    /// High watermark for outstanding PCM, including in-transit chunks.
    pub target_buffer_frames: usize,
    /// Worklet fill plus available browser base and device latency estimates.
    pub estimated_output_latency_ms: Option<f64>,
}

impl AudioBackendDiagnostics {
    pub(super) fn new(output: AudioOutput, sample_rate: u32, rendered_frames: u64) -> Self {
        Self {
            output,
            sample_rate,
            rendered_frames,
            context_state: None,
            worklet_active: false,
            underrun_count: 0,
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
    #[cfg(all(
        feature = "device",
        any(
            not(target_family = "wasm"),
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    pub(super) fn device(main: MainTrackBuilder, send_capacity: usize) -> Result<Self, String> {
        let manager = AudioManager::<DeviceBackend>::new(settings(main, send_capacity))
            .map_err(|error| error.to_string())?;
        #[cfg(target_family = "wasm")]
        let mut manager = manager;
        Ok(Self::Device {
            #[cfg(target_family = "wasm")]
            startup_error: manager.backend_mut().startup_error(),
            #[cfg(target_family = "wasm")]
            monitor: manager.backend_mut().monitor(),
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

    pub(super) fn device_error(&self) -> Option<&str> {
        match self {
            #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
            Self::Device { startup_error, .. } => startup_error.get().map(String::as_str),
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

    #[cfg(test)]
    pub(super) fn mock_renderer(&mut self) -> &mut Renderer {
        let Self::Mock(manager) = self else {
            panic!("expected mock output")
        };
        manager
            .backend_mut()
            .renderer
            .as_mut()
            .unwrap()
            .get_mut()
            .unwrap()
    }

    pub(super) fn add_track(
        &mut self,
        builder: TrackBuilder,
    ) -> Result<TrackHandle, ResourceLimitReached> {
        match self {
            #[cfg(all(
                feature = "device",
                any(
                    not(target_family = "wasm"),
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            Self::Device { manager, .. } => manager.add_sub_track(builder),
            Self::Mock(manager) => manager.add_sub_track(builder),
            #[cfg(test)]
            Self::StartingWebAudio(manager, _) => manager.add_sub_track(builder),
        }
    }

    pub(super) fn advance_mock(&mut self, elapsed: Duration, clock: AudioClockMode) {
        if self.output() == AudioOutput::Device {
            return;
        }
        match self {
            #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
            Self::Device { manager, .. } => manager.backend_mut().advance_mock(elapsed, clock),
            #[cfg(all(feature = "device", not(target_family = "wasm")))]
            Self::Device { .. } => (),
            Self::Mock(manager) => manager.backend_mut().advance(elapsed, clock),
            #[cfg(test)]
            Self::StartingWebAudio(manager, _) => manager.backend_mut().advance(elapsed, clock),
        }
    }

    pub(super) fn add_send_track(
        &mut self,
        builder: SendTrackBuilder,
    ) -> Result<SendTrackHandle, ResourceLimitReached> {
        match self {
            #[cfg(all(
                feature = "device",
                any(
                    not(target_family = "wasm"),
                    all(target_arch = "wasm32", target_os = "unknown")
                )
            ))]
            Self::Device { manager, .. } => manager.add_send_track(builder),
            Self::Mock(manager) => manager.add_send_track(builder),
            #[cfg(test)]
            Self::StartingWebAudio(manager, _) => manager.add_send_track(builder),
        }
    }
}

fn settings<B: KiraBackend>(
    main_track_builder: MainTrackBuilder,
    send_track_capacity: usize,
) -> AudioManagerSettings<B>
where
    B::Settings: Default,
{
    AudioManagerSettings {
        capacities: Capacities {
            sub_track_capacity: crate::mixer::MAX_AUDIO_BUSES,
            send_track_capacity,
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
    gameplay_remainder: u128,
    realtime_remainder: u128,
}

impl MockBackend {
    fn advance(&mut self, elapsed: Duration, clock: AudioClockMode) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let renderer = renderer
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.clock
            .advance(renderer, MOCK_SAMPLE_RATE, elapsed, clock);
    }
}

impl SilentClock {
    fn advance(
        &mut self,
        renderer: &mut Renderer,
        rate: u32,
        elapsed: Duration,
        clock: AudioClockMode,
    ) {
        let remainder = match clock {
            AudioClockMode::Gameplay => &mut self.gameplay_remainder,
            AudioClockMode::Realtime => &mut self.realtime_remainder,
        };
        let sample_nanos = elapsed.as_nanos() * u128::from(rate) + *remainder;
        let mut remaining_frames = sample_nanos / NANOS_PER_SECOND;
        *remainder = sample_nanos % NANOS_PER_SECOND;

        let mut samples = [0.0; BLOCK_FRAMES * 2];
        renderer.on_start_processing();
        if remaining_frames == 0 {
            return;
        }
        while remaining_frames != 0 {
            let count = remaining_frames.min(BLOCK_FRAMES as u128) as usize;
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
