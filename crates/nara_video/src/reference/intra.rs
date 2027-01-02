use super::*;
const HEADER: &[u8; 6] = b"NVI0\x01\x00";
const MAX: usize = 96 << 20;
#[derive(Default)]
pub struct IntraVideoDecoder {
    config: Option<VideoStreamConfig>,
    generation: Option<StreamGeneration>,
    credit: usize,
    frames: VecDeque<DecodedVideoFrame>,
}
impl IntraVideoDecoder {
    pub fn encode(f: &DecodedVideoFrame) -> Result<Vec<u8>, VideoError> {
        if f.validate()? > MAX
            || expanded_bytes(&f.pixel_format.layout(f.coded_size)?) > MAX
            || f.pixel_format == PixelFormat::P010
        {
            return Err(VideoError::Budget);
        }
        let FrameStorage::Cpu(p) = &f.storage else {
            return Err(VideoError::InvalidFrame);
        };
        let mut out = HEADER.to_vec();
        out.extend([f.pixel_format as u8, p.0.len() as u8]);
        for d in f.coded_size {
            out.extend(d.to_le_bytes())
        }
        out.extend(f.pts.0.to_le_bytes());
        out.extend(
            u32::try_from(f.duration.as_micros())
                .map_err(|_| VideoError::InvalidFrame)?
                .to_le_bytes(),
        );
        let v = f.visible_rect;
        for value in [
            v.x,
            v.y,
            v.width,
            v.height,
            f.display_size[0],
            f.display_size[1],
            f.rotation as u32,
        ] {
            out.extend(value.to_le_bytes());
        }
        for plane in &p.0 {
            for y in 0..plane.rows {
                let original = plane.row(y).unwrap();
                let start = out.len();
                let mut row = original;
                while let Some(&v) = row.first() {
                    let n = row.iter().take(65535).take_while(|&&x| x == v).count();
                    out.extend((n as u16).to_le_bytes());
                    out.push(v);
                    row = &row[n..];
                    // Zero at the start of a row escapes to a verbatim row.
                    if out.len() - start > original.len() + 2 {
                        out.truncate(start);
                        out.extend([0, 0]);
                        out.extend(original);
                        break;
                    }
                }
                if out.len() > 8 << 20 {
                    return Err(VideoError::Budget);
                }
            }
        }
        Ok(out)
    }
    pub fn decode(
        c: &VideoStreamConfig,
        g: StreamGeneration,
        mut b: &[u8],
    ) -> Result<DecodedVideoFrame, VideoError> {
        let err = || VideoError::InvalidPacket;
        let layout = c.format.layout(c.coded_size)?;
        if c.codec != VideoCodec::Intra
            || c.format == PixelFormat::P010
            || b.len() > 8 << 20
            || b.len() < 56
            || &b[..6] != HEADER
            || b[6] != c.format as u8
            || b[7] as usize != layout.len()
            || b[8..12] != c.coded_size[0].to_le_bytes()
            || b[12..16] != c.coded_size[1].to_le_bytes()
            || expanded_bytes(&layout) > MAX
        {
            return Err(err());
        }
        let pts = MediaTime(i64::from_le_bytes(b[16..24].try_into().unwrap()));
        let duration =
            Duration::from_micros(u32::from_le_bytes(b[24..28].try_into().unwrap()).into());
        let field = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let visible_rect = VisibleRect {
            x: field(28),
            y: field(32),
            width: field(36),
            height: field(40),
        };
        let display_size = [field(44), field(48)];
        let rotation = match field(52) {
            0 => Rotation::R0,
            90 => Rotation::R90,
            180 => Rotation::R180,
            270 => Rotation::R270,
            _ => return Err(err()),
        };
        validate_frame_geometry(c.coded_size, visible_rect, display_size)?;
        b = &b[56..];
        let min_payload_bytes = min_encoded_payload_bytes(&layout).ok_or_else(err)?;
        if b.len() < min_payload_bytes {
            return Err(err());
        }
        let mut planes = Vec::with_capacity(layout.len());
        for (w, h) in layout {
            let capacity = plane_capacity(w, h)?;
            let mut data = Vec::new();
            data.try_reserve_exact(capacity)
                .map_err(|_| VideoError::Budget)?;
            for _ in 0..h {
                if let Some(tail) = b.strip_prefix(&[0, 0]) {
                    let (row, rest) = tail.split_at_checked(w).ok_or_else(err)?;
                    data.extend_from_slice(row);
                    b = rest;
                    continue;
                }
                let mut left = w;
                while left > 0 {
                    let [lo, hi, v] = *b.first_chunk::<3>().ok_or_else(err)?;
                    b = &b[3..];
                    let n = u16::from_le_bytes([lo, hi]) as usize;
                    if n == 0 || n > left {
                        return Err(err());
                    }
                    data.resize(data.len() + n, v);
                    left -= n;
                }
            }
            planes.push(Plane {
                bytes: data.into(),
                offset: 0,
                stride: w,
                row_bytes: w,
                rows: h,
            })
        }
        if !b.is_empty() {
            return Err(err());
        }
        let frame = DecodedVideoFrame {
            stream_generation: g,
            pts,
            duration,
            coded_size: c.coded_size,
            display_size,
            visible_rect,
            rotation,
            pixel_format: c.format,
            color: c.color,
            storage: FrameStorage::Cpu(CpuPlanes(planes)),
        };
        frame.validate()?;
        Ok(frame)
    }
}
impl VideoDecoder for IntraVideoDecoder {
    type Lease = ();
    fn capabilities(&self) -> DecoderCapabilities {
        DecoderCapabilities {
            codecs: &[VideoCodec::Intra],
            formats: &[PixelFormat::I420, PixelFormat::Nv12, PixelFormat::Rgba8],
            external: false,
            max_size: 16384,
            max_frames: 3,
        }
    }
    fn configure(&mut self, c: &VideoStreamConfig) -> Result<(), VideoError> {
        if c.codec != VideoCodec::Intra || c.format == PixelFormat::P010 {
            return Err(VideoError::UnsupportedCodec);
        }
        self.frames.clear();
        self.config = Some(c.clone());
        self.credit = 3;
        Ok(())
    }
    fn set_output_credit(&mut self, n: usize) {
        self.credit = n.min(3)
    }
    fn enqueue(&mut self, p: EncodedVideoPacket) -> Result<EnqueueResult, VideoError> {
        let config = self.config.as_ref().ok_or(VideoError::InvalidState)?;
        if self.generation.is_some_and(|g| g != p.generation) {
            return Err(VideoError::StaleGeneration);
        }
        if self.frames.len() >= self.credit {
            return Ok(EnqueueResult::Backpressure(p));
        }
        self.frames
            .push_back(Self::decode(config, p.generation, &p.data)?);
        Ok(EnqueueResult::Accepted)
    }
    fn poll_frame(&mut self) -> Result<Option<DecodedVideoFrame>, VideoError> {
        if self.credit == 0 {
            return Ok(None);
        }
        let frame = self.frames.pop_front();
        if frame.is_some() {
            self.credit -= 1;
        }
        Ok(frame)
    }
    fn drain_eos(&mut self) -> Result<bool, VideoError> {
        Ok(self.frames.is_empty())
    }
    fn reset(&mut self, generation: StreamGeneration) -> Result<(), VideoError> {
        self.generation = Some(generation);
        self.credit = 0;
        self.frames.clear();
        self.config = None;
        Ok(())
    }
}
/// Color bars, stepped gray, continuous ramp, moving marker and asymmetric corners.
pub fn test_pattern(c: &VideoStreamConfig, index: u32) -> Result<DecodedVideoFrame, VideoError> {
    let layout = c.format.layout(c.coded_size)?;
    if c.format == PixelFormat::P010 || expanded_bytes(&layout) > MAX {
        return Err(VideoError::Budget);
    }
    let [width, height] = c.coded_size.map(|x| x as usize);
    let mut planes = Vec::with_capacity(layout.len());
    for (i, (w, h)) in layout.into_iter().enumerate() {
        let mut data = Vec::with_capacity(w * h);
        let components = match (c.format, i) {
            (PixelFormat::Rgba8, _) => 4,
            (PixelFormat::Nv12, 1) => 2,
            _ => 1,
        };
        for y in 0..h {
            for x in 0..w / components {
                let (x, y) = if i == 0 { (x, y) } else { (2 * x, 2 * y) };
                let ramp = (255 * x / width) as u8;
                let rgb = if (x < 12 || x + 12 >= width) && (y < 12 || y + 12 >= height) {
                    [
                        if x < 12 { 255 } else { 0 },
                        if y < 12 { 255 } else { 0 },
                        80,
                    ]
                } else if x.abs_diff((index as usize % width) * 7 % width) < 4 {
                    [255, 70, 30]
                } else if y * 4 >= height * 3 {
                    [ramp; 3]
                } else if y * 2 >= height {
                    [ramp / 32 * 32; 3]
                } else {
                    let k = 7 - 7 * x / width;
                    [
                        if k & 2 > 0 { 191 } else { 0 },
                        if k & 4 > 0 { 191 } else { 0 },
                        if k & 1 > 0 { 191 } else { 0 },
                    ]
                };
                if components == 4 {
                    data.extend(rgb);
                    data.push(255);
                    continue;
                }
                let [r, g, b] = rgb.map(f64::from);
                let (kr, kb) = if c.color.matrix == MatrixCoefficients::Bt709 {
                    (0.2126, 0.0722)
                } else {
                    (0.299, 0.114)
                };
                let l = kr * r + (1. - kr - kb) * g + kb * b;
                let limited = c.color.range == ColorRange::Limited;
                let s = if limited { 112. / 255. } else { 0.5 };
                let yuv = [
                    if limited { 16. + l * 219. / 255. } else { l },
                    128. + (b - l) * s / (1. - kb),
                    128. + (r - l) * s / (1. - kr),
                ];
                data.extend(yuv[i..i + components].iter().map(|x| x.round() as u8));
            }
        }
        planes.push(Plane {
            bytes: data.into(),
            offset: 0,
            stride: w,
            row_bytes: w,
            rows: h,
        })
    }
    Ok(DecodedVideoFrame {
        stream_generation: StreamGeneration(1),
        pts: MediaTime(i64::from(index) * 33333),
        duration: Duration::from_micros(33333),
        coded_size: c.coded_size,
        display_size: c.coded_size,
        visible_rect: VisibleRect::full(c.coded_size),
        rotation: Rotation::R0,
        pixel_format: c.format,
        color: c.color,
        storage: FrameStorage::Cpu(CpuPlanes(planes)),
    })
}

fn plane_capacity(w: usize, h: usize) -> Result<usize, VideoError> {
    w.checked_mul(h).ok_or(VideoError::InvalidPacket)
}

fn min_encoded_payload_bytes(layout: &[(usize, usize)]) -> Option<usize> {
    layout.iter().try_fold(0usize, |acc, &(w, h)| {
        let row_min = w.div_ceil(usize::from(u16::MAX)).checked_mul(3)?;
        acc.checked_add(row_min.checked_mul(h)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_config(format: PixelFormat, coded_size: [u32; 2]) -> VideoStreamConfig {
        VideoStreamConfig {
            codec: VideoCodec::Intra,
            coded_size,
            format,
            color: ColorInfo::default(),
            profile: 0,
            bit_depth: 8,
            codec_private: Vec::new(),
        }
    }

    #[test]
    fn decode_nv12_i420_rgba8_exact_plane_parity() {
        for format in [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::Rgba8] {
            for coded_size in [[31, 15], [64, 36]] {
                let config = stream_config(format, coded_size);
                let layout = format.layout(coded_size).unwrap();
                let original = test_pattern(&config, 3).unwrap();
                let encoded = IntraVideoDecoder::encode(&original).unwrap();
                let decoded =
                    IntraVideoDecoder::decode(&config, StreamGeneration(7), &encoded).unwrap();
                let (FrameStorage::Cpu(expected), FrameStorage::Cpu(actual)) =
                    (original.storage, decoded.storage)
                else {
                    panic!("expected CPU planes");
                };
                assert_eq!(actual.0.len(), layout.len());
                for ((exp, got), (w, h)) in expected.0.iter().zip(&actual.0).zip(layout) {
                    assert_eq!(got.bytes.len(), w * h);
                    assert_eq!(got.stride, w);
                    assert_eq!(got.row_bytes, w);
                    assert_eq!(got.rows, h);
                    assert_eq!(got.bytes, exp.bytes);
                }
            }
        }
    }

    #[test]
    fn decode_rejects_overflow_and_oversized_dimensions() {
        assert_eq!(
            plane_capacity(usize::MAX, 2),
            Err(VideoError::InvalidPacket)
        );

        // 16384x16384 RGBA8 passes PixelFormat::layout but exceeds MAX expanded bytes.
        let oversized = stream_config(PixelFormat::Rgba8, [16384, 16384]);
        let mut header = Vec::from(*HEADER);
        header.extend([PixelFormat::Rgba8 as u8, 1]);
        header.extend(16384u32.to_le_bytes());
        header.extend(16384u32.to_le_bytes());
        header.resize(56, 0);
        assert_eq!(
            IntraVideoDecoder::decode(&oversized, StreamGeneration(1), &header).unwrap_err(),
            VideoError::InvalidPacket
        );

        // Header claiming u32::MAX dimensions against a valid stream config fails cleanly.
        let valid = stream_config(PixelFormat::Nv12, [32, 32]);
        let mut bad_dims = Vec::from(*HEADER);
        bad_dims.extend([PixelFormat::Nv12 as u8, 2]);
        bad_dims.extend(u32::MAX.to_le_bytes());
        bad_dims.extend(u32::MAX.to_le_bytes());
        bad_dims.resize(56, 0);
        assert_eq!(
            IntraVideoDecoder::decode(&valid, StreamGeneration(1), &bad_dims).unwrap_err(),
            VideoError::InvalidPacket
        );
    }

    fn build_header(
        format: PixelFormat,
        coded_size: [u32; 2],
        visible_rect: VisibleRect,
        display_size: [u32; 2],
    ) -> Vec<u8> {
        let planes = format.layout(coded_size).unwrap().len() as u8;
        let mut out = HEADER.to_vec();
        out.extend([format as u8, planes]);
        for d in coded_size {
            out.extend(d.to_le_bytes());
        }
        out.extend(0i64.to_le_bytes()); // pts
        out.extend(0u32.to_le_bytes()); // duration
        for value in [
            visible_rect.x,
            visible_rect.y,
            visible_rect.width,
            visible_rect.height,
            display_size[0],
            display_size[1],
            Rotation::R0 as u32,
        ] {
            out.extend(value.to_le_bytes());
        }
        assert_eq!(out.len(), 56);
        out
    }

    #[test]
    fn decode_rejects_truncated_and_invalid_geometry_96mib_packets_before_allocating() {
        // 4096x6144 RGBA8 = 96 MiB exact; 16384x1536 RGBA8 = 96 MiB with row_bytes = 65536 (> u16::MAX).
        for coded_size in [[4096, 6144], [16384, 1536]] {
            let config = stream_config(PixelFormat::Rgba8, coded_size);
            let layout = config.format.layout(coded_size).unwrap();
            assert_eq!(expanded_bytes(&layout), MAX);
            let min_payload = min_encoded_payload_bytes(&layout).unwrap();

            // Truncated 56-byte header-only packet rejects before any plane allocation.
            let header = build_header(
                PixelFormat::Rgba8,
                coded_size,
                VisibleRect::full(coded_size),
                coded_size,
            );
            for _ in 0..256 {
                assert_eq!(
                    IntraVideoDecoder::decode(&config, StreamGeneration(1), &header).unwrap_err(),
                    VideoError::InvalidPacket
                );
            }

            // Partial payload one byte shy of the mathematical minimum also rejects immediately.
            let mut short_payload = header.clone();
            short_payload.resize(56 + min_payload - 1, 0);
            assert_eq!(
                IntraVideoDecoder::decode(&config, StreamGeneration(1), &short_payload)
                    .unwrap_err(),
                VideoError::InvalidPacket
            );

            // Invalid visible_rect and display_size reject with InvalidFrame before allocating planes.
            let invalid_geometries = [
                (
                    VisibleRect {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: coded_size[1],
                    },
                    coded_size,
                ),
                (
                    VisibleRect {
                        x: 0,
                        y: 0,
                        width: coded_size[0],
                        height: 0,
                    },
                    coded_size,
                ),
                (
                    VisibleRect {
                        x: 1,
                        y: 0,
                        width: coded_size[0],
                        height: coded_size[1],
                    },
                    coded_size,
                ),
                (
                    VisibleRect {
                        x: u32::MAX,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                    coded_size,
                ),
                (
                    VisibleRect {
                        x: 0,
                        y: 1,
                        width: coded_size[0],
                        height: coded_size[1],
                    },
                    coded_size,
                ),
                (VisibleRect::full(coded_size), [0, coded_size[1]]),
                (VisibleRect::full(coded_size), [coded_size[0], 0]),
            ];
            for (visible_rect, display_size) in invalid_geometries {
                let bad_geom =
                    build_header(PixelFormat::Rgba8, coded_size, visible_rect, display_size);
                assert_eq!(
                    IntraVideoDecoder::decode(&config, StreamGeneration(1), &bad_geom).unwrap_err(),
                    VideoError::InvalidFrame
                );
            }
        }
    }

    #[test]
    fn decode_accepts_exact_minimum_two_run_rle_row_at_65536_row_bytes() {
        // 16384x1 RGBA8 has w = 65536 = u16::MAX + 1, requiring 2 RLE runs (6 bytes) minimum.
        let config = stream_config(PixelFormat::Rgba8, [16384, 1]);
        let layout = config.format.layout(config.coded_size).unwrap();
        assert_eq!(min_encoded_payload_bytes(&layout), Some(6));
        let frame = DecodedVideoFrame {
            stream_generation: StreamGeneration(1),
            pts: MediaTime(0),
            duration: Duration::from_micros(16_667),
            coded_size: config.coded_size,
            display_size: config.coded_size,
            visible_rect: VisibleRect::full(config.coded_size),
            rotation: Rotation::R0,
            pixel_format: PixelFormat::Rgba8,
            color: config.color,
            storage: FrameStorage::Cpu(CpuPlanes(vec![Plane {
                bytes: vec![0x5a; 65536].into(),
                offset: 0,
                stride: 65536,
                row_bytes: 65536,
                rows: 1,
            }])),
        };
        let encoded = IntraVideoDecoder::encode(&frame).unwrap();
        assert_eq!(encoded.len(), 56 + 6);
        let decoded = IntraVideoDecoder::decode(&config, StreamGeneration(2), &encoded).unwrap();
        let FrameStorage::Cpu(planes) = decoded.storage else {
            panic!("expected CPU planes");
        };
        assert_eq!(planes.0[0].bytes.len(), 65536);
        assert!(planes.0[0].bytes.iter().all(|&byte| byte == 0x5a));
        assert_eq!(
            IntraVideoDecoder::decode(&config, StreamGeneration(2), &encoded[..56 + 5])
                .unwrap_err(),
            VideoError::InvalidPacket
        );
    }
}
