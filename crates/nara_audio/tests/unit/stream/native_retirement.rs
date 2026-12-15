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
    }
}

#[test]
fn stop_and_drop_release_the_media_source_on_the_decoder_thread() {
    for stop in [true, false] {
        let (dropped, retired) = mpsc::channel();
        let decoder = StreamDecoder::open(Box::new(TrackedSource {
            bytes: Cursor::new(test_ogg::fixture()),
            dropped,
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
        thread::sleep(Duration::from_millis(1));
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
    spawn_decoder(&stalled, move |_| {
        let _ = blocked.recv();
    })
    .unwrap();
    let completed = Arc::new(DecoderState::default());
    spawn_decoder(&completed, |_| {}).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Arc::strong_count(&completed) != 1 {
        assert!(Instant::now() < deadline, "completed decoder was retained");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!stalled.exited.load(Ordering::Acquire));
    drop(unblock);
}
