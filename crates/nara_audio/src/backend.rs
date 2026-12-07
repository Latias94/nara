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
