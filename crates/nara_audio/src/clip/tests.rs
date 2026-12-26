use crate::{
    AudioStream, AudioStreamFormat,
    stream::test_ogg::{opus_fixture, pages, update_crc},
};

use super::*;

#[test]
fn wav_preserves_the_payload_and_decoded_frames() {
    for channels in [1, 2] {
        let wav = wav(1, channels, 48_000, 16, &[0, 8, 0, 16, 0, 24, 0, 32]);
        let cooked = cook_audio(&wav).unwrap();
        let frame_count = 4 / u64::from(channels);
        let mut expected_header = b"NAUD\x01\0\x02\0\x80\xbb\0\0".to_vec();
        expected_header.extend_from_slice(&channels.to_le_bytes());
        expected_header.extend_from_slice(&[0, 0]);
        expected_header.extend_from_slice(&frame_count.to_le_bytes());
        assert_eq!(&cooked[..NAUD_HEADER_BYTES], expected_header);
        assert_eq!(&cooked[NAUD_HEADER_BYTES..], wav);
        assert_eq!(cooked_audio_codec(&cooked).unwrap(), AudioCodec::PcmWav);
        assert_eq!(validate_cooked_audio(&cooked).unwrap(), AudioCodec::PcmWav);
        assert_eq!(
            AudioClip::from_cooked(&cooked).unwrap().0,
            AudioClip::from_bytes(&wav).unwrap().0
        );
    }
}

#[test]
fn content_equality_compares_decoded_stereo_pcm_and_sample_rate() {
    let mono = wav(1, 1, 48_000, 16, &[0, 8, 0, 16]);
    let clip = AudioClip::from_bytes(&mono).unwrap();
    let direct = AudioClip::from_mono_f32(48_000, &[0.0625, 0.125]).unwrap();
    assert!(clip.same_content(&direct));
    assert_eq!(clip.content_hash(), direct.content_hash());
    assert!(clip.same_content(&clip.clone()));
    assert!(clip.same_content(&AudioClip::from_cooked(&cook_audio(&mono).unwrap()).unwrap()));

    for (rate, samples, equal) in [
        (48_000, [0, 8, 0, 8, 0, 16, 0, 16], true),
        (48_000, [0, 8, 0, 8, 0, 16, 0, 17], false),
        (44_100, [0, 8, 0, 8, 0, 16, 0, 16], false),
    ] {
        let other = AudioClip::from_bytes(wav(1, 2, rate, 16, &samples)).unwrap();
        assert_eq!(clip.same_content(&other), equal);
    }
}

#[test]
fn seeded_noise_matches_canonical_pcm_hashes_across_counter_wrap() {
    use crate::synth::{NoiseGen, NoiseKind};

    for (kind, expected) in [
        (
            NoiseKind::White,
            "be5361718d3e6a620da92f0b48d719ef128255cc749d3f38d8bb53713b8a78bd",
        ),
        (
            NoiseKind::Pink,
            "f70e1cede67a255b1232a39f1db70aaf574fd53c17f1e8e7b1c4a628b7edf710",
        ),
    ] {
        let mut samples = vec![0.0; 65_536];
        NoiseGen::new(42, kind).render_mono(&mut samples);
        let clip = AudioClip::from_mono_f32(48_000, &samples).unwrap();
        assert_eq!(
            blake3::Hash::from(clip.content_hash()).to_hex().as_str(),
            expected
        );

        let mut repeated = NoiseGen::new(42, kind);
        for chunk in samples.chunks_mut(113) {
            repeated.render_mono(chunk);
        }
        let other = AudioClip::from_mono_f32(48_000, &samples).unwrap();
        assert!(clip.same_content(&other));
        assert_eq!(clip.content_hash(), other.content_hash());

        NoiseGen::new(43, kind).render_mono(&mut samples);
        let different = AudioClip::from_mono_f32(48_000, &samples).unwrap();
        assert!(!clip.same_content(&different));
        assert_ne!(clip.content_hash(), different.content_hash());
        let mut energy = [0.0_f64; 2];
        let mut cross = 0.0;
        for (a, b) in clip.0.frames.iter().zip(different.0.frames.iter()) {
            let (a, b) = (f64::from(a.left), f64::from(b.left));
            energy[0] += a * a;
            energy[1] += b * b;
            cross += a * b;
        }
        assert!(cross.abs() < 0.2 * (energy[0] * energy[1]).sqrt());
    }
}

#[test]
fn rejects_invalid_cooked_headers_and_mismatched_payloads() {
    let wav = wav(3, 1, 48_000, 32, &0.25_f32.to_le_bytes());
    let cooked = cook_audio(&wav).unwrap();
    let header = &cooked[..NAUD_HEADER_BYTES];
    assert_eq!(cooked_audio_codec(header).unwrap(), AudioCodec::PcmWav);
    assert!(cooked_audio_codec(&header[..header.len() - 1]).is_err());
    assert!(AudioClip::from_cooked(header).is_err());
    assert!(AudioClip::from_cooked(&cooked[..cooked.len() - 1]).is_err());
    assert!(validate_cooked_audio(header).is_err());

    let mut nonfinite = cooked.clone();
    *nonfinite.last_chunk_mut::<4>().unwrap() = f32::NAN.to_le_bytes();
    assert!(matches!(
        validate_cooked_audio(&nonfinite),
        Err(AudioClipError::NonFiniteSamples)
    ));

    for (offset, bytes) in [
        (0, b"bad!".as_slice()),
        (4, &[2, 0]),
        (6, &[0, 0]),
        (8, &[0; 4]),
        (12, &[3, 0]),
        (14, &[1, 0]),
        (16, &[0; 8]),
        (16, &(MAX_DECODED_FRAMES as u64 + 1).to_le_bytes()),
        (16, &[u8::MAX; 8]),
    ] {
        let mut invalid = cooked.clone();
        invalid[offset..offset + bytes.len()].copy_from_slice(bytes);
        assert!(
            cooked_audio_codec(&invalid).is_err(),
            "header offset {offset}"
        );
        assert!(
            AudioClip::from_cooked(&invalid).is_err(),
            "header offset {offset}"
        );
    }
    for (offset, value) in [(6, 1), (8, 0x81), (12, 2), (16, 2)] {
        let mut mismatched = cooked.clone();
        mismatched[offset] = value;
        *mismatched.last_chunk_mut::<4>().unwrap() = f32::NAN.to_le_bytes();
        assert!(
            cooked_audio_codec(&mismatched).is_ok(),
            "header offset {offset}"
        );
        assert!(matches!(
            AudioClip::from_cooked(&mismatched),
            Err(AudioClipError::InvalidCooked(_))
        ));
    }
}

#[test]
fn rejects_wav_exceeding_the_decoded_frame_budget() {
    let wav = wav(1, 1, 48_000, 8, &vec![128; MAX_DECODED_FRAMES + 1]);
    assert!(matches!(
        AudioClip::from_bytes(&wav),
        Err(AudioClipError::StaticPcmLimit)
    ));
    assert!(matches!(
        cook_audio(&wav),
        Err(AudioClipError::StaticPcmLimit)
    ));
}

#[test]
fn long_vorbis_is_cookable_and_streamable_beyond_the_static_clip_limit() {
    use crate::stream::test_ogg::fixture;

    let fixture = fixture();
    let pages = pages(&fixture);
    let period = 1_792_u64;
    let repeats = MAX_DECODED_FRAMES as u64 / period;
    let mut long = pages[..3].concat();
    let mut append = |source: &[u8], offset: u64, index: u32| {
        let mut page = source.to_vec();
        let granule = u64::from_le_bytes(page[6..14].try_into().unwrap());
        page[6..14].copy_from_slice(&(granule + offset).to_le_bytes());
        page[18..22].copy_from_slice(&index.to_le_bytes());
        update_crc(&mut page);
        long.extend(page);
    };
    for repeat in 0..repeats {
        append(pages[3], repeat * period, 3 + repeat as u32);
    }
    for (index, page) in pages[3..].iter().enumerate() {
        append(page, repeats * period, (3 + index) as u32 + repeats as u32);
    }
    let cooked = cook_audio(&long).unwrap();
    assert!(matches!(
        AudioClip::validate_cooked(&cooked),
        Err(AudioClipError::StaticPcmLimit)
    ));
    assert!(matches!(
        AudioClip::from_cooked(&cooked),
        Err(AudioClipError::StaticPcmLimit)
    ));
    assert!(matches!(
        AudioClip::from_bytes(&long),
        Err(AudioClipError::StaticPcmLimit)
    ));
    let stream = crate::AudioStream::from_cooked(cooked).unwrap();
    assert!(
        stream.duration().as_secs_f64() * f64::from(stream.sample_rate())
            > MAX_DECODED_FRAMES as f64
    );
}

#[test]
fn rejects_empty_nonfinite_and_partial_wav_samples() {
    assert!(matches!(
        cook_audio(&wav(1, 1, 48_000, 16, &[])),
        Err(AudioClipError::Empty)
    ));
    assert!(matches!(
        cook_audio(&wav(3, 1, 48_000, 32, &f32::NAN.to_le_bytes())),
        Err(AudioClipError::NonFiniteSamples)
    ));
    assert!(cook_audio(&wav(1, 2, 48_000, 16, &[0; 5])).is_err());
    assert!(cook_audio(&wav(1, 3, 48_000, 16, &[0; 6])).is_err());
    assert!(cook_audio(&wav(1, 1, 0, 16, &[0; 2])).is_err());
    assert!(cook_audio(&wav(7, 1, 48_000, 8, &[0; 2])).is_err());
}

#[test]
fn vorbis_round_trips_and_rejects_missing_or_corrupt_pages() {
    // FFmpeg/libvorbis encoded a 160 ms, 8 kHz mono sine with several audio pages.
    let ogg: Vec<_> = include_str!("../../tests/fixtures/tone.ogg.hex")
        .split_whitespace()
        .flat_map(|line| {
            (0..line.len())
                .step_by(2)
                .map(move |i| u8::from_str_radix(&line[i..i + 2], 16).unwrap())
        })
        .collect();
    let cooked = cook_audio(&ogg).unwrap();
    assert_eq!(cooked_audio_codec(&cooked).unwrap(), AudioCodec::OggVorbis);
    assert_eq!(
        validate_cooked_audio(&cooked).unwrap(),
        AudioCodec::OggVorbis
    );
    assert_eq!(&cooked[8..14], b"\x40\x1f\0\0\x01\0");
    assert_eq!(&cooked[NAUD_HEADER_BYTES..], ogg);
    assert_eq!(
        AudioClip::from_cooked(&cooked).unwrap().0,
        AudioClip::from_bytes(&ogg).unwrap().0
    );
    let (header, _) = parse_cooked_header(&cooked).unwrap();
    for frame_count in [1, header.frame_count + 1] {
        let mut mismatched = cooked.clone();
        mismatched[16..24].copy_from_slice(&frame_count.to_le_bytes());
        assert!(matches!(
            validate_cooked_audio(&mismatched),
            Err(AudioClipError::InvalidCooked(_))
        ));
    }

    let last_page = ogg.windows(4).rposition(|bytes| bytes == b"OggS").unwrap();
    assert!(cook_audio(&ogg[..last_page]).is_err());
    assert!(AudioClip::from_cooked(&cooked[..cooked.len() - 1]).is_err());
    let mut corrupt = ogg;
    corrupt[last_page - 1] ^= 1;
    assert!(cook_audio(&corrupt).is_err());
}

#[test]
fn opus_round_trips_with_gapless_frame_count() {
    let opus = opus_fixture();
    let cooked = cook_audio(&opus).unwrap();
    let (header, payload) = parse_cooked_header(&cooked).unwrap();
    assert_eq!(&cooked[6..8], &3_u16.to_le_bytes());
    assert_eq!(payload, opus);
    assert_eq!(cooked_audio_codec(&cooked).unwrap(), AudioCodec::Opus);
    assert_eq!(validate_cooked_audio(&cooked).unwrap(), AudioCodec::Opus);
    assert_eq!(
        AudioClip::validate_cooked(&cooked).unwrap(),
        AudioCodec::Opus
    );
    assert_eq!(header.sample_rate, 48_000);
    assert_eq!(header.channels, 2);
    // The EOS granule is 7,992 and the OpusHead pre-skip is 312 samples.
    assert_eq!(header.frame_count, 7_680);

    let clip = AudioClip::from_cooked(&cooked).unwrap();
    assert_eq!(clip.0.frames.len(), 7_680);
    assert!(clip.same_content(&AudioClip::from_bytes(opus).unwrap()));
    let stream = AudioStream::from_cooked(cooked).unwrap();
    assert_eq!(stream.format(), AudioStreamFormat::Opus);
    assert_eq!(stream.sample_rate(), 48_000);
    assert_eq!(stream.duration(), Duration::from_millis(160));
    assert_eq!(clip.duration(), stream.duration());
}

#[test]
fn opus_pre_skip_can_span_packets() {
    let mut opus = opus_fixture();
    let original = AudioClip::from_bytes(&opus).unwrap();
    let head_len = pages(&opus)[0].len();
    let head = &mut opus[..head_len];
    let body = 27 + usize::from(head[26]);
    let extra_skip = 960_u16;
    head[body + 10..body + 12].copy_from_slice(&(312 + extra_skip).to_le_bytes());
    update_crc(head);

    let cooked = cook_audio(&opus).unwrap();
    let clip = AudioClip::from_cooked(&cooked).unwrap();
    assert_eq!(
        &*clip.0.frames,
        &original.0.frames[usize::from(extra_skip)..]
    );
    assert_eq!(clip.duration(), Duration::from_millis(140));
    assert_eq!(
        AudioStream::from_cooked(cooked).unwrap().duration(),
        clip.duration()
    );
}

#[test]
fn opus_validation_rejects_forged_headers_and_malformed_packets() {
    let mut opus = opus_fixture();
    let cooked = cook_audio(&opus).unwrap();
    for (offset, value) in [(6, 1), (8, 0x81), (12, 1), (16, 1)] {
        let mut mismatched = cooked.clone();
        mismatched[offset] = value;
        assert!(matches!(
            validate_cooked_audio(&mismatched),
            Err(AudioClipError::InvalidCooked(_))
        ));
        assert!(AudioStream::from_cooked(mismatched).is_err());
    }

    let audio_start = pages(&opus)[..2]
        .iter()
        .map(|page| page.len())
        .sum::<usize>();
    assert!(cook_audio(&opus[..audio_start]).is_err());
    assert!(validate_cooked_audio(&cooked[..cooked.len() - 1]).is_err());

    let page = &mut opus[audio_start..];
    let packet = 27 + usize::from(page[26]);
    // Two 10 ms frames preserve the packet duration. The first frame's encoded length overruns it.
    page[packet..packet + 3].copy_from_slice(&[0xf6, 0xff, 0xff]);
    assert!(cook_audio(&opus).is_err());
    update_crc(&mut opus[audio_start..]);
    assert!(matches!(cook_audio(&opus), Err(AudioClipError::Decode(_))));

    let mut corrupted = cooked;
    corrupted[NAUD_HEADER_BYTES..].copy_from_slice(&opus);
    assert!(matches!(
        validate_cooked_audio(&corrupted),
        Err(AudioClipError::Decode(_))
    ));
}

fn wav(format: u16, channels: u16, rate: u32, bits: u16, samples: &[u8]) -> Vec<u8> {
    let len = samples.len() as u32;
    let padding = len % 2;
    let block_align = channels * (bits / 8);
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + len + padding).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0");
    wav.extend_from_slice(&format.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&len.to_le_bytes());
    wav.extend_from_slice(samples);
    if padding != 0 {
        wav.push(0);
    }
    wav
}

#[test]
fn adjacent_frame_timestamps_remain_distinct_after_256_seconds() {
    let start = 256 * 48_000;
    for i in start..start + 10 {
        let dt = frame_seconds(i + 1, 48_000) - frame_seconds(i, 48_000);
        assert!((dt - 1.0 / 48_000.0).abs() < 1e-12);
    }
}

#[test]
fn stereo_hash_matches_canonical_bytes_across_buffer_boundaries() {
    for count in [1, 127, 128, 129, 257] {
        let mut expected = blake3::Hasher::new();
        expected.update(&44100_u32.to_le_bytes());
        let frames: Vec<_> = (0..count)
            .map(|i| {
                let right = i as f32 * 0.125;
                expected.update(&[0; 4]);
                expected.update(&right.to_le_bytes());
                [-0.0, right]
            })
            .collect();
        let clip = AudioClip::from_stereo_f32(44100, &frames).unwrap();
        let hash = *expected.finalize().as_bytes();
        assert_eq!(clip.content_hash(), hash);
        assert_eq!(clip.content_hash_u64().to_le_bytes(), hash[..8]);
    }
}

#[test]
fn pcm_tracker_does_not_pin_weak_allocations_and_updates_replacements_without_double_count() {
    use std::sync::Arc;

    use nara_asset::{AssetServer, Assets};
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};

    let ledger = MemoryLedger::new(MemoryCeilingProfile::Custom {
        cpu_linear_cap_bytes: 16 * 1024,
        gpu_resident_cap_bytes: 16 * 1024,
    });
    let mut server = AssetServer::new();
    let mut clips = Assets::<AudioClip>::default();
    let mut tracker = AudioClipPcmTracker::default();

    let clip_a = AudioClip::from_mono_f32(48_000, &vec![0.25_f32; 1_000]).unwrap();
    let bytes_a = clip_a.pcm_byte_len();
    let handle = server.reserve_anonymous::<AudioClip>().unwrap();
    clips.insert(handle, clip_a);

    tracker.sync(&clips, &ledger);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), bytes_a);
    // Tracker must NOT retain Weak<[Frame]> handles that would pin dropped clip heap backing.
    let stored = clips.get(handle).unwrap();
    assert_eq!(Arc::weak_count(&stored.0.frames), 0);
    let observer = Arc::downgrade(&stored.0.frames);

    // Removing the clip from Assets<AudioClip> immediately drops the strong Arc<[Frame]>
    // BEFORE tracker.sync() runs!
    let removed = clips.remove(handle);
    drop(removed);
    assert_eq!(observer.strong_count(), 0);
    assert!(observer.upgrade().is_none());

    // Replacing with a clip of different size updates ledger cleanly without double-counting
    // or tripping a transient pressure spike above the larger allocation.
    let clip_b = AudioClip::from_mono_f32(48_000, &vec![-0.5_f32; 1_200]).unwrap();
    let bytes_b = clip_b.pcm_byte_len();
    assert!(bytes_a + bytes_b > 16 * 1024);
    clips.insert(handle, clip_b);
    tracker.sync(&clips, &ledger);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), bytes_b);
    assert_eq!(Arc::weak_count(&clips.get(handle).unwrap().0.frames), 0);

    // Also test direct same-key size mismatch in tracker (simulating same-address allocator reuse)
    // drops the old reservation before recording the new one.
    let ptr = Arc::as_ptr(&clips.get(handle).unwrap().0.frames) as *const Frame as usize;
    tracker.tracked.remove(&ptr);
    tracker.tracked.insert(
        ptr,
        ledger.record_unbounded(MemoryDomain::CpuAudioPcm, bytes_a),
    );
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), bytes_a);
    tracker.sync(&clips, &ledger);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), bytes_b);

    clips.remove(handle);
    tracker.sync(&clips, &ledger);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), 0);
}
