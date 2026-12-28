use super::*;
use nara_asset::{ImportedProduct, ProductCompression, video::*};
use nara_video::demux::{DemuxStep, WebmDemuxer};
use std::io::Cursor;
const SOURCE_LIMIT: usize = 256 << 20;
pub(super) fn register(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        nara_asset::VIDEO_IMPORTER,
        "nara.video.nvid.v1",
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
        let t = demux.tracks.iter().find(|t| t.number == p.track).unwrap();
        if t.codec == "A_OPUS" {
            if opus.is_none() {
                opus = Some(Ogg::new(&t.private)?)
            }
            opus.as_mut().unwrap().push(&p.data)?;
        } else {
            if p.keyframe {
                if layout.cues.len() >= 65536 {
                    return Err(invalid("too many video cues"));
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
                .max((p.pts_us.max(0) as u64).saturating_add(p.duration_us));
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
/// One packet per page. Keep the last packet pending so EOS is on its own page.
struct Ogg {
    data: Vec<u8>,
    sequence: u32,
    granule: u64,
    last: Vec<u8>,
}
impl Ogg {
    fn new(head: &[u8]) -> Result<Self, ImportError> {
        if !head.starts_with(b"OpusHead") || head.len() < 19 || head.len() > 65024 {
            return Err(invalid("invalid OpusHead"));
        }
        let mut o = Self {
            data: vec![],
            sequence: 0,
            granule: 0,
            last: vec![],
        };
        o.page(head, 2);
        o.page(b"OpusTags\x04\0\0\0Nara\0\0\0\0", 0);
        Ok(o)
    }
    fn push(&mut self, p: &[u8]) -> Result<(), ImportError> {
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
        self.granule += count * samples;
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
    #[test]
    fn remux_decodes_as_opus() {
        let mut ogg = Ogg::new(b"OpusHead\x01\x01\x00\x00\x80\xbb\x00\x00\x00\x00\x00").unwrap();
        for _ in 0..8 {
            ogg.push(&[0xf8, 0xff, 0xfe]).unwrap()
        }
        let bytes = nara_audio::cook_audio(&ogg.finish()).unwrap();
        assert_eq!(
            nara_audio::validate_cooked_audio(&bytes).unwrap(),
            nara_audio::AudioCodec::Opus
        );
    }
}
