use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use kira::{
    Decibels, Easing, Frame, Tween, Tweenable,
    info::Info,
    sound::{PlaybackState, Sound, SoundData},
};

use super::{AudioStreamError, StreamDecoder, StreamSettings};

pub(super) struct StreamSoundData {
    pub(super) decoder: StreamDecoder,
    pub(super) settings: StreamSettings,
}

pub(super) struct StreamSoundHandle(Arc<Shared>);

impl StreamSoundHandle {
    pub(super) fn position(&self) -> f64 {
        f64::from_bits(self.0.position.load(Ordering::Relaxed))
    }

    pub(super) fn state(&self) -> PlaybackState {
        if self.0.finished.load(Ordering::Relaxed) {
            PlaybackState::Stopped
        } else {
            PlaybackState::Playing
        }
    }

    pub(super) fn stop(&mut self, fade: Tween) {
        *lock(&self.0.stop) = Some(fade);
    }

    pub(super) fn pop_error(&mut self) -> Option<AudioStreamError> {
        lock(&self.0.error).take()
    }
}

#[derive(Default)]
struct Shared {
    position: AtomicU64,
    finished: AtomicBool,
    stop: Mutex<Option<Tween>>,
    error: Mutex<Option<AudioStreamError>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SoundData for StreamSoundData {
    type Error = AudioStreamError;
    type Handle = StreamSoundHandle;

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        let rate = f64::from(self.decoder.info().sample_rate);
        let position = self.settings.start as f64;
        let shared = Arc::new(Shared {
            position: AtomicU64::new((position / rate).to_bits()),
            ..Default::default()
        });
        let end = self
            .settings
            .loop_region
            .as_ref()
            .map_or(self.decoder.info().frames, |region| region.end);
        let mut window = PacketWindow::new(self.decoder);
        window.sample(self.settings.start)?;
        let sound = StreamSound {
            window,
            samples: None,
            position,
            rate,
            end,
            loop_start: self.settings.loop_region.map(|region| region.start),
            gain: self.settings.volume.as_amplitude(),
            fade_in: self.settings.fade_in.as_secs_f64(),
            elapsed: 0.0,
            fade_out: None,
            shared: Arc::clone(&shared),
        };
        Ok((Box::new(sound), StreamSoundHandle(shared)))
    }
}

struct PacketWindow {
    decoder: StreamDecoder,
    previous: Packet,
    current: Packet,
    #[cfg(test)]
    seeks: usize,
}

#[derive(Default)]
struct Packet {
    frames: Vec<Frame>,
    start: usize,
}

impl Packet {
    fn sample(&self, index: usize) -> Option<Frame> {
        self.frames.get(index.checked_sub(self.start)?).copied()
    }
}

impl PacketWindow {
    fn new(decoder: StreamDecoder) -> Self {
        Self {
            decoder,
            previous: Packet::default(),
            current: Packet::default(),
            #[cfg(test)]
            seeks: 0,
        }
    }

    fn sample(&mut self, index: usize) -> Result<Frame, AudioStreamError> {
        if let Some(sample) = self.previous.sample(index) {
            return Ok(sample);
        }
        if self.current.frames.is_empty() || index < self.current.start {
            self.previous = Packet::default();
            self.current = Packet::default();
            #[cfg(test)]
            {
                self.seeks += 1;
            }
            self.current.start = self.decoder.seek_packet(index)?;
            self.current.frames = self.decoder.decode_chunk()?;
        }
        loop {
            if let Some(sample) = self.current.sample(index) {
                return Ok(sample);
            }
            self.previous = std::mem::take(&mut self.current);
            self.current = Packet {
                start: self.previous.start + self.previous.frames.len(),
                frames: self.decoder.decode_chunk()?,
            };
        }
    }
}

struct StreamSound {
    window: PacketWindow,
    samples: Option<(usize, Frame, Frame)>,
    position: f64,
    rate: f64,
    end: usize,
    loop_start: Option<usize>,
    gain: f32,
    fade_in: f64,
    elapsed: f64,
    fade_out: Option<FadeOut>,
    shared: Arc<Shared>,
}

struct FadeOut {
    start: f64,
    gain: f32,
    tween: Tween,
}

impl StreamSound {
    fn sample(&mut self) -> Result<Frame, AudioStreamError> {
        let index = self.position as usize;
        let (current, next) = match self.samples {
            Some((cached, current, next)) if cached == index => (current, next),
            _ => {
                let current = self.window.sample(index)?;
                let next = if index + 1 < self.end {
                    self.window.sample(index + 1)?
                } else if let Some(loop_start) = self.loop_start {
                    self.window.sample(loop_start)?
                } else {
                    current
                };
                self.samples = Some((index, current, next));
                (current, next)
            }
        };
        let t = (self.position - index as f64) as f32;
        Ok(current * (1.0 - t) + next * t)
    }

    fn gain(&self) -> f32 {
        if let Some(fade) = &self.fade_out {
            let fraction =
                ((self.elapsed - fade.start) / fade.tween.duration.as_secs_f64()).clamp(0.0, 1.0);
            let amount = match fade.tween.easing {
                Easing::InPowi(power) => fraction.powi(power),
                _ => fraction,
            };
            return fade.gain
                * Decibels::interpolate(Decibels::IDENTITY, Decibels::SILENCE, amount)
                    .as_amplitude();
        }
        let fade_in = if self.elapsed < self.fade_in {
            let fraction = 1.0 - (1.0 - self.elapsed / self.fade_in).powi(4);
            Decibels::interpolate(Decibels::SILENCE, Decibels::IDENTITY, fraction).as_amplitude()
        } else {
            1.0
        };
        self.gain * fade_in
    }
}

impl Sound for StreamSound {
    fn on_start_processing(&mut self) {
        if let Some(fade) = lock(&self.shared.stop).take() {
            if fade.duration.is_zero() {
                self.shared.finished.store(true, Ordering::Relaxed);
            } else {
                self.fade_out = Some(FadeOut {
                    start: self.elapsed,
                    gain: self.gain(),
                    tween: fade,
                });
            }
        }
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, _: &Info) {
        for frame in out {
            *frame = Frame::ZERO;
            if self.finished() {
                continue;
            }
            match self.sample() {
                Ok(sample) => *frame = sample * self.gain(),
                Err(error) => {
                    *lock(&self.shared.error) = Some(error);
                    self.window
                        .decoder
                        .failure_flag()
                        .store(true, Ordering::Relaxed);
                    self.shared.finished.store(true, Ordering::Relaxed);
                    continue;
                }
            }
            self.elapsed += dt;
            self.position += dt * self.rate;
            if self.position >= self.end as f64 {
                if let Some(start) = self.loop_start {
                    self.position = start as f64
                        + (self.position - self.end as f64) % (self.end - start) as f64;
                } else {
                    self.position = self.end as f64;
                    self.shared.finished.store(true, Ordering::Relaxed);
                }
            }
            if self
                .fade_out
                .as_ref()
                .is_some_and(|fade| self.elapsed - fade.start >= fade.tween.duration.as_secs_f64())
            {
                self.shared.finished.store(true, Ordering::Relaxed);
            }
        }
        self.shared
            .position
            .store((self.position / self.rate).to_bits(), Ordering::Relaxed);
    }

    fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::Relaxed)
    }
}

impl Drop for StreamSound {
    fn drop(&mut self) {
        self.shared.finished.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::{
        AudioBusId, AudioBusMeter, AudioMixer, AudioStream, AudioStreamSettings, cook_audio,
        stream::test_ogg::{fixture, pages, update_crc},
    };

    use super::*;

    #[test]
    fn cooperative_vorbis_is_bounded_and_loops_through_the_mixer() {
        let stream = AudioStream::from_cooked(cook_audio(&fixture()).unwrap()).unwrap();
        let open = || StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let mut window = PacketWindow::new(open());
        for index in 0..stream.info.frames {
            window.sample(index).unwrap();
            for packet in [&window.current, &window.previous] {
                assert!(packet.frames.capacity() <= super::super::decode::MAX_PACKET_FRAMES);
            }
        }

        let ms = Duration::from_millis;
        let mut mixer = AudioMixer::mock().unwrap();
        let mut voice = mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play(StreamSoundData {
                decoder: open(),
                settings: AudioStreamSettings {
                    start_position: ms(2100),
                    loop_region: Some(ms(2200)..ms(2300)),
                    ..Default::default()
                }
                .resolve(stream.info)
                .unwrap(),
            })
            .unwrap();
        let position = |voice: &StreamSoundHandle| Duration::from_secs_f64(voice.position());
        mixer.advance_mock(ms(250));
        assert!(position(&voice.handle).abs_diff(ms(2250)) < ms(1));
        assert!(mixer.meter_snapshot()[&AudioBusId::BGM].peak_left > 0.01);
        mixer.pause_bus(&AudioBusId::BGM).unwrap();
        let paused = position(&voice.handle);
        mixer.advance_mock(ms(350));
        assert_eq!(position(&voice.handle), paused);
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::BGM],
            AudioBusMeter::default()
        );
        mixer.resume_bus(&AudioBusId::BGM).unwrap();
        mixer.advance_mock(ms(75));
        assert!(position(&voice.handle).abs_diff(ms(2225)) < ms(1));
        voice.handle.stop(crate::mixer::tween(Duration::ZERO));
        mixer.advance_mock(ms(1));
        assert_eq!(voice.handle.state(), PlaybackState::Stopped);
        assert!(voice.handle.pop_error().is_none());

        let mut tail = mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play(StreamSoundData {
                decoder: open(),
                settings: AudioStreamSettings {
                    start_position: ms(2950),
                    ..Default::default()
                }
                .resolve(stream.info)
                .unwrap(),
            })
            .unwrap();
        mixer.advance_mock(ms(100));
        assert_eq!(tail.handle.state(), PlaybackState::Stopped);
        assert_eq!(position(&tail.handle), stream.duration());
        assert!(tail.handle.pop_error().is_none());
    }

    #[test]
    fn first_packet_error_leaves_the_previous_bgm_playing() {
        let bytes = fixture();
        let original = AudioStream::from_bytes(bytes.clone()).unwrap();
        let mut pages: Vec<_> = pages(&bytes).into_iter().map(<[u8]>::to_vec).collect();
        let setup = &mut pages[1];
        let body = 27 + usize::from(setup[26]);
        let framing_bit = (setup.len() - 1) * 8 + setup.last().unwrap().ilog2() as usize;
        let mode_count = framing_bit - 41 - 6;
        let mut set_bit = |bit: usize, value: bool| {
            let byte = bit / 8;
            if setup.len() <= byte {
                setup.resize(byte + 1, 0);
            }
            let mask = 1 << (bit % 8);
            setup[byte] = (setup[byte] & !mask) | if value { mask } else { 0 };
        };
        // The fixture has one short-block mode encoded as 41 zero bits. Declare three
        // identical modes so that one of the four mode numbers is invalid.
        set_bit(mode_count + 1, true);
        set_bit(framing_bit, false);
        set_bit(framing_bit + 2 * 41, true);
        setup[body - 1] += 10;
        update_crc(setup);

        let first_audio = &mut pages[2];
        let second_packet = 27 + usize::from(first_audio[26]) + usize::from(first_audio[27]);
        first_audio[second_packet] = 0b110;
        update_crc(first_audio);
        let corrupt = AudioStream::from_bytes(pages.concat()).unwrap();
        assert_eq!(corrupt.format(), original.format());
        assert_eq!(corrupt.sample_rate(), original.sample_rate());
        assert!(corrupt.duration() > Duration::from_secs(2));
        let decoder = StreamDecoder::open(corrupt.source.open().unwrap()).unwrap();
        assert!(matches!(
            StreamSoundData {
                decoder,
                settings: AudioStreamSettings::default()
                    .resolve(corrupt.info)
                    .unwrap(),
            }
            .into_sound(),
            Err(AudioStreamError::Decode(_))
        ));

        let mut mixer = AudioMixer::mock().unwrap();
        let settings = AudioStreamSettings {
            start_position: Duration::from_millis(2_100),
            ..Default::default()
        };
        mixer
            .crossfade_bgm(&original, settings, Duration::ZERO)
            .unwrap();
        let original_position = mixer.bgm_playback().unwrap().position();
        assert!(
            mixer
                .crossfade_bgm(&corrupt, AudioStreamSettings::default(), Duration::ZERO)
                .is_err()
        );
        assert_eq!(
            mixer.bgm_playback().unwrap().state(),
            crate::PlaybackState::Playing
        );
        for _ in 0..100 {
            mixer.advance_mock(Duration::from_millis(1));
            if mixer.bgm_playback().unwrap().position() > original_position {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("previous BGM did not advance");
    }

    #[test]
    fn short_loop_across_adjacent_packets_needs_no_steady_state_seeks() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let mut window =
            PacketWindow::new(StreamDecoder::open(stream.source.open().unwrap()).unwrap());
        let mut end = 17_000;
        window.sample(end).unwrap();
        end = window.current.start + window.current.frames.len();
        let mut sound = StreamSound {
            window,
            samples: None,
            position: (end - 2) as f64,
            rate: f64::from(stream.sample_rate()),
            end: end + 2,
            loop_start: Some(end - 2),
            gain: 1.0,
            fade_in: 0.0,
            elapsed: 0.0,
            fade_out: None,
            shared: Arc::default(),
        };
        let seeks = sound.window.seeks;
        for _ in 0..64 {
            for frame in end - 2..end + 2 {
                sound.position = frame as f64 + 0.5;
                assert!(sound.sample().unwrap().left.is_finite());
            }
        }
        assert_eq!(sound.window.seeks, seeks);
    }

    #[test]
    fn repeated_stop_and_rapid_crossfade_never_raise_outgoing_gain() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let make = |fade_in| StreamSound {
            window: PacketWindow::new(StreamDecoder::open(stream.source.open().unwrap()).unwrap()),
            samples: None,
            position: 0.0,
            rate: f64::from(stream.sample_rate()),
            end: stream.info.frames,
            loop_start: None,
            gain: 1.0,
            fade_in,
            elapsed: 0.0,
            fade_out: None,
            shared: Arc::default(),
        };
        let mut a = make(0.0);
        let mut b = make(1.0);
        let mut c = make(1.0);
        let stop = |sound: &mut StreamSound| {
            let before = sound.gain();
            StreamSoundHandle(Arc::clone(&sound.shared)).stop(Tween {
                easing: Easing::InPowi(4),
                ..crate::mixer::tween(Duration::from_secs(1))
            });
            sound.on_start_processing();
            assert_eq!(sound.gain(), before);
        };
        stop(&mut a);
        for frame in 0..1_100 {
            if frame == 50 {
                stop(&mut b);
            }
            if frame == 90 {
                stop(&mut a);
                stop(&mut b);
            }
            for sound in [&mut a, &mut b, &mut c] {
                let before = sound.gain();
                sound.elapsed += 0.001;
                if sound.fade_out.is_some() {
                    assert!(sound.gain() <= before);
                } else {
                    assert!(sound.gain() >= before);
                }
            }
        }
        assert_eq!(a.gain(), 0.0);
        assert_eq!(b.gain(), 0.0);
        assert_eq!(c.gain(), 1.0);
    }
}
