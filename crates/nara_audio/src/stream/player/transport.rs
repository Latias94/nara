use super::*;

impl AudioStreamPlayback {
    pub(crate) fn cancel_open(&mut self) {
        self.deferred_play_candidate = false;
        self.opening = None;
        self.preparing = None;
        self.asset = None;
    }
    /// Starts from the beginning using the player's current settings.
    pub fn play(&mut self) {
        self.request = Some(Request::Play);
    }

    /// Stops playback and relinquishes the voice.
    pub fn stop(&mut self) {
        self.deferred_play_candidate = false;
        self.request = Some(Request::Stop);
    }

    #[must_use]
    pub fn state(&self) -> PlaybackState {
        self.voice
            .as_ref()
            .map_or(self.state, |voice| voice.playback.state())
    }

    /// Returns the last published source position of an active playback.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        self.voice.as_ref().map(|voice| voice.playback.position())
    }

    /// Requests a seek. The returned epoch becomes observable at the mixer boundary.
    pub fn seek(&mut self, position: Duration) -> Result<u64, crate::stream::AudioStreamError> {
        let next = self
            .generation
            .checked_add(1)
            .ok_or(crate::stream::AudioStreamError::InvalidSeek)?;
        let voice = self
            .voice
            .as_mut()
            .filter(|_| self.request.is_none())
            .ok_or(crate::stream::AudioStreamError::InvalidSeek)?;
        if voice.playback.stopping
            || !voice.playback.voice.current()
            || !matches!(
                voice.playback.state(),
                PlaybackState::Playing | PlaybackState::Paused
            )
        {
            return Err(crate::stream::AudioStreamError::InvalidSeek);
        }
        voice.playback.seek(position)?;
        self.generation = next;
        self.active_generation = next;
        Ok(next)
    }
    /// Applied source clock (generation, position). Pending seeks have no sample.
    pub fn clock_sample(&self) -> Option<(u64, Duration)> {
        let playback = &self.voice.as_ref()?.playback;
        (self.request.is_none()
            && playback.voice.current()
            && playback.voice.handle.applied()
            && matches!(
                playback.state(),
                PlaybackState::Playing | PlaybackState::Paused
            ))
        .then(|| (self.active_generation, playback.position()))
    }
    /// Returns the most recent start, transport, or decode failure.
    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_ref()
    }

    /// A rejected active-voice parameter, independent of candidate loading.
    pub fn control_error(&self) -> Option<&AudioError> {
        self.control_error.as_ref()
    }

    pub(super) fn reset(&mut self, state: PlaybackState) {
        self.control_error = None;
        self.opening = None;
        self.preparing = None;
        self.voice = None;
        self.state = state;
        self.error = None;
    }

    pub(super) fn release_backing(&mut self, terminal_state: PlaybackState) {
        if let Some(source) = self.source.take() {
            #[cfg(not(target_family = "wasm"))]
            if let StreamSource::File(path) = &*source {
                self.terminal_file = Some(path.clone());
            }
            self.terminal_source = Some(Arc::downgrade(&source));
        }
        if let Some(asset) = &mut self.asset
            && matches!(asset.state, StreamAssetState::Ready(_))
        {
            asset.state = match terminal_state {
                PlaybackState::Failed => StreamAssetState::Failed,
                PlaybackState::Stopped => StreamAssetState::Stopped,
                _ => StreamAssetState::Released,
            };
        }
    }

    pub(super) fn begin_candidate(&mut self, state: PlaybackState) {
        self.opening = None;
        self.preparing = None;
        self.error = None;
        self.state = state;
    }
    pub(super) fn candidate_failed(&mut self, error: AudioError) {
        self.release_backing(PlaybackState::Failed);
        self.opening = None;
        self.preparing = None;
        self.state = PlaybackState::Failed;
        self.error = Some(error);
    }
    pub(super) fn fail(&mut self, error: AudioError) {
        self.release_backing(PlaybackState::Failed);
        self.reset(PlaybackState::Failed);
        self.error = Some(error);
    }
    pub(super) fn update_active(&mut self, player: &AudioStreamPlayer) {
        if let Some(voice) = &mut self.voice {
            let independent = self.active_generation != self.generation
                || self.opening.is_some()
                || self.source.is_none();
            let state = voice.playback.state();
            if let Some(error) = voice.playback.take_error() {
                if independent {
                    self.voice = None;
                } else {
                    self.fail(error.into());
                }
            } else if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
                self.control_error = voice.update(Controls::from(player)).err();
            } else if independent {
                self.voice = None;
            } else {
                self.release_backing(state);
                self.reset(state);
            }
        }
    }
}
