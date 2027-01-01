//! Mixer-owned BGM transitions and streaming score decoders.
use super::{
    AudioStream, AudioStreamError, AudioStreamSettings, StreamInput, StreamPlayback,
    StreamSettings, StreamSoundData, cooperative, open_decoder, start_stream, transport,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{StreamSource, native};
use crate::{
    AudioBusId, AudioError, AudioMixer, AudioOutput, PlaybackState, mixer::tween,
    sync_cell::SyncCell,
};
use kira::{Tween, sound::SoundData};
use std::{sync::Arc, time::Duration};

pub(crate) struct MusicDecoder(MusicSource);
enum MusicSource {
    Cooperative(Box<cooperative::DecodedWindow>),
    #[cfg(not(target_arch = "wasm32"))]
    Worker(Box<native::MusicWorker>),
}
impl MusicDecoder {
    pub(crate) fn open(
        stream: &AudioStream,
        start: usize,
        end: usize,
        mixer: &AudioMixer,
        lease: &Arc<()>,
    ) -> Result<Self, AudioError> {
        if start >= end || end > stream.info.frames {
            return Err(AudioStreamError::SourceChanged.into());
        }
        let range = transport::ReadRange {
            start,
            end,
            loop_start: Some(start),
        };
        #[cfg(not(target_arch = "wasm32"))]
        if mixer.backend.stream_output() == AudioOutput::Device
            || matches!(&*stream.source, StreamSource::File(_))
        {
            return Ok(Self(MusicSource::Worker(Box::new(
                native::MusicWorker::open(stream.clone(), range, &mixer.pump, lease.clone())?,
            ))));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (mixer, lease);
        Ok(Self(MusicSource::Cooperative(Box::new(
            cooperative::DecodedWindow::deferred(open_decoder(stream)?, range),
        ))))
    }
    pub(crate) fn begin_tick(&mut self, phase: u64) {
        match &mut self.0 {
            MusicSource::Cooperative(w) => w.begin_tick(phase),
            #[cfg(not(target_arch = "wasm32"))]
            MusicSource::Worker(w) => w.request(phase),
        }
    }
    pub(crate) fn frame(&mut self, phase: u64) -> Result<Option<kira::Frame>, AudioStreamError> {
        match &mut self.0 {
            MusicSource::Cooperative(w) => w.frame(phase),
            #[cfg(not(target_arch = "wasm32"))]
            MusicSource::Worker(w) => w.frame(phase),
        }
    }
}
impl AudioMixer {
    /// Starts a mixer-owned stream on the BGM bus and fades out the previous mixer-owned stream.
    /// A zero duration switches as soon as PCM is verified. A yielded decoder
    /// resumes on the host pump and commits on the next mixer control update.
    /// A failure to start leaves the current music playing.
    pub fn crossfade_bgm(
        &mut self,
        stream: &AudioStream,
        settings: AudioStreamSettings,
        duration: Duration,
    ) -> Result<(), AudioError> {
        if self.pcm_pressure() == nara_core::MemoryPressureLevel::Critical && self.has_active_bgm()
        {
            return Err(AudioError::PrefetchCancelled);
        }
        let mut resolved = settings.clone().resolve(stream.info).inspect_err(|_| {
            self.rejected(
                &AudioBusId::BGM,
                crate::VoiceDecisionReason::InvalidStreamSettings,
            )
        })?;
        if self.backend.waiting() {
            self.queue_intent(
                self.audio_epoch(),
                crate::PendingAudioIntent {
                    key: crate::IntentKey {
                        emitter: crate::AudioSourceId(0),
                        channel: 0,
                    },
                    class: crate::IntentClass::Music,
                    at_ms: self.backend.now_ms(),
                    target: crate::IntentTarget::Bgm {
                        stream: stream.clone(),
                        settings,
                        fade: duration,
                    },
                },
            );
            return Ok(());
        }
        resolved.fade_in = duration;
        self.cancel_bgm_preparation();
        self.bgm_error = None;
        let id = &AudioBusId::BGM;
        let (input, lease) = if cfg!(not(target_arch = "wasm32"))
            && self.backend.stream_output() == AudioOutput::Device
        {
            (StreamInput::Open(stream.clone()), None)
        } else {
            let lease = self.reserve_music_decoder()?;
            let mut pump = self.pump.clone();
            pump.reservation = Some(lease.clone());
            let (sound, handle) = open_decoder(stream)
                .and_then(|decoder| {
                    StreamSoundData::new(
                        decoder,
                        resolved.clone(),
                        (self.backend.stream_output(), pump),
                    )
                    .into_sound()
                })
                .inspect_err(|e| self.rejected(id, e.rejection()))?;
            (StreamInput::Ready(stream.info, sound, handle), Some(lease))
        };
        self.start_bgm(PreparingBgm {
            input,
            settings: resolved,
            lease,
            epoch: self.audio_epoch(),
        })
    }
    pub(crate) fn has_active_bgm(&self) -> bool {
        self.bgm
            .as_ref()
            // An audible stop fade remains active until the transport retires.
            .is_some_and(|track| {
                matches!(
                    track.state(),
                    PlaybackState::Playing | PlaybackState::Paused
                )
            })
    }
    /// Cancel a yielded crossfade without stopping the active song.
    pub fn cancel_bgm_preparation(&mut self) {
        self.preparing_bgm = None;
    }
    /// Terminal error from a deferred crossfade, retained until the next request.
    pub fn bgm_preparation_error(&self) -> Option<&AudioError> {
        self.bgm_error.as_ref()
    }
    pub(crate) fn service_bgm(&mut self) {
        if let Some(candidate) = self.preparing_bgm.take() {
            self.bgm_error = self.start_bgm(candidate.into_inner()).err();
        }
    }
    fn start_bgm(&mut self, mut candidate: PreparingBgm) -> Result<(), AudioError> {
        if candidate.epoch != self.audio_epoch() {
            return Err(AudioError::OutputChanged);
        }
        if !candidate.input.ready()? {
            self.preparing_bgm = Some(SyncCell::new(candidate));
            return Ok(());
        }
        let PreparingBgm {
            input,
            settings,
            lease,
            ..
        } = candidate;
        let duration = settings.fade_in;
        let id = &AudioBusId::BGM;
        let output = (self.backend.stream_output(), self.pump.clone());
        let gain = settings.volume * self.voice_route(id).map_or(0., |(_, g)| g);
        let route = self.sound_bus(id)?;
        let incoming = start_stream(input, id, settings, output, |data| {
            route.play_reserved_stream(data, gain, lease)
        })?;
        if let Some(mut outgoing) = self.bgm.replace(incoming) {
            outgoing.stop_with(Tween {
                easing: kira::Easing::InPowi(4),
                ..tween(duration)
            });
        }
        Ok(())
    }

    /// Returns the most recent stream started by [`Self::crossfade_bgm`].
    #[must_use]
    pub fn bgm_playback(&self) -> Option<&StreamPlayback> {
        self.bgm.as_ref()
    }

    pub fn bgm_playback_mut(&mut self) -> Option<&mut StreamPlayback> {
        self.bgm.as_mut()
    }
}

pub(crate) struct PreparingBgm {
    epoch: crate::AudioEpoch,
    input: StreamInput,
    settings: StreamSettings,
    lease: Option<Arc<()>>,
}
#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn critical_crossfade_only_blocks_playing_or_paused_tracks() {
    use PlaybackState::{Failed, Finished, Paused, Playing, Stopped};
    let next = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    for expected in [Finished, Failed, Stopped, Paused, Playing] {
        let mut mixer = AudioMixer::mock().unwrap();
        let prior = if expected == Failed {
            AudioStream::from_bytes(super::test_ogg::corrupt_middle_page()).unwrap()
        } else {
            next.clone()
        };
        mixer
            .crossfade_bgm(&prior, Default::default(), Duration::ZERO)
            .unwrap();
        match expected {
            Finished | Failed => {
                for _ in 0..400 {
                    mixer.advance_mock(Duration::from_millis(10));
                    if mixer.bgm_playback().unwrap().state() == expected {
                        break;
                    }
                }
            }
            Stopped => mixer.bgm_playback_mut().unwrap().stop(Duration::ZERO),
            Paused => mixer.bgm_playback_mut().unwrap().pause(),
            _ => {}
        }
        assert_eq!(mixer.bgm_playback().unwrap().state(), expected);
        mixer
            .pump
            .pressure
            .set(nara_core::MemoryPressureLevel::Critical);
        let result = mixer.crossfade_bgm(&next, Default::default(), Duration::ZERO);
        if matches!(expected, Playing | Paused) {
            assert!(matches!(result, Err(AudioError::PrefetchCancelled)));
        } else {
            result.unwrap();
            assert_eq!(mixer.bgm_playback().unwrap().state(), Playing);
        }
    }
}
