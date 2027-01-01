use super::*;

impl AudioMixer {
    pub(crate) fn track_static_pcm<'a>(
        &mut self,
        activity: VoiceActivity,
        clips: impl IntoIterator<Item = &'a AudioClip>,
    ) {
        self.static_pcm.retain(|(voice, _)| voice.resident());
        self.static_pcm.extend(
            clips
                .into_iter()
                .map(|clip| (activity.clone(), clip.pcm_allocation())),
        );
    }
    pub(crate) fn retained_pcm(&self) -> impl Iterator<Item = (usize, u64)> {
        self.static_pcm
            .iter()
            .filter_map(|(voice, pcm)| voice.resident().then_some(*pcm))
    }
    pub(crate) fn start_sound(
        &mut self,
        clip: &AudioClip,
        id: &AudioBusId,
        settings: VoiceSettings,
    ) -> Result<RoutedVoice<StaticSoundHandle>, AudioError> {
        self.start_gated_sound(clip, id, settings, Arc::default())
    }
    pub(crate) fn start_gated_sound(
        &mut self,
        clip: &AudioClip,
        id: &AudioBusId,
        settings: VoiceSettings,
        gate: Arc<nara_app::CueStartGate>,
    ) -> Result<RoutedVoice<StaticSoundHandle>, AudioError> {
        let gain = self.voice_route(id).map_or(0., |(_, g)| g * settings.gain);
        let bus = self.sound_bus(id)?;
        let sound = clip.0.with_settings(
            StaticSoundSettings::new()
                .volume(decibels(settings.gain))
                .playback_rate(PlaybackRate(f64::from(settings.pitch)))
                .panning(Panning(settings.pan))
                .start_position(settings.start.as_secs_f64())
                .fade_in_tween((!settings.fade_in.is_zero()).then(|| tween(settings.fade_in)))
                .loop_region(loop_region(settings.looping)),
        );
        let config = VoiceConfig {
            priority: Some(settings.priority),
            gain: Some(gain),
            source: settings.source,
            fallback: settings.fallback,
            promotion: settings.promotion,
            stream: false,
            stems: 0,
            clock_mode: settings.clock_mode,
            occlusion: settings
                .clock_mode
                .map(|_| settings.occlusion.unwrap_or(OcclusionLowPass::BYPASSED)),
            spatial_sends: settings.clock_mode.map(|_| settings.spatial_sends),
        };
        let voice = bus
            .voices
            .play_gated(|| sound, config, gate)
            .map_err(|error| match error {
                VoiceError::Output(error) => error,
                VoiceError::SoundLimitReached => AudioError::SoundCapacity(id.clone()),
                VoiceError::IntoSoundError(()) => AudioError::SoundInitialization(id.clone()),
            })?;
        self.track_static_pcm(voice.activity(), [clip]);
        Ok(voice)
    }
}

impl AudioBus {
    pub(crate) fn play_music<D: SoundData>(
        &mut self,
        data: impl FnOnce() -> D,
        stems: usize,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play_prepared(
            data,
            VoiceConfig {
                clock_mode: Some(AudioClockMode::Realtime),
                stems,
                ..Default::default()
            },
        )
    }
    pub(crate) fn play_stream<D: SoundData<Error = crate::AudioStreamError>>(
        &mut self,
        data: D,
        gain: f32,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.play_reserved_stream(data, gain, None)
    }
    pub(crate) fn play_reserved_stream<D: SoundData<Error = crate::AudioStreamError>>(
        &mut self,
        data: D,
        gain: f32,
        lease: Option<Arc<()>>,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play_classified(
            || data,
            VoiceConfig {
                stream: true,
                gain: Some(gain),
                ..Default::default()
            },
            Arc::default(),
            lease,
            crate::AudioStreamError::rejection,
        )
    }
    #[cfg(test)]
    pub(crate) fn play<D: SoundData>(
        &mut self,
        data: D,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play(data, VoiceConfig::default())
    }

    pub(crate) fn play_ecs_stream<D: SoundData>(
        &mut self,
        data: D,
        clock_mode: AudioClockMode,
        priority: u8,
        gain: f32,
        lease: Option<Arc<()>>,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play_classified(
            || data,
            VoiceConfig {
                clock_mode: Some(clock_mode),
                gain: Some(gain),
                stream: true,
                priority: Some(priority),
                ..VoiceConfig::default()
            },
            Arc::default(),
            lease,
            |_| crate::VoiceDecisionReason::SoundPreparationFailed,
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct VoiceSettings {
    pub(crate) source: Option<crate::AudioSourceKey>,
    pub(crate) fallback: Option<crate::VoiceAdmissionOutcome>,
    pub(crate) promotion: bool,
    pub(crate) gain: f32,
    pub(crate) pitch: f32,
    pub(crate) pan: f32,
    pub(crate) looping: bool,
    pub(crate) priority: u8,
    pub(crate) clock_mode: Option<AudioClockMode>,
    pub(crate) occlusion: Option<OcclusionLowPass>,
    pub(crate) spatial_sends: SpatialSendLevels,
    pub(crate) start: Duration,
    pub(crate) fade_in: Duration,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            gain: 1.0,
            source: None,
            fallback: None,
            promotion: false,
            pitch: 1.0,
            pan: 0.0,
            looping: false,
            priority: 0,
            clock_mode: None,
            occlusion: None,
            spatial_sends: SpatialSendLevels::default(),
            start: Duration::ZERO,
            fade_in: Duration::ZERO,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct SpatialSend {
    pub(crate) revision: u64,
    pub(crate) level: f32,
}

pub(crate) type SpatialSendLevels = [SpatialSend; MAX_SEND_TRACKS];

pub(crate) fn validate_volume(volume: f32) -> Result<(), AudioError> {
    if (0.0..=2.0).contains(&volume) {
        Ok(())
    } else {
        Err(AudioError::InvalidVolume)
    }
}

pub(crate) fn validate_pitch(pitch: f32) -> Result<(), AudioError> {
    if (MIN_PITCH..=MAX_PITCH).contains(&pitch) {
        Ok(())
    } else {
        Err(AudioError::InvalidPitch)
    }
}

pub(crate) const MIN_PITCH: f32 = 0.25;
pub(crate) const MAX_PITCH: f32 = 4.0;

pub(crate) fn decibels(volume: f32) -> Decibels {
    if volume > 0.0 {
        Decibels(20.0 * volume.log10())
    } else {
        Decibels::SILENCE
    }
}

pub(crate) fn loop_region(looping: bool) -> Option<Region> {
    looping.then(|| Region::from(..))
}

pub(crate) fn tween(duration: Duration) -> Tween {
    Tween {
        duration,
        ..Default::default()
    }
}
