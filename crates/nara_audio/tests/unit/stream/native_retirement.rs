use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::mpsc,
    time::Duration,
};

use kira::{Tween, sound::Sound};
use symphonia::core::io::MediaSource;

use super::*;
use crate::{
    AudioStreamSettings, PlaybackState,
    stream::{test_ogg, transport::StreamSoundData},
};

struct TrackedSource {
    bytes: Cursor<Vec<u8>>,
    dropped: mpsc::Sender<thread::ThreadId>,
    panic_off_thread: Option<thread::ThreadId>,
    release: Option<Mutex<mpsc::Receiver<()>>>,
}

impl Read for TrackedSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.bytes.read(buffer)
    }
}

impl Seek for TrackedSource {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        assert!(
            self.panic_off_thread
                .is_none_or(|owner| owner == thread::current().id()),
            "injected decoder seek panic"
        );
        self.bytes.seek(position)
    }
}

impl MediaSource for TrackedSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.bytes.get_ref().len() as u64)
    }
}

impl Drop for TrackedSource {
    fn drop(&mut self) {
        let _ = self.dropped.send(thread::current().id());
        if let Some(rx) = &mut self.release {
            let _ = rx.get_mut().unwrap().recv_timeout(Duration::from_secs(5));
        }
    }
}

#[test]
fn stop_and_drop_release_the_media_source_on_the_decoder_thread() {
    for stop in [true, false] {
        let (dropped, retired) = mpsc::channel();
        let decoder = StreamDecoder::open(Box::new(TrackedSource {
            bytes: Cursor::new(test_ogg::fixture()),
            dropped,
            release: None,
            panic_off_thread: None,
        }))
        .unwrap();
        let mut settings = AudioStreamSettings::default()
            .resolve(decoder.info())
            .unwrap();
        settings.paused = true;
        let (mut sound, mut handle) = StreamSoundData::<NativeWindow>::new(decoder, settings)
            .into_stream()
            .unwrap();
        if stop {
            handle.stop(Tween::default());
            sound.on_start_processing();
            assert_eq!(handle.state(), PlaybackState::Stopped);
            assert_ne!(
                retired.recv_timeout(Duration::from_secs(3)).unwrap(),
                thread::current().id()
            );
            assert!(sound.finished());
        } else {
            drop(sound);
            assert_ne!(
                retired.recv_timeout(Duration::from_secs(3)).unwrap(),
                thread::current().id()
            );
        }
    }
}

#[test]
fn decoder_panic_survives_a_subsequent_seek() {
    use kira::{Frame, info::MockInfoBuilder};
    use std::time::Instant;

    let (dropped, retired) = mpsc::channel();
    let decoder = StreamDecoder::open(Box::new(TrackedSource {
        bytes: Cursor::new(test_ogg::fixture()),
        dropped,
        release: None,
        panic_off_thread: Some(thread::current().id()),
    }))
    .unwrap();
    let last_frame = decoder.info().frames - 1;
    let settings = AudioStreamSettings::default()
        .resolve(decoder.info())
        .unwrap();
    let (mut sound, mut handle) = StreamSoundData::<NativeWindow>::new(decoder, settings)
        .into_stream()
        .unwrap();
    handle.seek_to(last_frame);
    sound.on_start_processing();
    assert_ne!(
        retired.recv_timeout(Duration::from_secs(3)).unwrap(),
        thread::current().id()
    );

    handle.seek_to(0);
    sound.on_start_processing();
    let info = MockInfoBuilder::new().build();
    let mut out = [Frame::ZERO; 16];
    let deadline = Instant::now() + Duration::from_secs(3);
    while handle.state() == PlaybackState::Playing {
        assert!(Instant::now() < deadline, "decoder panic was not reported");
        sound.process(&mut out, 1.0 / 8_000.0, &info);
        thread::yield_now();
    }
    assert!(sound.finished());
    assert_eq!(handle.state(), PlaybackState::Failed);
    assert!(matches!(
        handle.pop_error(),
        Some(AudioStreamError::DecoderPanicked)
    ));
    assert!(handle.pop_error().is_none());
}

#[test]
fn reaper_releases_exited_workers_while_another_decoder_is_live() {
    use std::time::Instant;

    let (unblock, blocked) = mpsc::channel::<()>();
    let stalled = Arc::new(DecoderState::default());
    let pump = crate::stream::PcmPump::default();
    spawn_decoder(&pump, pump.task_lease().unwrap(), &stalled, move |_| {
        let _ = blocked.recv();
    })
    .unwrap();
    let completed = Arc::new(DecoderState::default());
    spawn_decoder(&pump, pump.task_lease().unwrap(), &completed, |_| {}).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Arc::strong_count(&completed) != 1 {
        assert!(Instant::now() < deadline, "completed decoder was retained");
        thread::yield_now();
    }
    assert!(!stalled.exited.load(Ordering::Acquire));
    drop(unblock);
}

#[test]
fn rejected_native_start_keeps_its_runtime_pending_until_worker_join() {
    use crate::{AudioBusId, AudioError, AudioMixer, AudioPlugin, mixer::VoiceError};
    use nara_app::{App, RuntimeCandidateRetirementState, RuntimeClosePolicy, RuntimeInstance};
    use std::time::Instant;
    let app = || {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        app
    };
    let close = |app| {
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap()
            .finish()
    };
    let mut owner = app();
    let mut mixer = owner.world_mut().unwrap().resource_mut::<AudioMixer>();
    let (dropped, retiring) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let decoder = StreamDecoder::open(Box::new(TrackedSource {
        bytes: Cursor::new(test_ogg::fixture()),
        dropped,
        panic_off_thread: None,
        release: Some(Mutex::new(blocked)),
    }))
    .unwrap();
    let settings = AudioStreamSettings::default()
        .resolve(decoder.info())
        .unwrap();
    let data = super::super::StreamSoundData::new(
        decoder,
        settings,
        (crate::AudioOutput::Device, mixer.pump.clone()),
    );
    mixer.change_epoch_after_prepare();
    assert!(matches!(
        mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play_stream(data, 1.),
        Err(VoiceError::Output(AudioError::OutputChanged))
    ));
    assert_ne!(
        retiring.recv_timeout(Duration::from_secs(3)).unwrap(),
        thread::current().id()
    );
    let mut pending = close(owner).unwrap_err();
    assert_eq!(
        pending.drive_retirement(),
        RuntimeCandidateRetirementState::RetirementIncomplete
    );
    assert!(close(app()).is_ok());
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while pending.drive_retirement() != RuntimeCandidateRetirementState::Retired {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}
