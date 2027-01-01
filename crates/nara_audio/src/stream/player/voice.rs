use super::*;
use crate::mixer::{validate_pitch, validate_volume};
use crate::stream::{AudioStreamOptions, AudioStreamSettings, probe_decoder, start_stream};
use kira::Tween;

impl From<&AudioStreamPlayer> for Controls {
    fn from(player: &AudioStreamPlayer) -> Self {
        Self {
            volume: player.volume,
            pitch: player.pitch,
            looping: player.looping,
            paused: player.paused,
            priority: player.priority,
            clock_mode: player.clock_mode,
        }
    }
}
pub(super) fn rejection(error: &AudioError) -> crate::VoiceDecisionReason {
    match error {
        AudioError::Stream(e) => e.rejection(),
        AudioError::SoundCapacity(_) => crate::VoiceDecisionReason::DecoderLimit,
        AudioError::ClipLoadFailed(_) => crate::VoiceDecisionReason::StreamOpenFailed,
        _ => crate::VoiceDecisionReason::InvalidStreamSettings,
    }
}
impl PreparedStream {
    pub(super) fn prepare(
        source: &StreamSource,
        expected: Option<crate::stream::StreamInfo>,
        controls: Controls,
        mut output: (crate::AudioOutput, crate::stream::PcmPump),
        lease: Arc<()>,
    ) -> Result<Self, AudioError> {
        output.1.reservation = Some(lease.clone());
        use kira::sound::SoundData;
        let decoder = probe_decoder(source, expected)?;
        let mut settings = AudioStreamSettings {
            volume: controls.volume,
            ..AudioStreamSettings::default()
        }
        .resolve(decoder.info())?
        .with_options(AudioStreamOptions {
            pitch: controls.pitch,
            paused: controls.paused,
        })?;
        settings.loop_region = controls.looping.then_some(0..decoder.info().frames);
        let info = decoder.info();
        let (sound, handle) =
            crate::stream::StreamSoundData::new(decoder, settings.clone(), output).into_sound()?;
        Ok(Self {
            lease,
            input: crate::stream::StreamInput::Ready(info, sound, handle),
            settings,
        })
    }
}
impl PlayerVoice {
    pub(super) fn start(
        player: &AudioStreamPlayer,
        prepared: PreparedStream,
        mixer: &mut AudioMixer,
    ) -> Result<Self, AudioError> {
        let latest = Controls::from(player);
        validate_volume(latest.volume)
            .and_then(|()| validate_pitch(latest.pitch))
            .inspect_err(|e| mixer.rejected(&player.bus, rejection(e)))?;
        let PreparedStream {
            mut input,
            mut settings,
            lease,
        } = prepared;
        if let crate::stream::StreamInput::Ready(info, sound, handle) = &mut input {
            let immediate = crate::stream::tween(Duration::ZERO);
            handle.set_volume(crate::stream::decibels(latest.volume), immediate);
            handle.set_pitch(kira::PlaybackRate(f64::from(latest.pitch)), immediate);
            handle.set_paused(latest.paused);
            if latest.looping != settings.loop_region.is_some() {
                handle.set_looping(latest.looping);
            }
            // Apply the command readers before the sound enters the render ring.
            sound.on_start_processing();
            settings.volume = latest.volume;
            settings.pitch = latest.pitch;
            settings.paused = latest.paused;
            settings.loop_region = latest.looping.then_some(0..info.frames);
        }
        let output = (mixer.backend.stream_output(), mixer.pump.clone());
        let gain = latest.volume * mixer.voice_route(&player.bus).map_or(0., |(_, g)| g);
        let route = mixer.sound_bus(&player.bus)?;
        let playback = start_stream(input, &player.bus, settings, output, |data| {
            route.play_ecs_stream(data, latest.clock_mode, latest.priority, gain, Some(lease))
        })?;
        Ok(Self {
            playback,
            controls: latest,
        })
    }

    pub(super) fn update(&mut self, mut controls: Controls) -> Result<(), AudioError> {
        if controls == self.controls {
            return Ok(());
        }
        let volume = validate_volume(controls.volume);
        let pitch = validate_pitch(controls.pitch);
        if volume.is_err() {
            controls.volume = self.controls.volume;
        }
        if pitch.is_err() {
            controls.pitch = self.controls.pitch;
        }
        let duration = Tween::default().duration;
        if controls.volume != self.controls.volume {
            self.playback.set_volume(controls.volume, duration)?;
        }
        if controls.pitch != self.controls.pitch {
            self.playback.set_pitch(controls.pitch, duration)?;
        }
        if controls.looping != self.controls.looping {
            self.playback.loop_region = controls.looping.then_some(0..self.playback.frames);
            self.playback.voice.handle.set_looping(controls.looping);
        }
        if controls.paused != self.controls.paused {
            self.playback.set_paused(controls.paused);
        }
        if controls.priority != self.controls.priority {
            self.playback.voice.set_priority(controls.priority);
        }
        if controls.clock_mode != self.controls.clock_mode {
            self.playback.voice.set_clock_mode(controls.clock_mode);
        }
        self.controls = controls;
        volume.and(pitch)
    }
}
