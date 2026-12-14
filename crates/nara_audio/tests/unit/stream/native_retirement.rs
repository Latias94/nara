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
}

impl Read for TrackedSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.bytes.read(buffer)
    }
}

impl Seek for TrackedSource {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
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
