use super::*;

pub(super) fn probe_audio(path: &Path, mut report: ProbeReport) -> ProbeReport {
    let bytes = match read_prefix(path, 65_536) {
        Ok(b) => b,
        Err(error) => {
            failure(
                &mut report,
                ProbeStatus::Error,
                "nara.probe.read_error",
                format!("Failed to read audio header: {error}"),
            );
            return report;
        }
    };
    if bytes.len() >= 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let mut i = 12usize;
        let mut channels = None;
        let mut sample_rate = None;
        let mut bits = None;
        let mut byte_rate = None;
        let mut data_bytes = None;
        while i + 8 <= bytes.len() {
            let chunk_id = &bytes[i..i + 4];
            let chunk_size =
                u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap_or([0; 4])) as usize;
            let body_start = i + 8;
            if chunk_id == b"fmt " && body_start + 16 <= bytes.len() {
                channels = Some(u16::from_le_bytes([
                    bytes[body_start + 2],
                    bytes[body_start + 3],
                ]));
                sample_rate = Some(u32::from_le_bytes(
                    bytes[body_start + 4..body_start + 8]
                        .try_into()
                        .unwrap_or([0; 4]),
                ));
                byte_rate = Some(u32::from_le_bytes(
                    bytes[body_start + 8..body_start + 12]
                        .try_into()
                        .unwrap_or([0; 4]),
                ));
                bits = Some(u16::from_le_bytes([
                    bytes[body_start + 14],
                    bytes[body_start + 15],
                ]));
            } else if chunk_id == b"data" {
                data_bytes = Some(chunk_size as u64);
                break;
            }
            let advance = 8usize
                .saturating_add(chunk_size)
                .saturating_add(chunk_size & 1);
            if advance == 0 {
                break;
            }
            i = i.saturating_add(advance);
        }
        let duration_seconds = match (data_bytes, byte_rate) {
            (Some(data), Some(rate)) if rate > 0 => Some(data as f32 / rate as f32),
            _ => None,
        };
        report.audio = Some(ProbeAudioFacts {
            format: "wav".into(),
            channels,
            sample_rate,
            bits_per_sample: bits,
            duration_seconds,
        });
        return report;
    }
    if bytes.len() >= 28 && &bytes[0..4] == b"OggS" {
        let segs = usize::from(bytes[26]);
        let payload_start = 27 + segs;
        if bytes.len() >= payload_start + 19
            && &bytes[payload_start..payload_start + 8] == b"OpusHead"
        {
            let channels = u16::from(bytes[payload_start + 9]);
            let sample_rate = u32::from_le_bytes(
                bytes[payload_start + 12..payload_start + 16]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            report.audio = Some(ProbeAudioFacts {
                format: "opus".into(),
                channels: Some(channels),
                sample_rate: Some(if sample_rate == 0 {
                    48_000
                } else {
                    sample_rate
                }),
                bits_per_sample: None,
                duration_seconds: None,
            });
            return report;
        }
        if bytes.len() >= payload_start + 16
            && &bytes[payload_start..payload_start + 7] == b"\x01vorbis"
        {
            let channels = u16::from(bytes[payload_start + 11]);
            let sample_rate = u32::from_le_bytes(
                bytes[payload_start + 12..payload_start + 16]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            report.audio = Some(ProbeAudioFacts {
                format: "ogg_vorbis".into(),
                channels: Some(channels),
                sample_rate: Some(sample_rate),
                bits_per_sample: None,
                duration_seconds: None,
            });
            return report;
        }
        report.audio = Some(ProbeAudioFacts {
            format: "ogg".into(),
            channels: None,
            sample_rate: None,
            bits_per_sample: None,
            duration_seconds: None,
        });
        return report;
    }
    failure(
        &mut report,
        ProbeStatus::InvalidInput,
        "nara.probe.invalid_audio_header",
        "Unrecognized audio header (expected WAV/Ogg Vorbis/Opus)",
    );
    report
}
