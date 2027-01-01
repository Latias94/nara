use super::*;
use nara_asset::NpakEntryKind;
use nara_asset::{ImportedProduct, ProductCompression, video::*};
use nara_video::demux::{DemuxStep, Track, WebmDemuxer};
use std::io::Cursor;
const SOURCE_LIMIT: usize = 256 << 20;
pub(super) fn register(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        nara_asset::VIDEO_IMPORTER,
        "nara.video.nvid.v3",
        SOURCE_LIMIT,
        nara_asset::VIDEO_EXTENSIONS,
        import,
    )
}
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    poster: Option<nara_core::AssetId>,
    companion_opus: Option<nara_core::AssetId>,
}
fn packet_track(tracks: &[Track], number: u32) -> Result<&Track, ImportError> {
    tracks
        .iter()
        .find(|t| t.number == number)
        .ok_or_else(|| invalid("packet references unknown track"))
}
fn import(bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
    let settings: Settings = ctx.settings()?;
    let mut demux =
        WebmDemuxer::new(Cursor::new(bytes), Default::default()).map_err(ImportError::adapter)?;
    let mut layout = CookedVideoLayout {
        logical_webm_len: bytes.len() as u64,
        poster: settings.poster.map(AssetProductRef::primary),
        audio: settings.companion_opus.map(AssetProductRef::primary),
        ..Default::default()
    };
    let mut opus = None;
    let mut subs = vec![];
    loop {
        let p = match demux.poll().map_err(ImportError::adapter)? {
            DemuxStep::Yield => continue,
            DemuxStep::End => break,
            DemuxStep::Packet(p) => p,
        };
        let t = packet_track(&demux.tracks, p.track)?;
        if t.codec == "A_OPUS" {
            let ogg = match &mut opus {
                Some(ogg) => ogg,
                None => opus.insert(Ogg::new(
                    &t.private,
                    t.delay_ns,
                    p.discard_padding_ns.min(0).unsigned_abs(),
                )?),
            };
            if p.lace_index == 0 {
                ogg.check_timestamp(p.pts_us, demux.timestamp_scale_ns())?;
            }
            ogg.push(&p.data, p.discard_padding_ns)?;
        } else {
            if p.keyframe {
                if layout.cues.len() >= 65536 {
                    return Err(invalid("too many video cues"));
                }
                if layout.cues.last().is_some_and(|cue| cue.pts_us >= p.pts_us) {
                    return Err(invalid("keyframe timestamps must be strictly increasing"));
                }
                layout.cues.push(VideoCue {
                    pts_us: p.pts_us,
                    cluster_offset: p.cluster_offset,
                    relative_offset: 0,
                    track_number: t.number,
                })
            }
            layout.duration_us = layout
                .duration_us
                .max((p.pts_us.max(0) as u64).saturating_add(p.duration_us.unwrap_or_default()));
        }
    }
    if layout.cues.is_empty() {
        return Err(invalid("missing random access point"));
    }
    for cue in &demux.cues {
        if !layout
            .cues
            .binary_search_by_key(&cue.pts_us, |c| c.pts_us)
            .ok()
            .is_some_and(|i| {
                layout.cues[i].cluster_offset == cue.cluster_offset
                    && layout.cues[i].track_number == cue.track
            })
        {
            return Err(invalid("cue does not reference a keyframe"));
        }
    }
    layout.duration_us = layout.duration_us.max(demux.duration_us);
    for t in demux.tracks {
        if layout
            .tracks
            .iter()
            .any(|x| (x.codec == 3) == (t.kind == 2))
        {
            return Err(invalid("multiple streams of the same type"));
        }
        let [x, y, r, b] = t.crop;
        let w = t.width.saturating_sub(x).saturating_sub(r);
        let h = t.height.saturating_sub(y).saturating_sub(b);
        layout.tracks.push(VideoTrack {
            number: t.number,
            codec: match t.codec.as_str() {
                "V_VP9" => 1,
                "V_AV01" => 2,
                _ => 3,
            },
            depth: t.bit_depth,
            coded: [t.width, t.height],
            display: [
                if t.display[0] == 0 { w } else { t.display[0] },
                if t.display[1] == 0 { h } else { t.display[1] },
            ],
            language: t.language,
            profile: t.profile,
            rect: [x, y, w, h],
            color: t.color,
            default_ns: t.default_ns,
            delay_ns: t.delay_ns,
            preroll_ns: t.preroll_ns,
            channels: if t.kind == 2 { t.channels } else { 0 },
            sample_rate: if t.kind == 2 { 48000 } else { 0 },
            private: t.private,
            ..Default::default()
        })
    }
    if let Some(ogg) = opus {
        if layout.audio.is_some() {
            return Err(invalid("both embedded Opus and a companion were supplied"));
        }
        let reference = ctx.named_subproduct("video/audio/opus")?;
        let cooked = nara_audio::cook_audio(&ogg.finish()).map_err(ImportError::adapter)?;
        subs.push(
            ImportedProduct::new(reference, NpakEntryKind::Audio, cooked, vec![])
                .with_compression(ProductCompression::None),
        );
        layout.audio = Some(reference)
    }
    for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
        let reference = ctx.named_subproduct(&format!("video/chunk/{i:04}"))?;
        layout.segments.push(VideoSegment {
            reference,
            length: chunk.len() as u64,
            logical_offset: (i * CHUNK) as u64,
        });
        subs.push(
            ImportedProduct::new(reference, NpakEntryKind::Raw, chunk.to_vec(), vec![])
                .with_compression(ProductCompression::None),
        )
    }
    let primary = ImportedProduct::new(
        AssetProductRef::primary(ctx.source_id()),
        NpakEntryKind::Video,
        layout.encode(&[]).map_err(ImportError::adapter)?,
        layout
            .segments
            .iter()
            .map(|s| s.reference)
            .chain(layout.poster)
            .chain(layout.audio)
            .collect(),
    )
    .with_compression(ProductCompression::None);
    ImportedBundle::new(primary, subs)
}
fn invalid(message: &'static str) -> ImportError {
    ImportError::adapter(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
}
#[derive(Debug, thiserror::Error)]
enum OpusTimingError {
    #[error("non-contiguous WebM Opus timestamp {pts_us} us at sample {sample}")]
    Discontinuous { pts_us: i64, sample: u64 },
    #[error("WebM CodecDelay cannot be represented by the OpusHead pre-skip")]
    Delay,
    #[error("WebM DiscardPadding cannot be represented by contiguous Ogg Opus")]
    Padding,
}
fn samples_at_48k(ns: u64) -> u64 {
    ((u128::from(ns) * 48_000 + 500_000_000) / 1_000_000_000) as u64
}
/// One packet per page. Keep the last packet pending so EOS is on its own page.
struct Ogg {
    data: Vec<u8>,
    sequence: u32,
    granule: u64,
    trimmed: bool,
    pre_skip: u16,
    last: Vec<u8>,
}
impl Ogg {
    fn new(head: &[u8], delay_ns: u64, leading_padding: u64) -> Result<Self, ImportError> {
        if !head.starts_with(b"OpusHead") || head.len() < 19 || head.len() > 65024 {
            return Err(invalid("invalid OpusHead"));
        }
        let mut head = head.to_vec();
        let declared = u16::from_le_bytes([head[10], head[11]]);
        let delay = if delay_ns == 0 {
            u64::from(declared)
        } else {
            samples_at_48k(delay_ns)
        };
        if declared != 0 && u64::from(declared) != delay {
            return Err(ImportError::adapter(OpusTimingError::Delay));
        }
        let pre_skip = u16::try_from(delay + samples_at_48k(leading_padding))
            .map_err(|_| ImportError::adapter(OpusTimingError::Delay))?;
        head[10..12].copy_from_slice(&pre_skip.to_le_bytes());
        let mut o = Self {
            pre_skip,
            trimmed: false,
            data: vec![],
            sequence: 0,
            granule: 0,
            last: vec![],
        };
        o.page(&head, 2);
        o.page(b"OpusTags\x04\0\0\0Nara\0\0\0\0", 0);
        Ok(o)
    }
    // Block timestamps precede CodecDelay subtraction. The matching Ogg pre-skip
    // removes the same samples, so compare with the untrimmed sample cursor.
    fn check_timestamp(&self, pts_us: i64, scale_ns: u64) -> Result<(), ImportError> {
        let delta = (i128::from(pts_us) * 48 - i128::from(self.granule) * 1000).unsigned_abs();
        // Allow timestamp quantization, never an offset at the start of the stream.
        let tolerance = if self.granule == 0 {
            0
        } else {
            u128::from(scale_ns.min(1_000_000)) * 48 / 1000 + 48
        };
        if delta > tolerance {
            return Err(ImportError::adapter(OpusTimingError::Discontinuous {
                pts_us,
                sample: self.granule,
            }));
        }
        Ok(())
    }
    fn push(&mut self, p: &[u8], padding_ns: i64) -> Result<(), ImportError> {
        if self.trimmed || (padding_ns < 0 && self.granule != 0) {
            return Err(ImportError::adapter(OpusTimingError::Padding));
        }
        if p.is_empty() || p.len() > 65024 || self.data.len() > SOURCE_LIMIT {
            return Err(invalid("invalid Opus packet length"));
        }
        if !self.last.is_empty() {
            let prev = std::mem::take(&mut self.last);
            self.page(&prev, 0)
        }
        let toc = p[0];
        let samples = match toc >> 3 {
            0..=11 => [480, 960, 1920, 2880][usize::from(toc >> 3 & 3)],
            12..=15 => [480, 960][usize::from(toc >> 3 & 1)],
            _ => [120, 240, 480, 960][usize::from(toc >> 3 & 3)],
        };
        let count = match toc & 3 {
            0 => 1,
            3 => u64::from(
                *p.get(1)
                    .ok_or_else(|| invalid("missing Opus frame count"))?
                    & 63,
            ),
            _ => 2,
        };
        if !(1..=5760).contains(&(count * samples)) {
            return Err(invalid("invalid Opus duration"));
        }
        let trim = samples_at_48k(padding_ns.max(0) as u64);
        if trim > count * samples {
            return Err(ImportError::adapter(OpusTimingError::Padding));
        }
        self.trimmed = trim != 0;
        self.granule += count * samples - trim;
        if self.trimmed && self.granule < u64::from(self.pre_skip) {
            return Err(ImportError::adapter(OpusTimingError::Padding));
        }
        self.last = p.to_vec();
        Ok(())
    }
    fn finish(mut self) -> Vec<u8> {
        let last = std::mem::take(&mut self.last);
        self.page(&last, 4);
        self.data
    }
    fn page(&mut self, p: &[u8], flags: u8) {
        let start = self.data.len();
        let d = &mut self.data;
        d.extend(b"OggS");
        d.extend([0, flags]);
        d.extend(self.granule.to_le_bytes());
        d.extend(b"Nara");
        d.extend(self.sequence.to_le_bytes());
        self.sequence += 1;
        d.extend([0; 4]);
        d.push((p.len() / 255 + 1) as u8);
        d.extend(std::iter::repeat_n(255, p.len() / 255));
        d.push((p.len() % 255) as u8);
        d.extend(p);
        let mut crc = 0u32;
        for &v in &d[start..] {
            crc ^= u32::from(v) << 24;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c11db7 } else { 0 };
            }
        }
        d[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn el(id: u32, b: &[u8]) -> Vec<u8> {
        let mut v = id
            .to_be_bytes()
            .into_iter()
            .skip_while(|n| *n == 0)
            .collect::<Vec<_>>();
        v.extend((0x10000000 | b.len() as u32).to_be_bytes());
        v.extend(b);
        v
    }
    fn webm(extra: &[u8]) -> Vec<u8> {
        let head = el(0x1a45dfa3, &el(0x4282, b"webm"));
        let track = el(
            0xae,
            &[
                el(0xd7, &[1]),
                el(0x83, &[1]),
                el(0x86, b"V_VP9"),
                el(0xe0, &[el(0xb0, &[32]), el(0xba, &[32])].concat()),
            ]
            .concat(),
        );
        let tracks = el(0x1654ae6b, &track);
        let cluster = el(
            0x1f43b675,
            &[
                el(0xe7, &[0]),
                el(0xa3, &[129, 0, 0, 128, 1, 2]),
                el(
                    0xa0,
                    &[el(0xa1, &[129, 0, 30, 0, 3]), el(0xfb, &[255])].concat(),
                ),
                el(0xa0, &el(0xa1, &[129, 0, 60, 0, 4])),
            ]
            .concat(),
        );
        let cues = el(
            0x1c53bb6b,
            &el(
                0xbb,
                &[
                    el(0xb3, &[0]),
                    el(
                        0xb7,
                        &[el(0xf7, &[1]), el(0xf1, &[tracks.len() as u8])].concat(),
                    ),
                ]
                .concat(),
            ),
        );
        [
            head,
            el(
                0x18538067,
                &[tracks, cluster, cues, extra.to_vec()].concat(),
            ),
        ]
        .concat()
    }
    #[test]
    fn packet_requires_a_declared_track() {
        let tracks = [Track {
            number: 1,
            ..Default::default()
        }];
        assert!(
            matches!(packet_track(&tracks, 2), Err(ImportError::Adapter(e)) if e.to_string() == "packet references unknown track")
        );
    }
    #[test]
    fn keyframes_reject_duplicate_and_decreasing_timestamps() {
        let meta = nara_asset::AssetMeta::from_ron(
            r#"(id: "0193a100-1111-7000-8000-000000000701", importer: "nara.video", settings: ())"#,
        )
        .unwrap();
        let ctx = ImportContext::new(&meta, "desktop");
        for pts in [60, 59] {
            let cluster = el(
                0x1f43b675,
                &[el(0xe7, &[0]), el(0xa3, &[129, 0, pts, 128, 5])].concat(),
            );
            assert!(
                matches!(import(&webm(&cluster), &ctx), Err(ImportError::Adapter(e)) if e.to_string() == "keyframe timestamps must be strictly increasing")
            );
        }
    }
    #[test]
    fn chunk_directory_is_seekable() {
        let src = webm(&el(0xec, &vec![0; CHUNK * 2]));
        let meta = nara_asset::AssetMeta::from_ron(
            r#"(id: "0193a100-1111-7000-8000-000000000701", importer: "nara.video", settings: ())"#,
        )
        .unwrap();
        let ctx = ImportContext::new(&meta, "desktop");
        let bundle = import(&src, &ctx).unwrap();
        let b = &bundle.primary().bytes;
        let v = CookedVideoLayout::inspect_prefix(b, b.len() as u64).unwrap();
        assert_eq!(v.segments.len(), 3);
        assert_eq!(v.cues.len(), 2);
        for (i, s) in v.segments.iter().enumerate() {
            assert_eq!(
                s.reference,
                ctx.named_subproduct(&format!("video/chunk/{i:04}"))
                    .unwrap()
            );
            let p = bundle.get(s.reference).unwrap();
            assert_eq!(p.kind, NpakEntryKind::Raw);
            assert_eq!(p.compression, ProductCompression::None);
            assert_eq!(p.bytes, src.chunks(CHUNK).nth(i).unwrap());
        }
    }
    fn with_opus(start: u8, step: u8, padding: i64) -> Vec<u8> {
        let audio = el(
            0xae,
            &[
                el(0xd7, &[2]),
                el(0x83, &[2]),
                el(0x86, b"A_OPUS"),
                el(
                    0x63a2,
                    b"OpusHead\x01\x01\x00\x00\x80\xbb\x00\x00\x00\x00\x00",
                ),
                el(0x56aa, &6500000u32.to_be_bytes()),
            ]
            .concat(),
        );
        let mut blocks = el(0xe7, &[0]);
        for i in 0..8 {
            let packet = [130, 0, start + i * step, 0, 0xf8, 0xff, 0xfe];
            if i == 7 {
                blocks.extend(el(
                    0xa0,
                    &[el(0xa1, &packet), el(0x75a2, &padding.to_be_bytes())].concat(),
                ));
            } else {
                blocks.extend(el(0xa3, &packet));
            }
        }
        webm(&[el(0x1654ae6b, &audio), el(0x1f43b675, &blocks)].concat())
    }
    #[test]
    fn cook_preserves_opus_delay_and_tail_and_rejects_discontinuities() {
        let meta = nara_asset::AssetMeta::from_ron(
            r#"(id: "0193a100-1111-7000-8000-000000000701", importer: "nara.video", settings: ())"#,
        )
        .unwrap();
        let ctx = ImportContext::new(&meta, "desktop");
        let bundle = import(&with_opus(0, 20, 2_500_000), &ctx).unwrap();
        let audio = &bundle
            .get(ctx.named_subproduct("video/audio/opus").unwrap())
            .unwrap()
            .bytes;
        assert_eq!(
            u64::from_le_bytes(audio[16..24].try_into().unwrap()),
            8 * 960 - 312 - 120
        );
        for bytes in [
            with_opus(10, 20, 0),
            with_opus(0, 25, 0),
            with_opus(0, 20, -1_000_000),
            with_opus(0, 20, 30_000_000),
        ] {
            assert!(
                matches!(import(&bytes,&ctx),Err(ImportError::Adapter(e)) if e.is::<OpusTimingError>())
            );
        }
    }
    #[test]
    fn remux_decodes_as_opus() {
        let mut ogg = Ogg::new(
            b"OpusHead\x01\x01\x00\x00\x80\xbb\x00\x00\x00\x00\x00",
            0,
            0,
        )
        .unwrap();
        for _ in 0..8 {
            ogg.push(&[0xf8, 0xff, 0xfe], 0).unwrap()
        }
        let bytes = nara_audio::cook_audio(&ogg.finish()).unwrap();
        assert_eq!(
            nara_audio::validate_cooked_audio(&bytes).unwrap(),
            nara_audio::AudioCodec::Opus
        );
    }
}
