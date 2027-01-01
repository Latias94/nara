use super::*;
#[cfg(not(target_family = "wasm"))]
use nara_app::tasks::io_pool;

impl AudioStreamPlayback {
    pub(super) fn update(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        assets: Option<(&RuntimeAssetSource, u64)>,
    ) {
        self.update_candidate(player, mixer, assets);
        self.update_active(player);
        if self.voice.is_none() {
            self.control_error = None;
        }
    }
    fn update_candidate(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        assets: Option<(&RuntimeAssetSource, u64)>,
    ) {
        // A speculative music replacement can be retried once pressure eases.
        // Explicit stop, initial playback and dialogue must still make progress.
        if mixer.pcm_pressure() == nara_core::MemoryPressureLevel::Critical
            && player.bus == AudioBusId::BGM
            && self.voice.is_some()
            && self.request != Some(Request::Stop)
            && (player.stream.is_some() || player.clip.is_some() || player.file.is_some())
        {
            let manual = self.request.take() == Some(Request::Play);
            if self.opening.is_some()
                || self.preparing.is_some()
                || self.asset.as_ref().is_some_and(|asset| {
                    matches!(
                        asset.state,
                        StreamAssetState::Pending { .. } | StreamAssetState::Loading(_)
                    )
                })
            {
                self.cancel_open();
                self.source = None;
                self.deferred_play_candidate = !player.autoplay;
            }
            self.deferred_play_candidate |= manual;
            return;
        }
        if std::mem::take(&mut self.deferred_play_candidate) && self.request.is_none() {
            self.request = Some(Request::Play);
        }
        let selected = if let Some(stream) = player.stream.clone() {
            self.asset = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            Some((stream.source, Some(stream.info)))
        } else if let Some(clip) = player.clip {
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            let Some(stream) = self.resolve_asset(clip, assets, mixer, &player.bus) else {
                return;
            };
            Some((stream.source, Some(stream.info)))
        } else {
            #[cfg(not(target_family = "wasm"))]
            let file = player.file.as_ref().map(|path| {
                self.asset = None;
                let source = match self.source.as_deref() {
                    Some(StreamSource::File(current)) if current == path => {
                        self.source.clone().unwrap()
                    }
                    _ => Arc::new(StreamSource::File(path.clone())),
                };
                (source, None)
            });
            #[cfg(target_family = "wasm")]
            let file = None;
            file
        };
        let Some((selected, expected)) = selected else {
            self.cancel_open();
            self.source = None;
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            if self.request == Some(Request::Stop) {
                self.request = None;
                self.reset(PlaybackState::Stopped);
            } else if self.state != PlaybackState::Stopped || self.voice.is_some() {
                self.reset(PlaybackState::Idle);
            }
            return;
        };
        let matches_terminal = self
            .terminal_source
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|previous| Arc::ptr_eq(&previous, &selected))
            || {
                #[cfg(not(target_family = "wasm"))]
                {
                    matches!(&*selected, StreamSource::File(path) if self.terminal_file.as_ref() == Some(path))
                }
                #[cfg(target_family = "wasm")]
                {
                    false
                }
            };
        let changed = match &self.source {
            Some(source) => !Arc::ptr_eq(source, &selected),
            None => !matches_terminal,
        };
        if changed {
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            self.source = Some(selected.clone());
            self.begin_candidate(PlaybackState::Idle);
        }

        let stale = self.opening.as_ref().is_some_and(|open| {
            open.generation != self.generation
                || !open.output.matches(&mixer.output_identity(), open.epoch)
        });
        let stale = stale
            || self.preparing.as_ref().is_some_and(|p| {
                !p.output.matches(&mixer.output_identity(), p.epoch)
                    || self.generation != p.generation
            });
        let request = self.request.take();
        if request == Some(Request::Stop) {
            if self.source.is_none() {
                self.source = Some(selected);
            }
            self.release_backing(PlaybackState::Stopped);
            self.reset(PlaybackState::Stopped);
        } else if request == Some(Request::Play) || (changed && player.autoplay) || stale {
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            self.source = Some(selected.clone());
            self.begin_candidate(PlaybackState::Idle);
            let Some(generation) = self.generation.checked_add(1) else {
                mixer.rejected(&player.bus, crate::VoiceDecisionReason::StaleEpoch);
                return self.candidate_failed(AudioError::EpochExhausted);
            };
            self.generation = generation;
            // Mock byte streams remain synchronous so exact headless ticks need no wall clock.
            #[cfg(not(target_family = "wasm"))]
            if matches!(&*selected, StreamSource::File(_))
                || mixer.backend.stream_output() == crate::AudioOutput::Device
            {
                self.state = PlaybackState::WaitingForClip;
                self.open_async(selected, expected, mixer, player);
                return;
            }
            let prepared = mixer.reserve_stream_decoder(&player.bus).and_then(|lease| {
                crate::stream::cooperative::catch_open(|| {
                    PreparedStream::prepare(
                        &selected,
                        expected,
                        Controls::from(player),
                        (mixer.backend.stream_output(), mixer.pump.clone()),
                        lease,
                    )
                })
            });
            self.start(player, mixer, prepared);
        } else if self
            .opening
            .as_ref()
            .is_some_and(|opening| opening.task.is_finished())
        {
            let opening = self.opening.take().expect("completed open");
            self.start(player, mixer, opening.task.finish());
        } else if let Some(p) = self.preparing.take() {
            let prepared = p
                .stream
                .into_inner()
                .map_err(|_| AudioError::Stream(crate::AudioStreamError::DecoderPanicked));
            self.start(player, mixer, prepared);
        }
    }
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn open_async(
        &mut self,
        selected: Arc<StreamSource>,
        expected: Option<crate::stream::StreamInfo>,
        mixer: &AudioMixer,
        player: &AudioStreamPlayer,
    ) {
        let (lease, decoder) = match mixer.pump.task_lease().and_then(|lease| {
            mixer
                .reserve_stream_decoder(&player.bus)
                .map(|decoder| (lease, decoder))
        }) {
            Ok(leases) => leases,
            Err(error) => {
                mixer.rejected(&player.bus, rejection(&error));
                return self.candidate_failed(error);
            }
        };
        let controls = Controls::from(player);
        let output = (mixer.backend.stream_output(), mixer.pump.clone());
        self.opening = Some(Opening {
            output: mixer.output_identity(),
            epoch: mixer.audio_epoch(),
            generation: self.generation,
            task: mixer.pump.register_open(io_pool().spawn(async move {
                let _lease = lease;
                PreparedStream::prepare(&selected, expected, controls, output, decoder)
            })),
        });
    }

    pub(super) fn start(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        decoder: Result<PreparedStream, AudioError>,
    ) {
        let prepared = decoder.and_then(|mut p| {
            if p.input.ready()? {
                return Ok(Some(p));
            }
            self.preparing = Some(Preparing {
                generation: self.generation,
                output: mixer.output_identity(),
                epoch: mixer.audio_epoch(),
                stream: std::sync::Mutex::new(p),
            });
            self.state = PlaybackState::WaitingForClip;
            Ok(None)
        });
        match prepared
            .inspect_err(|e| mixer.rejected(&player.bus, rejection(e)))
            .and_then(|candidate| {
                candidate
                    .map(|p| PlayerVoice::start(player, p, mixer))
                    .transpose()
            }) {
            Ok(None) => (),
            Ok(Some(voice)) => {
                self.active_generation = self.generation;
                self.voice = Some(voice);
            }
            Err(error) => self.candidate_failed(error),
        }
    }
}
