use super::*;

pub(super) fn probe_image(
    path: &Path,
    limits: &ProbeLimits,
    mut report: ProbeReport,
) -> ProbeReport {
    let header_bytes = match read_prefix(path, 65_536) {
        Ok(b) => b,
        Err(error) => {
            failure(
                &mut report,
                ProbeStatus::Error,
                "nara.probe.read_error",
                format!("Failed to read image header: {error}"),
            );
            return report;
        }
    };
    let parsed = parse_image_header(&header_bytes);
    if let Some(facts) = parsed.clone() {
        report.image = Some(facts);
    }
    let is_hdr = matches!(
        parsed.as_ref().map(|facts| facts.format.as_str()),
        Some("hdr" | "exr")
    ) || report.detected_kind == nara_asset_core::HDR_IMAGE_IMPORTER;
    let image_byte_cap = if is_hdr && limits.max_image_bytes == ProbeLimits::DEFAULT.max_image_bytes
    {
        limits.max_main_file_bytes
    } else {
        limits.max_image_bytes
    };
    if report.file_bytes > image_byte_cap {
        let observed = report.file_bytes;
        return fail_limit(
            report,
            ProbeLimitKind::ImageBytes,
            image_byte_cap,
            Some(observed),
            format!(
                "Image file size ({observed} bytes) exceeds image cap ({image_byte_cap} bytes)"
            ),
        );
    }
    let Some(facts) = parsed else {
        failure(
            &mut report,
            ProbeStatus::InvalidInput,
            "nara.probe.invalid_image_header",
            "Could not parse image container header (PNG/KTX2/JPEG/WebP/HDR/EXR)",
        );
        return report;
    };
    if facts.width == 0 || facts.height == 0 {
        failure(
            &mut report,
            ProbeStatus::InvalidInput,
            "nara.probe.invalid_image_header",
            "Image reports zero width or height",
        );
        return report;
    }
    if facts.width > limits.max_image_dimension || facts.height > limits.max_image_dimension {
        let max_dim = u64::from(facts.width.max(facts.height));
        return fail_limit(
            report,
            ProbeLimitKind::ImageDimension,
            u64::from(limits.max_image_dimension),
            Some(max_dim),
            format!(
                "Image dimensions {}x{} exceed max dimension {}",
                facts.width, facts.height, limits.max_image_dimension
            ),
        );
    }
    if facts.texels > limits.max_image_texels {
        return fail_limit(
            report,
            ProbeLimitKind::ImageTexels,
            limits.max_image_texels,
            Some(facts.texels),
            format!(
                "Image texel count {} exceeds cap {}",
                facts.texels, limits.max_image_texels
            ),
        );
    }
    let bpp = u64::from(facts.channels.unwrap_or(4))
        * u64::from(facts.bit_depth.unwrap_or(8).div_ceil(8));
    let decoded = facts.texels.saturating_mul(bpp.max(1));
    if decoded > limits.max_decoded_buffer_bytes {
        return fail_limit(
            report,
            ProbeLimitKind::DecodedBuffers,
            limits.max_decoded_buffer_bytes,
            Some(decoded),
            format!(
                "Decoded image buffer ({decoded} bytes) exceeds cap ({} bytes)",
                limits.max_decoded_buffer_bytes
            ),
        );
    }
    report
}

fn parse_image_header(bytes: &[u8]) -> Option<ProbeImageFacts> {
    // PNG: 8-byte signature + IHDR chunk (length 13, "IHDR", width u32 BE, height u32 BE, bit_depth, color_type)
    if bytes.len() >= 26 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        let bit_depth = bytes[24];
        let channels = match bytes[25] {
            0 => 1,
            2 => 3,
            3 => 1,
            4 => 2,
            6 => 4,
            _ => 4,
        };
        return Some(ProbeImageFacts {
            format: "png".into(),
            width,
            height,
            texels: u64::from(width) * u64::from(height),
            channels: Some(channels),
            bit_depth: Some(bit_depth),
            mip_levels: Some(1),
        });
    }
    // KTX2: 12-byte magic + vkFormat(4) + typeSize(4) + pixelWidth(4) + pixelHeight(4) + pixelDepth(4) + layerCount(4) + faceCount(4) + levelCount(4)
    if bytes.len() >= 44 && &bytes[0..12] == b"\xabKTX 20\xbb\r\n\x1a\n" {
        let width = u32::from_le_bytes(bytes[20..24].try_into().ok()?);
        let height = u32::from_le_bytes(bytes[24..28].try_into().ok()?).max(1);
        let mips = u32::from_le_bytes(bytes[40..44].try_into().ok()?).max(1);
        return Some(ProbeImageFacts {
            format: "ktx2".into(),
            width,
            height,
            texels: u64::from(width) * u64::from(height),
            channels: Some(4),
            bit_depth: Some(8),
            mip_levels: Some(mips),
        });
    }
    // WebP: RIFF....WEBP + VP8 / VP8L / VP8X
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        let dims = if chunk == b"VP8X" {
            let w = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let h = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            Some((w, h, 4))
        } else if chunk == b"VP8L" && bytes[20] == 0x2f {
            let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h, 4))
        } else if chunk == b"VP8 " && &bytes[23..26] == b"\x9d\x01\x2a" {
            let w = u32::from(u16::from_le_bytes(bytes[26..28].try_into().ok()?) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes(bytes[28..30].try_into().ok()?) & 0x3FFF);
            Some((w, h, 3))
        } else {
            None
        };
        if let Some((width, height, channels)) = dims {
            return Some(ProbeImageFacts {
                format: "webp".into(),
                width,
                height,
                texels: u64::from(width) * u64::from(height),
                channels: Some(channels),
                bit_depth: Some(8),
                mip_levels: Some(1),
            });
        }
    }
    // JPEG: SOI (FF D8), scan for SOF0..SOF3 / SOF5..SOF7 / SOF9..SOF11 / SOF13..SOF15
    if bytes.len() >= 12 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 8 {
                let bit_depth = bytes[i + 2];
                let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                let channels = bytes[i + 7];
                return Some(ProbeImageFacts {
                    format: "jpeg".into(),
                    width,
                    height,
                    texels: u64::from(width) * u64::from(height),
                    channels: Some(channels),
                    bit_depth: Some(bit_depth),
                    mip_levels: Some(1),
                });
            }
            i += seg_len;
        }
    }
    // Radiance HDR: "#?RADIANCE" or "#?RGBE", header attributes until blank line, then "-Y H +X W".
    if bytes.starts_with(b"#?RADIANCE") || bytes.starts_with(b"#?RGBE") {
        let mut pos = 0usize;
        let next_line = |pos: &mut usize| -> Option<&[u8]> {
            if *pos >= bytes.len() {
                return None;
            }
            let start = *pos;
            let rel = bytes[start..].iter().position(|&b| b == b'\n')?;
            *pos = start + rel + 1;
            let mut line = &bytes[start..start + rel];
            if line.ends_with(b"\r") {
                line = &line[..line.len() - 1];
            }
            Some(line)
        };
        let _sig = next_line(&mut pos)?;
        loop {
            let line = next_line(&mut pos)?;
            if line.is_empty() {
                break;
            }
        }
        let dims = std::str::from_utf8(next_line(&mut pos)?).ok()?;
        let mut parts = dims.split_whitespace();
        let tag1 = parts.next()?;
        let val1: u32 = parts.next()?.parse().ok()?;
        let tag2 = parts.next()?;
        let val2: u32 = parts.next()?.parse().ok()?;
        let (width, height) = match (tag1, tag2) {
            ("-Y" | "+Y", "+X" | "-X") => (val2, val1),
            ("+X" | "-X", "-Y" | "+Y") => (val1, val2),
            _ => return None,
        };
        return Some(ProbeImageFacts {
            format: "hdr".into(),
            width,
            height,
            texels: u64::from(width) * u64::from(height),
            channels: Some(4),
            bit_depth: Some(16),
            mip_levels: Some(1),
        });
    }
    // OpenEXR: magic 76 2F 31 01 + version u32 LE + null-terminated attributes containing displayWindow/dataWindow.
    if bytes.len() >= 8 && bytes[0..4] == [0x76, 0x2F, 0x31, 0x01] {
        let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        if (version & 0xFF) != 2 || (version & 0x800) != 0 {
            return None;
        }
        let mut pos = 8usize;
        let mut display_dims: Option<(u32, u32)> = None;
        let mut data_dims: Option<(u32, u32)> = None;
        let parse_box2i = |payload: &[u8]| -> Option<(u32, u32)> {
            if payload.len() != 16 {
                return None;
            }
            let x_min = i32::from_le_bytes(payload[0..4].try_into().ok()?);
            let y_min = i32::from_le_bytes(payload[4..8].try_into().ok()?);
            let x_max = i32::from_le_bytes(payload[8..12].try_into().ok()?);
            let y_max = i32::from_le_bytes(payload[12..16].try_into().ok()?);
            let w = i64::from(x_max)
                .checked_sub(i64::from(x_min))?
                .checked_add(1)?;
            let h = i64::from(y_max)
                .checked_sub(i64::from(y_min))?
                .checked_add(1)?;
            if w <= 0 || h <= 0 {
                return None;
            }
            Some((
                u32::try_from(w).unwrap_or(u32::MAX),
                u32::try_from(h).unwrap_or(u32::MAX),
            ))
        };
        while pos < bytes.len() {
            if bytes[pos] == 0 {
                break;
            }
            let name_end = pos + bytes[pos..].iter().position(|&b| b == 0)?;
            let name = &bytes[pos..name_end];
            pos = name_end + 1;
            let type_end = pos + bytes[pos..].iter().position(|&b| b == 0)?;
            let attr_type = &bytes[pos..type_end];
            pos = type_end + 1;
            if pos + 4 > bytes.len() {
                return None;
            }
            let len =
                usize::try_from(i32::from_le_bytes(bytes[pos..pos + 4].try_into().ok()?)).ok()?;
            pos += 4;
            let payload_end = pos.checked_add(len)?;
            if payload_end > bytes.len() {
                return None;
            }
            let payload = &bytes[pos..payload_end];
            pos = payload_end;
            if name == b"displayWindow" && attr_type == b"box2i" {
                display_dims = Some(parse_box2i(payload)?);
            } else if name == b"dataWindow" && attr_type == b"box2i" {
                data_dims = Some(parse_box2i(payload)?);
            }
        }
        let (dw, dh) = display_dims?;
        let (width, height) = match data_dims {
            Some((w, h)) => (dw.max(w), dh.max(h)),
            None => (dw, dh),
        };
        return Some(ProbeImageFacts {
            format: "exr".into(),
            width,
            height,
            texels: u64::from(width).saturating_mul(u64::from(height)),
            channels: Some(4),
            bit_depth: Some(16),
            mip_levels: Some(1),
        });
    }
    None
}
