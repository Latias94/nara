use super::*;

pub(super) fn quantize_clip_time(clip: &SkeletalClipAsset, seconds: f64, fps: f64) -> (i64, f64) {
    let duration = clip.duration_secs_f64();
    if !seconds.is_finite() || duration <= 0.0 {
        return (0, 0.0);
    }
    // Keep interior indices exactly representable and reserve i64::MAX for the endpoint.
    let fps = fps.min((1_u64 << 52) as f64 / duration);
    if clip.is_looping() {
        let frame_count = ((duration * fps).round() as i64).max(1);
        let wrapped = seconds.rem_euclid(duration);
        let frame = ((wrapped * fps).floor() as i64).rem_euclid(frame_count);
        let quantized_seconds = (frame as f64) / fps;
        (frame, quantized_seconds.min(duration))
    } else {
        if seconds <= 0.0 {
            return (0, 0.0);
        }
        if seconds >= duration {
            return (NON_LOOPING_END_FRAME, duration);
        }
        let frame = (seconds * fps).round() as i64;
        let quantized_seconds = (frame as f64) / fps;
        if quantized_seconds >= duration {
            (NON_LOOPING_END_FRAME, duration)
        } else {
            (frame, quantized_seconds.max(0.0))
        }
    }
}

pub(super) fn scale_inheritance_tag(policy: ScaleInheritance) -> u8 {
    match policy {
        ScaleInheritance::FullAffine => 0,
        ScaleInheritance::IgnoreParentScale => 1,
    }
}

// Deterministic FNV-1a 64-bit hashes so cache keys are stable across runs and targets.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv_bytes(mut state: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        state ^= u64::from(b);
        state = state.wrapping_mul(FNV_PRIME);
    }
    state
}

pub(super) fn hash_bytes(bytes: &[u8]) -> u64 {
    fnv_bytes(FNV_OFFSET, bytes)
}

pub(super) fn hash_u16_slice(values: &[u16]) -> u64 {
    let mut state = fnv_bytes(FNV_OFFSET, &(values.len() as u64).to_le_bytes());
    for &v in values {
        state = fnv_bytes(state, &v.to_le_bytes());
    }
    state
}

pub(super) fn hash_compiled_layout(layout: &CompiledSkinLayout) -> u64 {
    let mut state = FNV_OFFSET;
    state = fnv_bytes(state, &(layout.bone_count() as u64).to_le_bytes());
    for &p in layout.parents_u16() {
        state = fnv_bytes(state, &p.to_le_bytes());
    }
    for tr in layout.afterpose_skeleton().rest_locals() {
        for f in tr
            .translation
            .to_array()
            .into_iter()
            .chain(tr.rotation.to_array())
            .chain(tr.scale.to_array())
        {
            state = fnv_bytes(state, &(f + 0.0).to_bits().to_le_bytes());
        }
    }
    state = fnv_bytes(state, &(layout.palette_len() as u64).to_le_bytes());
    for &bone in layout.palette_bones_u16() {
        state = fnv_bytes(state, &bone.to_le_bytes());
    }
    for inv in layout.inverse_bind() {
        for f in inv.to_cols_array() {
            state = fnv_bytes(state, &(f + 0.0).to_bits().to_le_bytes());
        }
    }
    if let Some(binding) = layout.clip_binding() {
        state = fnv_bytes(state, &[1]);
        state = fnv_bytes(state, &hash_clip_binding(binding.as_ref()).to_le_bytes());
    } else {
        state = fnv_bytes(state, &[0]);
    }
    state
}

pub(super) fn hash_clip_binding(binding: ClipBindingRef<'_>) -> u64 {
    let mut state = FNV_OFFSET;
    match binding {
        ClipBindingRef::Identity { joint_count } => {
            state = fnv_bytes(state, &[0]);
            state = fnv_bytes(state, &(joint_count as u64).to_le_bytes());
        }
        ClipBindingRef::Mapped {
            target_joint_count,
            track_to_joint,
            missing_policy,
            coverage_mask,
        } => {
            state = fnv_bytes(state, &[1]);
            state = fnv_bytes(state, &(target_joint_count as u64).to_le_bytes());
            state = fnv_bytes(state, &[missing_policy as u8]);
            state = fnv_bytes(state, &(track_to_joint.len() as u64).to_le_bytes());
            for &j in track_to_joint {
                state = fnv_bytes(state, &j.to_le_bytes());
            }
            if let Some(mask) = coverage_mask {
                state = fnv_bytes(state, &[1]);
                for &word in mask {
                    state = fnv_bytes(state, &word.to_le_bytes());
                }
            } else {
                state = fnv_bytes(state, &[0]);
            }
        }
    }
    state
}
