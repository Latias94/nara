use super::*;

/// Builds a validated lossless `PCLIP` v0.1 [`SkeletalClipAsset`] from dense per-frame local
/// transforms (1..=16 frames, single segment), useful for procedural crowd clips and tests.
pub fn build_uncompressed_skeletal_clip(
    frames: &[Vec<nara_scene_data::spatial::Transform>],
    fps: u32,
    looping: bool,
) -> Result<SkeletalClipAsset, CrowdEvalError> {
    use prepose::format::{self, optional_flags as opt, required_features as req};

    let logical_frames = u32::try_from(frames.len()).unwrap_or(0);
    if !(1..=16).contains(&logical_frames) || fps == 0 {
        return Err(CrowdEvalError::InvalidClipInput);
    }
    let joint_count = frames[0].len();
    // Two 16-bit joint counts and at most 16 frames bound all offsets and bit counts.
    if !(1..=u16::MAX as usize).contains(&joint_count)
        || frames.iter().any(|f| f.len() != joint_count)
    {
        return Err(CrowdEvalError::InvalidClipInput);
    }
    let full_mask = format::full_resident_mask(logical_frames as u8);
    let mut req_features = if looping { req::LOOP_WRAP } else { 0 };
    let mut opt_flags = opt::ALL_STORED_SCALES_UNIT | opt::UNIFORM_SCALE_ONLY;
    for tr in frames.iter().flatten() {
        let scale = tr.scale;
        if !tr.translation.is_finite() || !scale.is_finite() || !tr.rotation.is_finite() {
            return Err(CrowdEvalError::InvalidClipInput);
        }
        if scale != Vec3::ONE {
            req_features |= req::HAS_ANIMATED_SCALE;
            opt_flags &= !opt::ALL_STORED_SCALES_UNIT;
        }
        if scale.x != scale.y || scale.y != scale.z {
            opt_flags &= !opt::UNIFORM_SCALE_ONLY;
        }
        if scale.x * scale.y * scale.z < 0.0 {
            opt_flags |= opt::HAS_NEGATIVE_SCALE;
        }
    }
    let has_scale = req_features & req::HAS_ANIMATED_SCALE != 0;
    let channels = &[4, 3, 3][..2 + usize::from(has_scale)];
    let stride = joint_count * channels.iter().sum::<usize>();
    let mut words: Vec<u32> = vec![0u32; format::FRONT_MATTER_WORDS];
    let mut sections = [(0u32, 0u32); format::SECTION_COUNT];

    let sec0_off = words.len() as u32;
    let cw = joint_count.div_ceil(16);
    let groups = joint_count.div_ceil(32);
    // Class 10 (animated) in each occupied two-bit slot, zero in padding and constant channels.
    for _ in channels {
        for first in (0..joint_count).step_by(16) {
            words.push(0xaaaa_aaaau32 >> (2 * (16 - (joint_count - first).min(16))));
        }
    }
    if !has_scale {
        words.resize(words.len() + cw, 0);
    }
    words.resize(words.len() + 3 * groups, 0);
    for ch in 0..3 {
        words.extend((0..groups).map(|g| {
            if ch < channels.len() {
                (g as u32 * 32) << 16
            } else {
                0
            }
        }));
    }
    sections[0] = (sec0_off, words.len() as u32 - sec0_off);

    let sec2_off = words.len() as u32;
    let range_words = 2 * stride;
    words.resize(words.len() + range_words, 0);
    sections[2] = (sec2_off, range_words as u32);

    let sec3_off = words.len() as u32;
    words.extend(std::iter::repeat_n(0u32, format::SEGMENT_DESC_WORDS));
    sections[3] = (sec3_off, format::SEGMENT_DESC_WORDS as u32);

    let fmt_off = words.len() as u32;
    let width_count = joint_count * channels.len();
    for first in (0..width_count).step_by(4) {
        words.push(u32::from_le_bytes(std::array::from_fn(|i| {
            match first + i {
                j if j < joint_count => format::WIDTH_QUAT_F32,
                j if j < width_count => format::WIDTH_RAW,
                _ => 0,
            }
        })));
    }
    let prefix_off = words.len() as u32;
    let mut bits_per_frame = 0;
    for &width in channels {
        let bits = width * 32;
        words.extend(
            (0..joint_count)
                .step_by(8)
                .map(|j| (bits_per_frame + j * bits) as u32),
        );
        bits_per_frame += joint_count * bits;
    }
    let bits_per_frame = bits_per_frame as u32;
    let anim_off = words.len() as u32;
    words
        .try_reserve(frames.len() * stride)
        .map_err(|_| CrowdEvalError::InvalidClipInput)?;
    let canon_bits = |v: f32| (v + 0.0).to_bits();
    for frame in frames {
        words.extend(
            frame
                .iter()
                .flat_map(|t| t.orientation().normalize().to_array().map(canon_bits)),
        );
        words.extend(
            frame
                .iter()
                .flat_map(|t| t.translation.to_array().map(canon_bits)),
        );
        if has_scale {
            words.extend(
                frame
                    .iter()
                    .flat_map(|t| t.scale.to_array().map(canon_bits)),
            );
        }
    }
    sections[4] = (fmt_off, words.len() as u32 - fmt_off);

    let s3 = sec3_off as usize;
    words[s3..s3 + 8].copy_from_slice(&[
        logical_frames,
        full_mask,
        bits_per_frame,
        fmt_off,
        0,
        prefix_off,
        anim_off,
        bits_per_frame * full_mask.count_ones(),
    ]);
    words.resize(words.len().next_multiple_of(4), 0);
    let total_words = words.len() as u32;
    let version = u32::from(format::VERSION_MAJOR) | (u32::from(format::VERSION_MINOR) << 16);
    words[..10].copy_from_slice(&[
        format::MAGIC,
        version,
        total_words,
        req_features,
        opt_flags,
        joint_count as u32,
        logical_frames,
        fps,
        1,
        1,
    ]);
    words[10] = u32::from(format::SEGMENT_SHIFT_16)
        | (u32::from(format::DefaultPoseSource::Identity as u8) << 8)
        | (u32::from(format::AdditiveMode::None as u8) << 16);
    words[11] = 0x1234_5678;
    words[12] = 0x9ABC_DEF0;
    words[13] = (joint_count as u32) | ((joint_count as u32) << 16);
    words[14] = if has_scale { joint_count as u32 } else { 0 };
    for (dst, (off, len)) in words[format::COMMON_HEADER_WORDS..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(sections)
    {
        dst.copy_from_slice(&[off, len]);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(words.len() * 4)
        .map_err(|_| CrowdEvalError::InvalidClipInput)?;
    bytes.extend(words.into_iter().flat_map(u32::to_le_bytes));
    let hash = format::compute_content_hash(&bytes);
    bytes[15 * 4..16 * 4].copy_from_slice(&hash.to_le_bytes());
    Ok(SkeletalClipAsset::from_bytes(bytes)?)
}
