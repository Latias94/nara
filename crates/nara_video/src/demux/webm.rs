use super::{block::Block, cues::PendingCue, ebml::*, *};
use std::io::{Read, Seek, SeekFrom};
const SEG: u64 = 0x18538067;
const CLUSTER: u64 = 0x1f43b675;
const TRACKS: u64 = 0x1654ae6b;
const EBML: u64 = 0x1a45dfa3;
const CUES: u64 = 0x1c53bb6b;
const INFO: u64 = 0x1549a966;
#[derive(Clone, Debug, Default)]
pub struct Track {
    pub number: u32,
    pub kind: u8,
    pub codec: String,
    pub private: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub default_ns: u64,
    pub delay_ns: u64,
    pub preroll_ns: u64,
    pub channels: u8,
    pub color: [u8; 4],
    pub bit_depth: u8,
    pub crop: [u32; 4],
    pub display: [u32; 2],
    pub language: String,
    pub profile: u8,
}
#[derive(Debug)]
pub struct Packet {
    pub track: u32,
    pub keyframe: bool,
    pub invisible: bool,
    pub pts_us: i64,
    pub duration_us: Option<u64>,
    /// Signed Matroska DiscardPadding on the affected edge of a block.
    pub discard_padding_ns: i64,
    pub lace_index: u16,
    pub data: Vec<u8>,
    pub cluster_offset: u64,
}
#[derive(Debug)]
pub enum DemuxStep {
    Packet(Packet),
    Yield,
    End,
}
// A single compressed block may contain 256 frames. Materialize only the requested packet.
struct Lace {
    block: Block,
    key: bool,
    start: i64,
    duration_us: Option<u64>,
    discard_padding_ns: i64,
    index: i128,
}
struct PartialElement {
    id: u64,
    start: u64,
    end: u64,
    bytes: Vec<u8>,
    filled: usize,
}
struct Element {
    end: u64,
    id: u64,
    unknown: bool,
}
#[derive(Default)]
struct ClusterState {
    offset: u64,
    time: Option<u64>,
    group: Option<Block>,
    reference: bool,
    duration: Option<u64>,
    padding: i64,
    lace: Option<Lace>,
    partial: Option<PartialElement>,
}
pub struct WebmDemuxer<R> {
    reader: R,
    header: PartialHeader,
    seeking: Option<Cue>,
    limits: DemuxLimits,
    stack: Vec<Element>,
    end: u64,
    at: u64,
    base: u64,
    segment_end: u64,
    duration_ticks: Option<f64>,
    doctype: bool,
    track: Track,
    scale: u64,
    local: ClusterState,
    cue: PendingCue,
    scan_pts: Option<i64>,
    expected: Option<Cue>,
    metadata: usize,
    pub tracks: Vec<Track>,
    pub cues: Vec<Cue>,
    pub duration_us: u64,
}
impl<R: Read + Seek> WebmDemuxer<R> {
    pub fn new(mut reader: R, mut limits: DemuxLimits) -> Result<Self> {
        let end = reader
            .seek(SeekFrom::End(0))
            .map_err(|e| DemuxError::Io(e.kind()))?;
        limits.packet = limits.packet.min(8 << 20);
        limits.depth = limits.depth.min(12);
        limits.tracks = limits.tracks.min(16);
        limits.private = limits.private.min(65536);
        limits.cues = limits.cues.min(65536);
        Ok(Self {
            reader,
            header: PartialHeader::default(),
            seeking: None,
            limits,
            end,
            stack: vec![],
            at: 0,
            base: 0,
            segment_end: 0,
            duration_ticks: None,
            doctype: false,
            track: Track::default(),
            scale: 1_000_000,
            local: ClusterState::default(),
            cue: PendingCue::default(),
            scan_pts: None,
            expected: None,
            metadata: 0,
            tracks: vec![],
            cues: vec![],
            duration_us: 0,
        })
    }
    pub fn timestamp_scale_ns(&self) -> u64 {
        self.scale
    }
    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }
    pub fn seek(&mut self, target: i64) -> Result<Cue> {
        let track = self
            .tracks
            .iter()
            .find(|t| t.kind == 1)
            .ok_or(DemuxError::InvalidCue)?
            .number;
        let c = *self
            .cues
            .iter()
            .rev()
            .find(|c| c.track == track && c.pts_us <= target)
            .or_else(|| self.cues.iter().find(|c| c.track == track))
            .ok_or(DemuxError::InvalidCue)?;
        self.seek_to(c)?;
        Ok(c)
    }
    pub fn seek_to(&mut self, c: Cue) -> Result<()> {
        if self.seeking != Some(c) {
            self.header = PartialHeader::default();
            self.seeking = Some(c);
        }
        if !self
            .tracks
            .iter()
            .any(|t| t.number == c.track && t.kind == 1)
            || c.cluster_offset < self.base
            || c.cluster_offset >= self.segment_end
            || self
                .header
                .header(&mut self.reader, c.cluster_offset, self.segment_end)?
                .0
                != CLUSTER
        {
            return Err(DemuxError::InvalidCue);
        }
        // The following scan consumes this validated header from the cache.
        self.seeking = None;
        self.local = ClusterState {
            offset: c.cluster_offset,
            ..Default::default()
        };
        self.at = c.cluster_offset;
        self.stack = vec![Element {
            end: self.segment_end,
            id: SEG,
            unknown: false,
        }];
        self.scan_pts = None;
        self.cue = PendingCue::default();
        self.metadata = 0;
        self.expected = Some(c);
        Ok(())
    }
    fn emit(&mut self, b: Block, key: bool) -> Result<()> {
        let bad = || DemuxError::Malformed(self.at);
        let t = self
            .tracks
            .iter()
            .find(|t| t.number == b.track)
            .ok_or_else(bad)?;
        let start = rescale(self.local.time.ok_or_else(bad)?, b.delta, self.scale)?;
        let count = b.sizes.len() as i128;
        let duration = self.local.duration.take();
        let ns = if let Some(d) = duration {
            i128::from(d)
                .checked_mul(i128::from(self.scale))
                .ok_or(DemuxError::Timestamp)?
                / count
        } else {
            i128::from(t.default_ns)
        };
        let duration_us = u64::try_from(ns / 1000).map_err(|_| DemuxError::Timestamp)?;
        self.local.lace = Some(Lace {
            block: b,
            key,
            start,
            duration_us: (duration.is_some() || t.default_ns != 0).then_some(duration_us),
            discard_padding_ns: std::mem::take(&mut self.local.padding),
            index: 0,
        });
        Ok(())
    }
    fn next_packet(&mut self) -> Result<Option<Packet>> {
        if let Some(l) = &mut self.local.lace {
            let b = &mut l.block;
            while let Some(size) = b.sizes.next() {
                let pts_us = i64::try_from(
                    i128::from(l.start) + i128::from(l.duration_us.unwrap_or_default()) * l.index,
                )
                .map_err(|_| DemuxError::Timestamp)?;
                l.index += 1;
                if let Some(c) = self.expected {
                    if c.track != b.track || !l.key || pts_us != c.pts_us {
                        b.payload.nth(size - 1);
                        continue;
                    }
                    self.expected = None;
                }
                return Ok(Some(Packet {
                    track: b.track,
                    keyframe: l.key,
                    invisible: b.invisible,
                    pts_us,
                    duration_us: l.duration_us,
                    lace_index: (l.index - 1) as u16,
                    discard_padding_ns: match l.discard_padding_ns {
                        n if (n > 0 && b.sizes.len() == 0) || (n < 0 && l.index == 1) => n,
                        _ => 0,
                    },
                    data: b.payload.by_ref().take(size).collect(),
                    cluster_offset: self.local.offset,
                }));
            }
            self.local.lace = None;
        }
        Ok(None)
    }
    fn finish(&mut self, id: u64) -> Result<()> {
        let bad = || DemuxError::Malformed(self.at);
        match id {
            EBML if !self.doctype => return Err(bad()),
            INFO => {
                if let Some(ticks) = self.duration_ticks.take() {
                    let us = ticks * self.scale as f64 / 1000.;
                    if !(0.0..i64::MAX as f64).contains(&us) {
                        return Err(bad());
                    }
                    self.duration_us = us.round() as u64;
                }
            }
            0xae => {
                let mut t = std::mem::take(&mut self.track);
                if t.number == 0 || self.tracks.iter().any(|x| x.number == t.number) {
                    return Err(bad());
                }
                match t.kind {
                    1 => {
                        if !matches!(t.codec.as_str(), "V_VP9" | "V_AV01") {
                            return Err(DemuxError::UnsupportedCodec(t.codec));
                        }
                        if t.codec == "V_AV01" && t.private.len() >= 4 && t.private[0] == 0x81 {
                            t.profile = t.private[1] >> 5;
                            t.bit_depth = match t.private[2] & 0x60 {
                                0x60 => 12,
                                0x40 => 10,
                                _ => 8,
                            };
                        } else if t.codec == "V_VP9" {
                            let mut private = t.private.as_slice();
                            while let [id, size, rest @ ..] = private {
                                let (field, tail) =
                                    rest.split_at_checked(usize::from(*size)).ok_or_else(bad)?;
                                match (*id, field) {
                                    (1, [profile]) => t.profile = *profile,
                                    (3, [depth]) => t.bit_depth = *depth,
                                    _ => {}
                                }
                                private = tail;
                            }
                        }
                        if !(1..=16384).contains(&t.width)
                            || !(1..=16384).contains(&t.height)
                            || t.crop[0].saturating_add(t.crop[2]) >= t.width
                            || t.crop[1].saturating_add(t.crop[3]) >= t.height
                            || !matches!(t.bit_depth, 8 | 10 | 12)
                        {
                            return Err(bad());
                        }
                    }
                    2 if t.codec != "A_OPUS" => return Err(DemuxError::UnsupportedAudio(t.codec)),
                    2 => {}
                    _ => return Err(bad()),
                }
                self.tracks.push(t)
            }
            0xa0 => {
                let b = self.local.group.take().ok_or_else(bad)?;
                self.emit(b, !self.local.reference)?
            }
            CLUSTER if self.expected.is_some() => return Err(DemuxError::InvalidCue),
            0xb7 => {
                let c = self.cue.resolve(self.base, self.segment_end, self.scale)?;
                let t = self
                    .tracks
                    .iter()
                    .find(|t| t.number == c.track)
                    .ok_or(DemuxError::InvalidCue)?;
                if t.kind == 1 {
                    if self.scan_pts.is_some_and(|last| last > c.pts_us) {
                        return Err(DemuxError::InvalidCue);
                    }
                    self.scan_pts = Some(c.pts_us);
                    let first = self.cues.partition_point(|x| x.pts_us < c.pts_us);
                    if let Some(indexed) = self.cues[first..]
                        .iter()
                        .take_while(|x| x.pts_us == c.pts_us)
                        .find(|x| x.track == c.track)
                    {
                        return if *indexed == c {
                            Ok(())
                        } else {
                            Err(DemuxError::InvalidCue)
                        };
                    }
                    if self.cues.last().is_some_and(|x| x.pts_us > c.pts_us) {
                        return Err(DemuxError::InvalidCue);
                    }
                    if self.cues.len() >= self.limits.cues {
                        return Err(DemuxError::Limit(self.at));
                    }
                    self.cues.push(c)
                }
            }
            _ => {}
        }
        Ok(())
    }
    /// Stop before the first cluster so a seek never needs to load its payload.
    pub fn read_header(&mut self) -> Result<bool> {
        if self.local.offset == 0 {
            self.scan(true)?;
        }
        Ok(self.local.offset != 0)
    }
    pub fn poll(&mut self) -> Result<DemuxStep> {
        self.scan(false)
    }
    fn scan(&mut self, header_only: bool) -> Result<DemuxStep> {
        if self.seeking.take().is_some() {
            self.header = PartialHeader::default();
        }
        for _ in 0..4096 {
            if let Some(p) = self.next_packet()? {
                return Ok(DemuxStep::Packet(p));
            }
            let at = self.at;
            let bad = || DemuxError::Malformed(at);
            let limit = || DemuxError::Limit(at);
            let parent = self.stack.last().map_or(0, |p| p.id);
            let bound = self.stack.last().map_or(self.end, |p| p.end);
            if at == bound {
                if let Some(e) = self.stack.pop() {
                    self.finish(e.id)?;
                    continue;
                }
                if self.base == 0
                    || !self.tracks.iter().any(|t| t.kind == 1)
                    || self.local.offset == 0
                {
                    return Err(bad());
                }
                return Ok(DemuxStep::End);
            }
            let (id, start, end, unknown) = match &self.local.partial {
                Some(p) => (p.id, p.start, p.end, false),
                None => self.header.header(&mut self.reader, at, bound)?,
            };
            if parent == CLUSTER
                && self.stack.last().unwrap().unknown
                && matches!(id, CLUSTER | CUES | TRACKS | INFO | 0x1254c367 | 0x114d9b74)
            {
                self.stack.pop();
                self.finish(CLUSTER)?;
                continue;
            }
            if (at == 0 && id != EBML) || (parent == 0 && !matches!(id, EBML | SEG | 0xec)) {
                return Err(bad());
            }
            if matches!(
                id,
                EBML | SEG
                    | INFO
                    | TRACKS
                    | 0xae
                    | 0xe0
                    | 0xe1
                    | 0x55b0
                    | CLUSTER
                    | 0xa0
                    | CUES
                    | 0xbb
                    | 0xb7
                    | 0x114d9b74
                    | 0x4dbb
            ) {
                if self.stack.len() >= self.limits.depth {
                    return Err(limit());
                }
                match id {
                    EBML if at != 0 => return Err(bad()),
                    0xe0 | 0xe1 if parent != 0xae => return Err(bad()),
                    0x55b0 if parent != 0xe0 => return Err(bad()),
                    0xbb if parent != CUES => return Err(bad()),
                    0xb7 if parent != 0xbb => return Err(bad()),
                    SEG => {
                        if !self.doctype || self.base != 0 || parent != 0 {
                            return Err(bad());
                        }
                        self.base = start;
                        self.segment_end = end
                    }
                    TRACKS | CUES | INFO | CLUSTER if parent != SEG => return Err(bad()),
                    0xae => {
                        if parent != TRACKS || self.tracks.len() >= self.limits.tracks {
                            return Err(limit());
                        }
                        self.track = Track {
                            bit_depth: 8,
                            channels: 1,
                            ..Default::default()
                        }
                    }
                    CLUSTER => {
                        self.local = ClusterState {
                            offset: at,
                            ..Default::default()
                        };
                    }
                    0xa0 => {
                        if parent != CLUSTER {
                            return Err(bad());
                        }
                        self.local.reference = false;
                        self.local.padding = 0;
                        self.local.duration = None
                    }
                    0xbb => self.cue = PendingCue::default(),
                    0xb7 => {
                        self.cue.track = None;
                        self.cue.cluster = None
                    }
                    _ => {}
                }
                self.stack.push(Element { id, end, unknown });
                self.at = start;
                if header_only && id == CLUSTER {
                    return Ok(DemuxStep::Yield);
                }
                continue;
            }
            let size = end - start;
            let max = match id {
                0x6d80 | 0x5035 => return Err(DemuxError::UnsupportedEncoding),
                0xa1 if parent != 0xa0 || self.local.group.is_some() => return Err(bad()),
                0xa3 if parent != CLUSTER => return Err(bad()),
                0xa1 | 0xa3 => self.limits.packet,
                0x63a2 => self.limits.private,
                0x4282 | 0x86 | 0x22b59c | 0x22b59d => 4096,
                0x54b0 | 0x54ba => 8,
                0x42f7 | 0x42f2 | 0x42f3 | 0x4285 | 0x2ad7b1 | 0x4489 | 0xd7 | 0x83 | 0xb0
                | 0xba | 0x23e383 | 0x56aa | 0x56bb | 0x9f | 0x55b1 | 0x55b2 | 0x55b9 | 0x55ba
                | 0x55bb | 0x54aa | 0x54bb | 0x54cc | 0x54dd | 0xe7 | 0x9b | 0xfb | 0xb3 | 0xf7
                | 0xf1 | 0x75a2 => 8,
                _ => {
                    self.at = end;
                    continue;
                }
            };
            if size > max as u64 {
                return Err(limit());
            }
            // Keep the filled prefix across a residency miss. Retrying from the
            // beginning can livelock when a packet spans more than two chunks.
            let PartialElement {
                bytes: mut b,
                filled,
                ..
            } = self.local.partial.take().unwrap_or_else(|| PartialElement {
                id,
                start,
                end,
                bytes: vec![0; size as usize],
                filled: 0,
            });
            if let Err(error) = read(&mut self.reader, start + filled as u64, &mut b[filled..]) {
                if let DemuxError::NeedSegment(off) = error {
                    self.local.partial = Some(PartialElement {
                        id,
                        start,
                        end,
                        bytes: b,
                        filled: (off - start) as usize,
                    });
                }
                return Err(error);
            }
            if !matches!(id, 0xa1 | 0xa3) && self.local.offset == 0 {
                self.metadata += b.len();
                if self.metadata > 8 << 20 {
                    return Err(limit());
                }
            }
            let n = uint(&b[..b.len().min(8)]);
            let small = || u8::try_from(n).map_err(|_| bad());
            let num = || u32::try_from(n).map_err(|_| bad());
            let t = &mut self.track;
            match id {
                0x4282 => {
                    if parent != EBML || b != b"webm" {
                        return Err(bad());
                    }
                    self.doctype = true
                }
                0x42f7 if n != 1 => return Err(bad()),
                0x42f2 | 0x4285 if n > 4 => return Err(bad()),
                0x42f3 if n > 8 => return Err(bad()),
                0x2ad7b1 => {
                    if n == 0 || parent != INFO {
                        return Err(bad());
                    }
                    self.scale = n
                }
                0x4489 if parent != INFO || self.duration_ticks.is_some() => return Err(bad()),
                0x4489 => {
                    let ticks = match size {
                        0 => 0.,
                        4 => f32::from_bits(n as u32) as f64,
                        8 => f64::from_bits(n),
                        _ => return Err(bad()),
                    };
                    if !ticks.is_finite() || ticks < 0.0 {
                        return Err(bad());
                    }
                    self.duration_ticks = Some(ticks);
                }
                0x9b | 0xfb | 0x75a2 if parent != 0xa0 => return Err(bad()),
                0xe7 if parent != CLUSTER || self.local.time.is_some() => return Err(bad()),
                0xb3 if parent != 0xbb => return Err(bad()),
                0xf1 | 0xf7 if parent != 0xb7 => return Err(bad()),
                0x86 | 0x63a2 | 0xd7 | 0x83 if parent != 0xae => return Err(bad()),
                0x22b59c | 0x22b59d => t.language = String::from_utf8(b).map_err(|_| bad())?,
                0x54b0 => t.display[0] = num()?,
                0x54ba => t.display[1] = num()?,
                0xd7 => t.number = num()?,
                0x83 => t.kind = small()?,
                0x86 => t.codec = String::from_utf8(b).map_err(|_| bad())?,
                0x63a2 => t.private = b,
                0xb0 => t.width = num()?,
                0xba => t.height = num()?,
                0x23e383 => t.default_ns = n,
                0x56aa => t.delay_ns = n,
                0x56bb => t.preroll_ns = n,
                0x9f => t.channels = small()?,
                0x55b2 => t.bit_depth = small()?,
                0x55b1 => t.color[0] = small()?,
                0x55b9 => t.color[1] = small()?,
                0x55ba => t.color[2] = small()?,
                0x55bb => t.color[3] = small()?,
                0x54cc => t.crop[0] = num()?,
                0x54bb => t.crop[1] = num()?,
                0x54dd => t.crop[2] = num()?,
                0x54aa => t.crop[3] = num()?,
                0xe7 => self.local.time = Some(n),
                0x9b => self.local.duration = Some(n),
                0xfb => self.local.reference = true,
                0x75a2 if size == 0 => self.local.padding = 0,
                0x75a2 => {
                    let shift = 64 - size * 8;
                    self.local.padding = ((n << shift) as i64) >> shift;
                }
                0xa1 | 0xa3 => {
                    let block = block::parse(b, at, self.limits.packet)?;
                    if id == 0xa1 {
                        self.local.group = Some(block)
                    } else {
                        let key = block.key;
                        self.emit(block, key)?
                    }
                }
                0xb3 => self.cue.time = Some(n),
                0xf7 => self.cue.track = Some(num()?),
                0xf1 => self.cue.cluster = Some(n),
                _ => {}
            }
            self.at = end;
        }
        Ok(DemuxStep::Yield)
    }
}
