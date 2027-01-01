use super::*;

impl AudioPlayer {
    pub(super) fn voice_settings(
        &self,
        spatial: SpatialMix,
        occlusion: AudioOcclusion,
        occlusion_3d: Option<&AudioOcclusion3d>,
        spatial_sends: SpatialSendLevels,
    ) -> Result<VoiceSettings, AudioError> {
        validate_volume(self.volume)?;
        validate_pitch(self.pitch)?;
        let (occlusion_gain, manual_filter) = occlusion.mix();
        let (spatial_occlusion_gain, occlusion) =
            occlusion_3d.map_or((1.0, manual_filter), |occlusion| {
                let (gain, filter) = occlusion.mix();
                let low_pass = match manual_filter {
                    Some(manual) if !filter.enabled || manual.cutoff_hz <= filter.cutoff_hz => {
                        manual
                    }
                    _ => filter,
                };
                (gain, Some(low_pass))
            });
        Ok(VoiceSettings {
            gain: self.volume * spatial.gain * occlusion_gain * spatial_occlusion_gain,
            pitch: (self.pitch * spatial.pitch_ratio).clamp(MIN_PITCH, MAX_PITCH),
            pan: spatial.pan,
            looping: self.looping,
            priority: self.priority,
            clock_mode: Some(self.clock_mode),
            occlusion,
            spatial_sends,
            ..VoiceSettings::default()
        })
    }
}

impl AudioPlayback {
    pub(super) fn notify_end(
        &mut self,
        entity: Entity,
        player: &AudioPlayer,
        commands: &mut Commands,
    ) {
        if self.finishes.is_empty() && player.despawn_on_finish {
            // Stolen voices have no natural completion event.
            commands.entity(entity).try_despawn();
        }
        for end in self.finishes.drain(..) {
            if end.generation > self.delivered_through {
                self.delivered_through = end.generation;
                commands.trigger(AudioFinished {
                    entity,
                    clip: end.clip,
                });
            }
            if end.despawn {
                // Observers may restart or replace the player before this command runs.
                commands.queue(move |world: &mut World| {
                    if world
                        .get::<AudioPlayer>(entity)
                        .is_some_and(|p| p.clip == end.clip)
                        && world.get::<AudioPlayback>(entity).is_some_and(|p| {
                            p.generation == end.generation
                                && p.state == PlaybackState::Finished
                                && !matches!(p.command, Some(PlaybackCommand::Play(_)))
                        })
                    {
                        world.despawn(entity);
                    }
                });
            }
        }
    }

    fn finish(
        &mut self,
        player: &AudioPlayer,
        clips: &Assets<AudioClip>,
        product: Option<nara_asset::AssetProductRef>,
    ) {
        if self.finishes.len() == FINISH_WINDOW {
            self.finishes.pop_front();
        }
        // Anonymous peers allocate equivalent clips in the same relative
        // order. Ignore unrelated allocations and process-global ID offsets.
        let identity = product.map_or_else(
            || {
                let ordinal = clips
                    .iter()
                    .filter(|(id, clip)| {
                        *id < player.clip
                            && self
                                .transport
                                .as_ref()
                                .is_some_and(|t| t.clip.same_content(clip))
                    })
                    .count();
                FinishedClipId::Anonymous(ordinal as u64)
            },
            FinishedClipId::Product,
        );
        self.finishes.push_back(PendingFinish {
            identity,
            clip: player.clip,
            generation: self.generation,
            despawn: player.despawn_on_finish,
            content: self
                .transport
                .as_ref()
                .map_or(0, |t| t.clip.content_hash_u64()),
        });
        self.reset(PlaybackState::Finished);
    }

    pub(super) fn prepare(
        &mut self,
        player: &AudioPlayer,
        settings: impl FnOnce(&AudioMixer, bool) -> Result<VoiceSettings, AudioError>,
        clips: &Assets<AudioClip>,
        states: Option<&AssetStates>,
        mixer: &AudioMixer,
        tick: budget::Tick,
    ) -> Option<PlaybackEnd> {
        if self.clip != Some(player.clip) {
            self.clip = Some(player.clip);
            self.fade_in = Duration::ZERO;
            self.reset(if player.autoplay {
                PlaybackState::WaitingForClip
            } else {
                PlaybackState::Idle
            });
        }
        let command = self.command.take();
        match command {
            Some(PlaybackCommand::Play(fade)) => {
                self.reset(PlaybackState::WaitingForClip);
                self.fade_in = fade;
            }
            Some(PlaybackCommand::Stop(fade)) => {
                self.seek = None;
                if !fade.is_zero()
                    && self.state == PlaybackState::Playing
                    && let Some(t) = &mut self.transport
                {
                    t.stop_remaining.get_or_insert(fade);
                } else {
                    self.reset(PlaybackState::Stopped);
                }
            }
            Some(PlaybackCommand::Resume)
                if self.transport.is_none()
                    && (self.state == PlaybackState::Paused || self.failed_while_paused) =>
            {
                self.reset(PlaybackState::WaitingForClip)
            }
            _ => (),
        }
        // Kill players and directly scheduled hosts may observe renderer completion.
        // A fixed virtualizable transport never consults presentation state.
        if (!tick.virtualizes || tick.direct)
            && let Some(live) = self.live()
        {
            let Ok(voice) = lock_voice(&live) else {
                self.fail(AudioError::OutputQuarantined);
                return None;
            };
            let stolen = voice.routed.was_stolen();
            if !tick.virtualizes && stolen {
                self.reset(PlaybackState::Stopped);
                return Some(PlaybackEnd::Stolen);
            }
            if !stolen
                && voice.routed.handle.state() == KiraPlaybackState::Stopped
                && (!tick.virtualizes || !voice.settings.looping)
            {
                if voice.stopping {
                    self.reset(PlaybackState::Stopped);
                    return None;
                }
                self.finish(player, clips, tick.product);
                return Some(PlaybackEnd::Natural);
            }
        }
        let mut started = false;
        if let Some(track) = &mut self.transport {
            let paused = matches!(command, Some(PlaybackCommand::Pause))
                || self.state == PlaybackState::Paused
                || self.clock_paused
                || (player.clock_mode == AudioClockMode::Realtime
                    && mixer.bus_paused(&track.bus).unwrap_or(false));
            if !paused && track.virtualizes {
                if let Some(remaining) = &mut track.stop_remaining
                    && !matches!(command, Some(PlaybackCommand::Stop(_)))
                {
                    *remaining = remaining.saturating_sub(tick.delta);
                    if remaining.is_zero() {
                        self.reset(PlaybackState::Stopped);
                        return None;
                    }
                }
                if track.advance(tick.delta) {
                    self.finish(player, clips, tick.product);
                    return Some(PlaybackEnd::Natural);
                }
            }
        } else if self.state == PlaybackState::WaitingForClip {
            let Some(clip) = clips.get(player.clip) else {
                if let Some(LoadState::Failed { message }) = states
                    .and_then(|s| s.state(player.clip.id()))
                    .map(|s| s.load_state())
                {
                    self.fail(AudioError::ClipLoadFailed(message.clone()));
                }
                return None;
            };
            self.generation = self.generation.wrapping_add(1);
            self.transport = Some(Transport::new(clip, player));
            self.state = PlaybackState::Playing;
            started = true;
        } else {
            return None;
        }
        self.state = match command {
            Some(PlaybackCommand::Pause) => PlaybackState::Paused,
            Some(PlaybackCommand::Resume) => PlaybackState::Playing,
            _ => self.state,
        };
        let mut settings = match settings(mixer, started) {
            Ok(settings) => settings,
            Err(error) => {
                self.fail(error);
                return None;
            }
        };
        let track = self.transport.as_mut().unwrap();
        self.sends = std::mem::take(&mut settings.spatial_sends);
        track.settings = settings;
        track.virtualizes = tick.virtualizes;
        if let Some(seek) = self.seek.take() {
            track.position = seek_position(seek, track.duration, settings.looping);
            track.fraction = 0;
            self.resync = true;
        }
        None
    }
}

impl PlayerVoice {
    pub(super) fn position(&self) -> Duration {
        if (self.paused || self.routed.is_paused())
            && let Some(position) = self.paused_seek
        {
            return position;
        }
        Duration::from_secs_f64(self.routed.handle.position())
    }

    pub(super) fn seek(&mut self, position: Duration) {
        let position = seek_position(position, self.duration, self.settings.looping);
        self.routed.handle.seek_to(position.as_secs_f64());
        self.paused_seek = (self.paused || self.routed.is_paused()).then_some(position);
    }

    pub(super) fn update(
        &mut self,
        mut settings: VoiceSettings,
        clock_mode: AudioClockMode,
        paused: bool,
    ) {
        let handle = &mut self.routed.handle;
        if self.paused != paused {
            if paused {
                handle.pause(tween(Duration::ZERO));
            } else {
                handle.resume(tween(Duration::ZERO));
            }
            self.paused = paused;
        }
        let smooth = Tween::default();
        if settings.gain != self.settings.gain {
            handle.set_volume(decibels(settings.gain), smooth);
        }
        if settings.pitch != self.settings.pitch {
            handle.set_playback_rate(PlaybackRate(f64::from(settings.pitch)), smooth);
        }
        if settings.pan != self.settings.pan {
            handle.set_panning(Panning(settings.pan), smooth);
        }
        if settings.looping != self.settings.looping {
            handle.set_loop_region(loop_region(settings.looping));
        }
        if settings.priority != self.settings.priority {
            self.routed.set_priority(settings.priority);
        }
        if settings.clock_mode != self.settings.clock_mode {
            self.routed.set_clock_mode(clock_mode);
        }
        if settings.occlusion != self.settings.occlusion {
            self.routed.set_occlusion(
                settings.occlusion.unwrap_or(OcclusionLowPass::BYPASSED),
                smooth,
            );
        }
        if settings.spatial_sends != self.settings.spatial_sends
            && !self.routed.set_spatial_sends(settings.spatial_sends)
        {
            settings.spatial_sends = self.settings.spatial_sends;
        }
        if !self.paused && !self.routed.is_paused() {
            self.paused_seek = None;
        }
        self.settings = settings;
    }
}

impl Drop for PlayerVoice {
    fn drop(&mut self) {
        self.routed.release();
    }
}

fn seek_position(position: Duration, duration: Duration, looping: bool) -> Duration {
    if looping && position >= duration {
        Duration::ZERO
    } else {
        position.min(duration)
    }
}

#[test]
fn simulation_only_finishes_retire_the_oldest_generations() {
    let clips = Assets::<AudioClip>::default();
    let player = AudioPlayer::new(nara_asset::allocate_anonymous_handle().unwrap());
    let mut playback = AudioPlayback::default();
    for generation in 1..=2 * FINISH_WINDOW {
        playback.generation = generation as u64;
        playback.finish(&player, &clips, None);
    }
    assert_eq!(playback.finishes.len(), FINISH_WINDOW);
    assert_eq!(
        playback.finishes.front().unwrap().generation,
        FINISH_WINDOW as u64 + 1
    );
}
