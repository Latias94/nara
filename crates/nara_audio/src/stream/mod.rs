//! Seekable streams, bounded decoder windows and mixer-owned music.
mod bgm;
mod cooperative;
mod playback;
mod source;
pub(crate) use cooperative::PcmPump;
pub(crate) use decode::Work as DecodeBudget;
mod decode;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod player;
mod transport;

pub use player::{AudioStreamPlayback, AudioStreamPlayer};
pub(crate) use player::{sync_stream_clocks, update_gameplay_streams, update_realtime_streams};

pub(crate) use bgm::{MusicDecoder, PreparingBgm};
use decode::{StreamDecoder, StreamInfo};
pub use playback::{AudioStreamOptions, AudioStreamSettings, StreamPlayback};
use playback::{StreamInput, StreamSettings, StreamSoundData, start_stream};
pub use source::{AudioStream, AudioStreamFormat};
use source::{
    ResidentStreamOpenError, StreamSource, open_decoder, open_resident_stream, probe_decoder,
};
use std::{io, sync::Arc};

#[derive(Debug, thiserror::Error)]
pub enum AudioStreamError {
    #[error("could not read audio stream ({0})")]
    Io(#[from] io::Error),
    #[error("could not decode audio stream ({0})")]
    Decode(String),
    #[error("audio stream metadata changed since opening")]
    SourceChanged,
    #[error("stream start must be before the end of the audio")]
    InvalidStart,
    #[error("stream seek must be before the end of non-looping audio")]
    InvalidSeek,
    #[error(
        "stream loop must contain at least one source frame, fit the audio, and end after the initial position"
    )]
    InvalidLoop,
    #[error("could not start the audio stream decoder ({0})")]
    DecoderThread(#[source] io::Error),
    #[error("native audio stream decoder capacity reached ({limit})")]
    DecoderCapacity { limit: usize },
    #[error("audio stream decoder panicked")]
    DecoderPanicked,
    #[error("cooperative decoder yielded to the next service tick")]
    DecodeYield,
    #[error(transparent)]
    PrefetchFailed(Arc<AudioStreamError>),
}

impl AudioStreamError {
    pub(crate) fn rejection(&self) -> crate::VoiceDecisionReason {
        use crate::VoiceDecisionReason as R;
        match self {
            Self::PrefetchFailed(cause) => cause.rejection(),
            Self::Io(_) => R::StreamOpenFailed,
            Self::SourceChanged => R::StreamSourceChanged,
            Self::Decode(_) | Self::DecodeYield => R::StreamDecodeFailed,
            Self::DecoderCapacity { .. } | Self::DecoderThread(_) | Self::DecoderPanicked => {
                R::StreamWorkerFailed
            }
            Self::InvalidStart | Self::InvalidSeek | Self::InvalidLoop => R::InvalidStreamSettings,
        }
    }
}

#[cfg(test)]
pub(crate) mod test_ogg {
    use symphonia::core::{checksum::Crc32, io::Monitor};

    pub(crate) fn fixture() -> Vec<u8> {
        hex_bytes(include_str!("../../tests/fixtures/long-tone.ogg.hex"))
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) struct OggFile(Option<std::path::PathBuf>);

    #[cfg(not(target_family = "wasm"))]
    impl OggFile {
        pub(crate) fn new() -> Self {
            use std::hash::{BuildHasher, RandomState};
            use std::io::Write;
            let root = std::env::temp_dir();
            for _ in 0..16 {
                let nonce = RandomState::new().hash_one(());
                let path = root.join(format!("nara-fixture-{nonce:016x}.ogg"));
                match std::fs::File::create_new(&path) {
                    Ok(file) => {
                        let guard = Self(Some(path));
                        let mut file = file;
                        file.write_all(&fixture()).unwrap();
                        return guard;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create audio fixture: {e}"),
                }
            }
            panic!("no free audio fixture path");
        }

        pub(crate) fn path(&self) -> &std::path::Path {
            self.0.as_deref().expect("live fixture")
        }

        pub(crate) fn cleanup(mut self) -> std::io::Result<()> {
            std::fs::remove_file(self.0.take().expect("live fixture"))
        }
    }

    #[cfg(not(target_family = "wasm"))]
    impl Drop for OggFile {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[cfg(all(not(target_family = "wasm"), panic = "unwind"))]
    #[test]
    fn fixture_cleanup_survives_unwind_without_removing_other_files() {
        let first = OggFile::new();
        let mut retired = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let second = OggFile::new();
            retired = Some(second.path().to_owned());
            panic!("simulated test failure");
        }));
        assert!(result.is_err());
        assert!(!retired.unwrap().try_exists().unwrap());
        assert_eq!(std::fs::read(first.path()).unwrap(), fixture());
        first.cleanup().unwrap();
    }

    pub(crate) fn opus_fixture() -> Vec<u8> {
        hex_bytes(include_str!("../../tests/fixtures/stereo.opus.hex"))
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        text.split_whitespace()
            .flat_map(|line| {
                (0..line.len())
                    .step_by(2)
                    .map(move |index| u8::from_str_radix(&line[index..index + 2], 16).unwrap())
            })
            .collect()
    }

    pub(crate) fn pages(mut bytes: &[u8]) -> Vec<&[u8]> {
        let mut pages = Vec::new();
        while !bytes.is_empty() {
            let body = 27 + usize::from(bytes[26]);
            let length = body
                + bytes[27..body]
                    .iter()
                    .map(|&lace| usize::from(lace))
                    .sum::<usize>();
            let (page, rest) = bytes.split_at(length);
            pages.push(page);
            bytes = rest;
        }
        pages
    }

    pub(crate) fn update_crc(page: &mut [u8]) {
        page[22..26].fill(0);
        let mut checksum = Crc32::new(0);
        checksum.process_buf_bytes(page);
        page[22..26].copy_from_slice(&checksum.crc().to_le_bytes());
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn corrupt_middle_page() -> Vec<u8> {
        let bytes = fixture();
        let pages = pages(&bytes);
        let mut long = pages[..15].concat();
        // Keep the corrupt page outside the demuxer's EOF metadata probe.
        let repeats = 512_u32;
        for repeat in 1..=repeats {
            let mut page = pages[14].to_vec();
            page[6..14].copy_from_slice(&(23_040 + u64::from(repeat) * 1_792).to_le_bytes());
            page[18..22].copy_from_slice(&(14 + repeat).to_le_bytes());
            update_crc(&mut page);
            long.extend(page);
        }
        let mut tail = pages[15].to_vec();
        tail[6..14].copy_from_slice(&(24_000 + u64::from(repeats) * 1_792).to_le_bytes());
        tail[18..22].copy_from_slice(&(15 + repeats).to_le_bytes());
        update_crc(&mut tail);
        long.extend(tail);
        let corrupt_checksum = pages[..6].iter().map(|page| page.len()).sum::<usize>() + 22;
        long[corrupt_checksum] ^= 1;
        long
    }
}
