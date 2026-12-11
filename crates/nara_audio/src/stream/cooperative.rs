use kira::Frame;

use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use super::transport::cubic_sample;
use super::{
    AudioStreamError, StreamDecoder,
    transport::{DecodeFailure, ReadRange, SampleWindow, Shared},
};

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
            self.seek(index)?;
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

    fn seek(&mut self, index: usize) -> Result<(), AudioStreamError> {
        #[cfg(test)]
        {
            self.seeks += 1;
        }
        self.previous = Packet::default();
        self.current = Packet {
            start: self.decoder.seek_packet(index)?,
            frames: self.decoder.decode_chunk()?,
        };
        Ok(())
    }
}

pub(super) struct DecodedWindow {
    packets: PacketWindow,
    range: ReadRange,
    seek_pending: bool,
}

impl DecodedWindow {
    pub(super) fn new(decoder: StreamDecoder, range: ReadRange) -> Result<Self, AudioStreamError> {
        let mut packets = PacketWindow::new(decoder);
        packets.sample(range.start)?;
        Ok(Self {
            packets,
            range,
            seek_pending: false,
        })
    }

    pub(super) fn reset(&mut self, range: ReadRange) {
        self.range = range;
        self.seek_pending = true;
    }

    pub(super) fn frame(&mut self, offset: u64) -> Result<Option<Frame>, AudioStreamError> {
        let Some(index) = self.range.frame(offset) else {
            return Ok(None);
        };
        if std::mem::take(&mut self.seek_pending)
            && self.packets.current.sample(index).is_none()
            && self.packets.previous.sample(index).is_none()
        {
            self.packets.seek(index)?;
        }
        self.packets.sample(index).map(Some)
    }
}

pub(super) struct CooperativeWindow {
    decoded: DecodedWindow,
    #[cfg(target_arch = "wasm32")]
    samples: Option<(u64, Frame, Frame)>,
    #[cfg(not(target_arch = "wasm32"))]
    samples: [Option<(u64, Frame)>; 4],
}

impl SampleWindow for CooperativeWindow {
    fn new(
        decoder: StreamDecoder,
        range: ReadRange,
        _: &Arc<Shared>,
    ) -> Result<Self, AudioStreamError> {
        Ok(Self {
            decoded: DecodedWindow::new(decoder, range)?,
            samples: Default::default(),
        })
    }

    fn reset(&mut self, range: ReadRange) {
        self.decoded.reset(range);
        self.samples = Default::default();
    }

    #[cfg(target_arch = "wasm32")]
    fn sample(&mut self, offset: u64, fraction: f32) -> Result<Option<Frame>, DecodeFailure> {
        let (current, next) = match self.samples {
            Some((cached, current, next)) if cached == offset => (current, next),
            _ => {
                let Some(current) = self.decoded.frame(offset)? else {
                    return Ok(None);
                };
                let next = self.decoded.frame(offset + 1)?.unwrap_or(current);
                self.samples = Some((offset, current, next));
                (current, next)
            }
        };
        Ok(Some(current * (1.0 - fraction) + next * fraction))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sample(&mut self, offset: u64, fraction: f32) -> Result<Option<Frame>, DecodeFailure> {
        cubic_sample(self.decoded.range, offset, fraction, |index| {
            let slot = &mut self.samples[(index % 4) as usize];
            if let Some((cached, frame)) = *slot
                && cached == index
            {
                return Ok(Some(frame));
            }
            let frame = self.decoded.frame(index)?;
            *slot = frame.map(|frame| (index, frame));
            Ok(frame)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kira::{
        Decibels, Easing, PlaybackRate, Tween,
        info::MockInfoBuilder,
        sound::{Sound, SoundData},
    };

    use crate::{
        AudioBusId, AudioBusMeter, AudioMixer, AudioStream, AudioStreamOptions,
        AudioStreamSettings, PlaybackState, cook_audio,
        mixer::tween,
        stream::{
            test_ogg::{fixture, pages, update_crc},
            transport::{StreamSound, StreamSoundData as WindowSoundData, StreamSoundHandle},
        },
    };

    use super::*;

    type StreamSoundData = WindowSoundData<CooperativeWindow>;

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
            .play(StreamSoundData::new(
                open(),
                AudioStreamSettings {
                    start_position: ms(2100),
                    loop_region: Some(ms(2200)..ms(2300)),
                    ..Default::default()
                }
                .resolve(stream.info)
                .unwrap(),
            ))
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
            .play(StreamSoundData::new(
                open(),
                AudioStreamSettings {
                    start_position: ms(2950),
                    ..Default::default()
                }
                .resolve(stream.info)
                .unwrap(),
            ))
            .unwrap();
        mixer.advance_mock(ms(100));
        assert_eq!(tail.handle.state(), PlaybackState::Finished);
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
            StreamSoundData::new(
                decoder,
                AudioStreamSettings::default()
                    .resolve(corrupt.info)
                    .unwrap(),
            )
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
        mixer.advance_mock(Duration::from_millis(1));
        assert!(mixer.bgm_playback().unwrap().position() > original_position);
    }

    #[test]
    fn short_loop_across_adjacent_packets_needs_no_steady_state_seeks() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let mut window =
            PacketWindow::new(StreamDecoder::open(stream.source.open().unwrap()).unwrap());
        let mut end = 17_000;
        window.sample(end).unwrap();
        end = window.current.start + window.current.frames.len();
        let mut window = CooperativeWindow {
            decoded: DecodedWindow {
                packets: window,
                range: ReadRange {
                    start: end - 2,
                    end: end + 2,
                    loop_start: Some(end - 2),
                },
                seek_pending: false,
            },
            samples: Default::default(),
        };
        let seeks = window.decoded.packets.seeks;
        for offset in 0..64 * 4 {
            assert!(
                window
                    .sample(offset, 0.5)
                    .unwrap()
                    .unwrap()
                    .left
                    .is_finite()
            );
        }
        assert_eq!(window.decoded.packets.seeks, seeks);
    }

    #[test]
    fn repeated_stop_and_rapid_crossfade_never_raise_outgoing_gain() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let make = |fade_in| {
            let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
            let mut settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
            settings.fade_in = Duration::from_secs(fade_in);
            StreamSoundData::new(decoder, settings)
                .into_stream()
                .unwrap()
        };
        let (mut a, mut a_handle) = make(0);
        let (mut b, mut b_handle) = make(1);
        let (mut c, _c_handle) = make(1);
        let stop = |sound: &mut StreamSound<CooperativeWindow>, handle: &mut StreamSoundHandle| {
            let before = sound.gain();
            handle.stop(Tween {
                easing: Easing::InPowi(4),
                ..tween(Duration::from_secs(1))
            });
            sound.on_start_processing();
            assert_eq!(sound.gain(), before);
        };
        let info = MockInfoBuilder::new().build();
        stop(&mut a, &mut a_handle);
        for frame in 0..1_100 {
            if frame == 50 {
                stop(&mut b, &mut b_handle);
            }
            if frame == 90 {
                stop(&mut a, &mut a_handle);
                stop(&mut b, &mut b_handle);
            }
            for (sound, fading) in [(&mut a, true), (&mut b, frame >= 50), (&mut c, false)] {
                let before = sound.gain();
                sound.process_one(0.001, &info);
                if fading {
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

    #[test]
    fn cooperative_controls_seek_while_paused_and_tween_on_the_voice_clock() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let ms = Duration::from_millis;
        let settings = AudioStreamSettings {
            start_position: ms(2100),
            loop_region: Some(ms(2100)..ms(2500)),
            ..Default::default()
        }
        .resolve(stream.info)
        .unwrap()
        .with_options(AudioStreamOptions {
            pitch: 2.0,
            paused: true,
        })
        .unwrap();
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let mut mixer = AudioMixer::mock().unwrap();
        let mut voice = mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play(StreamSoundData::new(decoder, settings))
            .unwrap()
            .handle;

        assert_eq!(voice.state(), PlaybackState::Paused);
        assert_eq!(Duration::from_secs_f64(voice.position()), ms(2100));
        voice.seek_to(17_200);
        voice.set_pitch(PlaybackRate(0.5), tween(ms(40)));
        mixer.advance_mock(ms(100));
        assert_eq!(Duration::from_secs_f64(voice.position()), ms(2150));
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::BGM],
            AudioBusMeter::default()
        );

        voice.set_paused(false);
        mixer.advance_mock(ms(40));
        assert!(Duration::from_secs_f64(voice.position()).abs_diff(ms(2200)) < ms(1));
        assert!(mixer.meter_snapshot()[&AudioBusId::BGM].peak_left > 0.01);
        voice.set_volume(Decibels::SILENCE, tween(ms(20)));
        mixer.advance_mock(ms(40));
        assert!(Duration::from_secs_f64(voice.position()).abs_diff(ms(2220)) < ms(1));
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::BGM],
            AudioBusMeter::default()
        );
        assert!(voice.pop_error().is_none());
    }
}
