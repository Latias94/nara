use crate::AssetProductRef;
use std::collections::BTreeSet;
pub const HEADER: usize = 80;
pub const MAX_METADATA: usize = 8 << 20;
pub const CHUNK: usize = 2 << 20;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormatError {
    Header,
    Limit,
    Directory,
    Track,
    Cue,
    Segment,
    Reference,
    Length,
}
impl std::fmt::Display for VideoFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid NVID {:?}", self)
    }
}
impl std::error::Error for VideoFormatError {}
use VideoFormatError::*;
type Result<T> = std::result::Result<T, VideoFormatError>;
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VideoTrack {
    pub number: u32,
    /// 1 VP9, 2 AV1, 3 Opus.
    pub codec: u8,
    pub profile: u8,
    pub depth: u8,
    pub coded: [u32; 2],
    pub display: [u32; 2],
    pub rect: [u32; 4],
    pub rotation: u16,
    pub color: [u8; 4],
    pub default_ns: u64,
    pub delay_ns: u64,
    pub preroll_ns: u64,
    pub channels: u8,
    pub sample_rate: u32,
    pub private: Vec<u8>,
    pub language: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCue {
    pub pts_us: i64,
    pub cluster_offset: u64,
    pub relative_offset: u64,
    pub track_number: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSegment {
    pub logical_offset: u64,
    pub length: u64,
    pub reference: AssetProductRef,
}
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CookedVideoLayout {
    pub duration_us: u64,
    pub logical_webm_len: u64,
    pub tracks: Vec<VideoTrack>,
    pub cues: Vec<VideoCue>,
    pub segments: Vec<VideoSegment>,
    pub poster: Option<AssetProductRef>,
    pub audio: Option<AssetProductRef>,
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn put(b: &mut [u8], i: usize, x: impl AsRef<[u8]>) {
    let x = x.as_ref();
    b[i..i + x.len()].copy_from_slice(x)
}
fn reference(b: &[u8]) -> Result<AssetProductRef> {
    AssetProductRef::from_bytes(b.try_into().map_err(|_| Reference)?).map_err(|_| Reference)
}
fn counts(t: usize, c: usize, s: usize) -> Result<()> {
    if !(1..=16).contains(&t) || c > 65536 || s > 16384 {
        Err(Limit)
    } else {
        Ok(())
    }
}
impl CookedVideoLayout {
    pub fn metadata_len(b: &[u8]) -> Result<usize> {
        if b.len() < HEADER
            || &b[..8] != b"NVID\x01\x00P\x00"
            || u64_at(b, 72) != 0
            || u32_at(b, 8) > 1
        {
            return Err(Header);
        }
        let len = u32_at(b, 12) as usize;
        if !(HEADER..=MAX_METADATA).contains(&len) {
            return Err(Limit);
        }
        Ok(len)
    }
    pub fn seek_point(&self, target_us: i64) -> Option<&VideoCue> {
        self.cues
            .partition_point(|c| c.pts_us <= target_us)
            .checked_sub(1)
            .map(|i| &self.cues[i])
    }
    /// Latest keyframe of this video track at or before the requested time.
    pub fn seek_point_for_track(&self, track: u32, target_us: i64) -> Option<&VideoCue> {
        let n = self.cues.partition_point(|c| c.pts_us <= target_us);
        self.cues[..n]
            .iter()
            .rev()
            .find(|c| c.track_number == track)
    }
    pub fn locate_segment(&self, offset: u64) -> Option<&VideoSegment> {
        if offset >= self.logical_webm_len {
            return None;
        }
        self.segments
            .partition_point(|s| s.logical_offset <= offset)
            .checked_sub(1)
            .map(|i| &self.segments[i])
    }
    pub fn encode(&self, inline: &[u8]) -> Result<Vec<u8>> {
        let (t, c, s) = (self.tracks.len(), self.cues.len(), self.segments.len());
        counts(t, c, s)?;
        let co = 80 + t * 96;
        let so = co + 32 * c;
        let po = so + s * 48;
        let aux = po + 32 * usize::from(self.poster.is_some());
        let mut b = vec![0; aux];
        put(&mut b, 0, b"NVID\x01\x00P\x00");
        b[8] = self.audio.is_some() as u8;
        put(&mut b, 16, self.duration_us.to_le_bytes());
        put(&mut b, 24, self.logical_webm_len.to_le_bytes());
        for (i, x) in [
            t,
            c,
            s,
            80,
            co,
            so,
            if self.poster.is_some() { po } else { 0 },
            aux,
        ]
        .into_iter()
        .enumerate()
        {
            put(&mut b, 32 + i * 4, (x as u32).to_le_bytes())
        }
        if let Some(p) = self.poster {
            put(&mut b, po, p.to_bytes())
        }
        if let Some(a) = self.audio {
            b.extend(a.to_bytes())
        }
        for (i, x) in self.tracks.iter().enumerate() {
            if x.private.len() > 65536 || x.language.len() > 4096 {
                return Err(Limit);
            }
            let offset = b.len();
            let r = &mut b[80 + 96 * i..][..96];
            put(r, 0, x.number.to_le_bytes());
            put(
                r,
                4,
                [
                    if x.codec == 3 { 2 } else { 1 },
                    x.codec,
                    x.profile,
                    x.depth,
                ],
            );
            for (j, v) in x.coded.iter().chain(&x.display).chain(&x.rect).enumerate() {
                put(r, 8 + j * 4, v.to_le_bytes())
            }
            put(r, 40, x.rotation.to_le_bytes());
            put(r, 42, x.color);
            r[46] = x.channels;
            put(r, 48, x.default_ns.to_le_bytes());
            put(r, 56, x.delay_ns.to_le_bytes());
            put(r, 64, x.preroll_ns.to_le_bytes());
            put(r, 72, x.sample_rate.to_le_bytes());
            for (j, n) in [
                offset,
                x.private.len(),
                offset + x.private.len(),
                x.language.len(),
            ]
            .into_iter()
            .enumerate()
            {
                put(r, 76 + 4 * j, (n as u32).to_le_bytes())
            }
            b.extend(&x.private);
            b.extend(x.language.as_bytes())
        }
        for (i, x) in self.cues.iter().enumerate() {
            let r = &mut b[co + 32 * i..];
            put(r, 0, x.pts_us.to_le_bytes());
            put(r, 8, x.cluster_offset.to_le_bytes());
            put(r, 16, x.relative_offset.to_le_bytes());
            put(r, 24, x.track_number.to_le_bytes());
            r[28] = 1;
        }
        for (i, x) in self.segments.iter().enumerate() {
            let r = &mut b[so + 48 * i..];
            put(r, 0, x.logical_offset.to_le_bytes());
            put(r, 8, x.length.to_le_bytes());
            put(r, 16, x.reference.to_bytes())
        }
        let len = b.len();
        put(&mut b, 12, (len as u32).to_le_bytes());
        if s == 0 {
            put(&mut b, 64, (len as u64).to_le_bytes())
        }
        Self::inspect_prefix(&b, len as u64 + inline.len() as u64)?;
        b.extend(inline);
        Ok(b)
    }
    pub fn inspect_prefix(b: &[u8], product_len: u64) -> Result<Self> {
        let len = Self::metadata_len(b)?;
        if b.len() as u64 > product_len {
            return Err(Length);
        }
        let b = b.get(..len).ok_or(Length)?;
        let at = |i| u32_at(b, i) as usize;
        let (t, c, s) = (at(32), at(36), at(40));
        counts(t, c, s)?;
        let co = 80 + t * 96;
        let so = co + c * 32;
        let po = so + s * 48;
        let mut aux = po + 32 * usize::from(at(56) != 0);
        if at(44) != 80
            || at(48) != co
            || at(52) != so
            || !matches!(at(56), 0) && at(56) != po
            || at(60) != aux
            || aux > len
        {
            return Err(Directory);
        }
        let logical = u64_at(b, 24);
        let inline = s == 0;
        if logical == 0
            || logical > i64::MAX as u64
            || u64_at(b, 16) > i64::MAX as u64
            || u64_at(b, 64) != if inline { len as u64 } else { 0 }
            || product_len != len as u64 + if inline { logical } else { 0 }
        {
            return Err(Length);
        }
        let mut v = Self {
            logical_webm_len: logical,
            duration_us: u64_at(b, 16),
            ..Default::default()
        };
        if at(56) != 0 {
            v.poster = Some(reference(&b[po..aux])?)
        }
        if at(8) == 1 {
            v.audio = Some(reference(b.get(aux..aux + 32).ok_or(Directory)?)?);
            aux += 32;
        }
        let mut ids = BTreeSet::new();
        for r in b[80..co].as_chunks::<96>().0 {
            let u = |i| u32_at(r, i);
            let n = u(80) as usize;
            let l = u(88) as usize;
            if n > 65536
                || l > 4096
                || u(76) as usize != aux
                || u(84) as usize != aux + n
                || aux + n + l > len
                || r[47] != 0
                || u(92) != 0
            {
                return Err(Directory);
            }
            let x = VideoTrack {
                number: u(0),
                codec: r[5],
                profile: r[6],
                depth: r[7],
                coded: [u(8), u(12)],
                display: [u(16), u(20)],
                rect: [u(24), u(28), u(32), u(36)],
                rotation: u16::from_le_bytes([r[40], r[41]]),
                color: r[42..46].try_into().unwrap(),
                channels: r[46],
                default_ns: u64_at(r, 48),
                delay_ns: u64_at(r, 56),
                preroll_ns: u64_at(r, 64),
                sample_rate: u(72),
                private: b[aux..aux + n].to_vec(),
                language: std::str::from_utf8(&b[aux + n..aux + n + l])
                    .map_err(|_| Track)?
                    .to_owned(),
            };
            aux += n + l;
            if x.number == 0
                || !ids.insert(x.number)
                || !matches!(x.rotation, 0 | 90 | 180 | 270)
                || !matches!(x.color[0], 0 | 1 | 2 | 5 | 6 | 9)
                || x.color[1] > 2
                || !matches!(x.color[2], 0 | 1 | 2 | 6 | 13 | 16 | 18)
                || !matches!(x.color[3], 0 | 1 | 2 | 5 | 6 | 9)
            {
                return Err(Track);
            }
            match (r[4], x.codec) {
                (1, 1 | 2) => {
                    if x.profile > if x.codec == 1 { 3 } else { 2 }
                        || x.sample_rate != 0
                        || x.channels != 0
                        || !matches!(x.depth, 8 | 10 | 12)
                        || x.coded
                            .iter()
                            .chain(&x.display)
                            .any(|n| !(1..=16384).contains(n))
                        || (0..2).any(|j| {
                            x.rect[j + 2] == 0
                                || x.rect[j]
                                    .checked_add(x.rect[j + 2])
                                    .is_none_or(|n| n > x.coded[j])
                        })
                    {
                        return Err(Track);
                    }
                }
                (2, 3)
                    if x.sample_rate == 48000
                        && (1..=8).contains(&x.channels)
                        && x.coded == [0; 2]
                        && x.display == [0; 2]
                        && x.rect == [0; 4]
                        && x.rotation == 0 => {}
                _ => return Err(Track),
            }
            v.tracks.push(x)
        }
        if aux != len || !v.tracks.iter().any(|x| x.codec != 3) {
            return Err(Directory);
        }
        for r in b[co..so].as_chunks::<32>().0 {
            let x = VideoCue {
                pts_us: u64_at(r, 0) as i64,
                cluster_offset: u64_at(r, 8),
                relative_offset: u64_at(r, 16),
                track_number: u32_at(r, 24),
            };
            if (v.duration_us != 0 && x.pts_us > v.duration_us as i64)
                || u32_at(r, 28) != 1
                || x.cluster_offset
                    .checked_add(x.relative_offset)
                    .is_none_or(|o| o >= logical)
                || !v
                    .tracks
                    .iter()
                    .any(|t| t.number == x.track_number && t.codec != 3)
                || v.cues
                    .last()
                    .is_some_and(|p| p.pts_us > x.pts_us || p.cluster_offset > x.cluster_offset)
            {
                return Err(Cue);
            }
            if v.cues
                .iter()
                .rev()
                .take_while(|p| p.pts_us == x.pts_us)
                .any(|p| p.track_number == x.track_number)
            {
                return Err(Cue);
            }
            v.cues.push(x)
        }
        let mut cursor = 0;
        let mut refs = BTreeSet::new();
        for p in v.poster.into_iter().chain(v.audio) {
            if !refs.insert(p) {
                return Err(Reference);
            }
        }
        if refs.len() + s > 16384 {
            return Err(Limit);
        }
        for r in b[so..po].as_chunks::<48>().0 {
            let x = VideoSegment {
                logical_offset: u64_at(r, 0),
                length: u64_at(r, 8),
                reference: reference(&r[16..])?,
            };
            if x.logical_offset != cursor
                || !(1..=4 << 20).contains(&x.length)
                || x.reference.is_primary()
                || !refs.insert(x.reference)
            {
                return Err(Segment);
            }
            cursor += x.length;
            v.segments.push(x)
        }
        if !inline && cursor != logical {
            return Err(Length);
        }
        Ok(v)
    }
}
