use super::*;

impl AudioPlayback {
    pub(super) fn live(&self) -> Option<Arc<Mutex<PlayerVoice>>> {
        self.voice.as_ref()?.upgrade()
    }

    #[must_use]
    pub fn state(&self) -> PlaybackState {
        if let Some(live) = self.live() {
            let voice = live.lock().unwrap_or_else(PoisonError::into_inner);
            if voice.routed.was_stolen() && !self.transport.as_ref().is_some_and(|t| t.virtualizes)
            {
                return PlaybackState::Stopped;
            }
            if self.state == PlaybackState::Playing && voice.routed.is_paused() {
                return PlaybackState::Paused;
            }
        }
        if self.state == PlaybackState::Playing && self.transport.is_some() {
            if self.clock_paused {
                return PlaybackState::Paused;
            }
            if self.is_virtual() {
                return PlaybackState::Virtual;
            }
        }
        self.state
    }

    /// True also for a paused virtual clip.
    #[must_use]
    pub fn is_virtual(&self) -> bool {
        self.transport.as_ref().is_some_and(|t| {
            t.virtualizes
                && self.live().is_none_or(|v| {
                    v.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .routed
                        .was_stolen()
                })
        })
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        matches!(
            self.state(),
            PlaybackState::Playing | PlaybackState::Virtual
        )
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state() == PlaybackState::Paused
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.state() == PlaybackState::Finished
    }

    /// Virtualizable clips publish their logical phase on both sides of a transition.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        if let Some(track) = &self.transport
            && track.virtualizes
        {
            return Some(track.position);
        }
        self.live()
            .map(|v| v.lock().unwrap_or_else(PoisonError::into_inner).position())
    }

    /// Returns the active voice's last submitted linear gain target, including distance, cone,
    /// and occlusion. Playback fades, bus effects, and bus gain apply separately.
    #[must_use]
    pub fn effective_gain(&self) -> Option<f32> {
        self.active_settings().map(|settings| settings.gain)
    }

    /// Returns the active voice's occlusion cutoff target in Hz, before sample-rate limits.
    /// A 20 kHz target from [`AudioOcclusion3d`] represents bypass. Returns `None` when the voice
    /// has no configured cutoff or playback has ended.
    #[must_use]
    pub fn occlusion_cutoff_hz(&self) -> Option<f32> {
        self.active_settings()
            .and_then(|settings| settings.occlusion)
            .map(|low_pass| low_pass.cutoff_hz as f32)
    }

    fn active_settings(&self) -> Option<VoiceSettings> {
        if let Some(track) = &self.transport
            && track.virtualizes
        {
            return Some(track.settings);
        }
        let live = self.live()?;
        let voice = live.lock().unwrap_or_else(PoisonError::into_inner);
        (!voice.routed.was_stolen() && voice.routed.handle.state() != KiraPlaybackState::Stopped)
            .then_some(voice.settings)
    }

    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_deref()
    }

    /// Starts the current clip from the beginning, replacing any current playback.
    pub fn play(&mut self) {
        self.play_with_fade(Duration::ZERO);
    }

    /// Starts the clip with a fade-in on its playback clock.
    pub fn play_with_fade(&mut self, duration: Duration) {
        self.command = Some(PlaybackCommand::Play(duration));
    }

    /// Pauses active playback at its current position.
    pub fn pause(&mut self) {
        self.command = Some(PlaybackCommand::Pause);
    }

    /// Resumes active, paused playback.
    pub fn resume(&mut self) {
        self.command = Some(PlaybackCommand::Resume);
    }

    /// Cancels current playback or a start waiting for its clip.
    pub fn stop(&mut self) {
        self.stop_with_fade(Duration::ZERO);
    }

    /// Stops after fading an active voice. A clip waiting to load is canceled immediately.
    pub fn stop_with_fade(&mut self, duration: Duration) {
        self.command = Some(PlaybackCommand::Stop(duration));
    }

    /// Seeks the active voice or sets the next start position, independently of play and pause
    /// commands. Positions beyond the clip clamp to its end (the start for a looping clip).
    pub fn seek(&mut self, position: Duration) {
        self.seek = Some(position);
    }
}
