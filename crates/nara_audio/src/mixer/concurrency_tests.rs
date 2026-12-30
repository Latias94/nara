use super::*;
use crate::{AudioStream, AudioStreamError, AudioStreamSettings};
use nara_core::{ReopenableBytes, SeekableRead};
use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Barrier, Mutex},
};

struct DelayedStream {
    bytes: Vec<u8>,
    entered: Barrier,
    release: Barrier,
    delay: AtomicBool,
}
impl ReopenableBytes for DelayedStream {
    fn byte_len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn open_reader(&self) -> io::Result<Box<dyn SeekableRead>> {
        if self.delay.swap(false, Ordering::AcqRel) {
            self.entered.wait();
            self.release.wait();
        }
        Ok(Box::new(io::Cursor::new(self.bytes.clone())))
    }
}
#[test]
fn delayed_decoder_releases_both_locks_and_revalidates_output_before_publish() {
    let source = Arc::new(DelayedStream {
        bytes: crate::stream::test_ogg::fixture(),
        entered: Barrier::new(2),
        release: Barrier::new(2),
        delay: false.into(),
    });
    let stream = AudioStream::from_reopenable(source.clone()).unwrap();
    let mut m = AudioMixer::mock().unwrap();
    let output = m.render.0.clone();
    let pool = m.pool.clone();
    source.delay.store(true, Ordering::Release);
    std::thread::scope(|scope| {
        let worker = scope
            .spawn(|| m.play_stream(&stream, &AudioBusId::SFX, AudioStreamSettings::default()));
        source.entered.wait();
        let unlocked = output.render.try_lock().is_ok() && pool.try_lock().is_ok();
        output.epoch.fetch_add(1, Ordering::Release);
        source.release.wait();
        assert!(unlocked);
        assert!(matches!(
            worker.join().unwrap(),
            Err(AudioError::OutputChanged)
        ));
    });
    assert_eq!(m.voice_totals().streaming, 0);
    assert_eq!(m.render_control().unwrap().outstanding_resources(), 0);
    let _voice = m
        .play_stream(&stream, &AudioBusId::SFX, AudioStreamSettings::default())
        .unwrap();
    assert_eq!(m.voice_totals().streaming, 1);
}

struct FailedDecoder(AudioStreamError);
impl SoundData for FailedDecoder {
    type Error = AudioStreamError;
    type Handle = ();
    fn into_sound(self) -> Result<(Box<dyn kira::sound::Sound>, ()), Self::Error> {
        Err(self.0)
    }
}
#[test]
fn failed_first_packet_and_worker_creation_release_reservations() {
    let mut m = AudioMixer::mock().unwrap();
    for error in [
        AudioStreamError::Decode("first packet".into()),
        AudioStreamError::DecoderThread(io::Error::other("spawn")),
    ] {
        let reason = error.rejection();
        let failed = m
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play_stream(FailedDecoder(error), 1.);
        assert!(matches!(failed, Err(VoiceError::IntoSoundError(_))));
        assert_eq!(m.voice_decisions().last().unwrap().reason, reason);
        assert_ne!(reason, crate::VoiceDecisionReason::DecoderLimit);
        assert_eq!(m.voice_totals().streaming, 0);
        assert_eq!(m.render_control().unwrap().outstanding_resources(), 0);
    }
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    assert!(
        m.play_stream(&stream, &AudioBusId::BGM, AudioStreamSettings::default())
            .is_ok()
    );
}
fn poison<T>(mutex: &Mutex<T>) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().expect("healthy epoch");
            panic!("injected poison");
        }))
        .is_err()
    );
}
#[test]
fn poisoned_control_or_admission_silences_only_its_output_epoch() {
    let clip = AudioClip::from_mono_f32(48000, &[0.3; 4096]).unwrap();
    for render in [false, true] {
        let mut m = AudioMixer::mock().unwrap();
        m.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
        if render {
            poison(&m.render.0.render);
        } else {
            poison(&m.pool);
        }
        assert!(matches!(
            m.play_one_shot(&clip, &AudioBusId::SFX),
            Err(AudioError::OutputQuarantined)
        ));
        assert!(!m.causal_snapshot().available);
        let mut pcm = [1.; 128];
        m.render_mock_pcm(&mut pcm);
        assert_eq!(pcm, [0.; 128]);
        assert!(matches!(m.sync_dsp(), Err(AudioError::OutputQuarantined)));
    }
}

#[test]
fn render_start_and_silent_cancel_do_not_take_control_locks_or_touch_heap() {
    use crate::test_allocations::{CallbackCounts, measure_callback};
    for cancel in [true, false] {
        let mut m = AudioMixer::mock().unwrap();
        let clip = AudioClip::from_mono_f32(48000, &[0.3; 512]).unwrap();
        let shot = m.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
        let gate = shot.gate();
        if cancel {
            assert!(gate.try_cancel());
        }
        let _control = m.render.0.render.lock().expect("render");
        let _pool = m.pool.lock().expect("pool");
        let renderer = m.backend.mock_renderer();
        let mut pcm = [0.; 128];
        let counts = measure_callback(|| {
            renderer.on_start_processing();
            renderer.process(&mut pcm, 2);
            renderer.on_start_processing();
        });
        assert_eq!(counts, CallbackCounts::default());
        assert_eq!(pcm.iter().any(|v| *v != 0.), !cancel);
        assert!(!gate.try_cancel());
    }
}

struct DropProbe {
    output: std::sync::Weak<OutputControl>,
    pool: admission::SharedPool,
    dropped: Arc<AtomicUsize>,
}
impl Drop for DropProbe {
    fn drop(&mut self) {
        let output = self.output.upgrade().expect("mixer alive");
        assert!(output.render.try_lock().is_ok());
        assert!(self.pool.try_lock().is_ok());
        self.dropped.fetch_add(1, Ordering::Release);
    }
}
impl SoundData for DropProbe {
    type Handle = ();
    type Error = ();
    fn into_sound(self) -> Result<(Box<dyn kira::sound::Sound>, ()), ()> {
        Ok((Box::new(self), ()))
    }
}
impl kira::sound::Sound for DropProbe {
    fn finished(&self) -> bool {
        true
    }
    fn process(&mut self, _: &mut [Frame], _: f64, _: &Info<'_>) {}
}
#[test]
fn rejected_and_retired_sounds_drop_after_unlock() {
    let mut m = AudioMixer::mock().unwrap();
    let dropped = Arc::new(AtomicUsize::new(0));
    for stale in [true, false] {
        let probe = DropProbe {
            output: Arc::downgrade(&m.render.0),
            pool: m.pool.clone(),
            dropped: dropped.clone(),
        };
        let result = m.sound_bus(&AudioBusId::BGM).unwrap().play_music(
            || {
                if stale {
                    probe
                        .output
                        .upgrade()
                        .unwrap()
                        .epoch
                        .fetch_add(1, Ordering::Release);
                }
                probe
            },
            1,
        );
        assert_eq!(result.is_err(), stale);
        if !stale {
            m.render_mock_pcm(&mut [0.; 256]);
        }
        assert_eq!(dropped.load(Ordering::Acquire), if stale { 1 } else { 2 });
    }
}
