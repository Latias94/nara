use nara_asset::ImportError;
use prepose::ValidationLimits as PreposeValidationLimits;
use prepose_cook::{RawClip, RawKeyframeTrack};

const GRID_SNAP_TOLERANCE_SEC: f64 = 1e-5;

/// Normalizes a `RawClip`'s rational sample rate, snaps `f32`-widened timestamps within `1e-5` s
/// onto exact uniform-grid instants, and ensures the final grid frame covers `>= max_sparse_time`
/// so `prepose-cook`'s uniform resampler never truncates `STEP` final keys or collapses short clips.
pub(super) fn normalize_raw_clip_sampling(raw: &mut RawClip) -> Result<(), ImportError> {
    let max_sparse = max_sparse_timestamp(raw);
    let max_time = max_sparse.max(raw.duration_sec.unwrap_or(0.0));
    if max_time <= 0.0 {
        return Ok(());
    }

    let (num, den) = choose_sample_rate(max_time, raw.sample_rate_num, raw.sample_rate_den);
    validate_grid(max_time, num, den)?;
    raw.sample_rate_num = num;
    raw.sample_rate_den = den;

    snap_clip_sparse_timestamps(raw, num, den);

    let snapped_max_sparse = max_sparse_timestamp(raw);
    let rate = f64::from(num) / f64::from(den);
    if let Some(duration) = &mut raw.duration_sec {
        let k = (*duration * rate).round();
        let grid_t = exact_frame_time(k, num, den);
        if (*duration - grid_t).abs() <= GRID_SNAP_TOLERANCE_SEC {
            *duration = grid_t;
        }
    }

    if snapped_max_sparse > 0.0 {
        let effective_duration = raw.duration_sec.unwrap_or(0.0).max(snapped_max_sparse);
        let rounded_last = validate_grid(effective_duration, num, den)?.round() as usize;
        if rounded_last == 0 || exact_frame_time(rounded_last as f64, num, den) < snapped_max_sparse
        {
            let mut last = validate_grid(snapped_max_sparse, num, den)?.ceil().max(1.) as usize;
            if exact_frame_time(last as f64, num, den) < snapped_max_sparse {
                last = last
                    .checked_add(1)
                    .ok_or_else(|| ImportError::adapter("animation frame overflow"))?;
            }
            if last >= PreposeValidationLimits::default().max_frames as usize
                || exact_frame_time(last as f64, num, den) < snapped_max_sparse
            {
                return Err(ImportError::adapter("sparse animation exceeds frame limit"));
            }
            raw.duration_sec = Some(exact_frame_time(last as f64, num, den));
        }
    }
    Ok(())
}
fn validate_grid(time: f64, num: u32, den: u32) -> Result<f64, ImportError> {
    let frames = time * (f64::from(num) / f64::from(den));
    let last = f64::from(
        PreposeValidationLimits::default()
            .max_frames
            .saturating_sub(1),
    );
    if !frames.is_finite() || frames < 0. || frames > last {
        return Err(ImportError::adapter("sparse animation exceeds frame limit"));
    }
    Ok(frames)
}

/// Computes the exact IEEE-754 frame instant matching `prepose-cook::preprocess::frame_time`.
fn exact_frame_time(frame: f64, num: u32, den: u32) -> f64 {
    (frame * f64::from(den)) / f64::from(num)
}

fn choose_sample_rate(max_time: f64, default_num: u32, default_den: u32) -> (u32, u32) {
    let max_last = f64::from(
        PreposeValidationLimits::default()
            .max_frames
            .saturating_sub(1),
    );
    let default_rate = f64::from(default_num) / f64::from(default_den);
    if max_time >= 1.0 / default_rate {
        if aligns_to_grid(max_time, default_num, default_den) {
            return (default_num, default_den);
        }
        for &(num, den) in &[(60_u32, 1_u32), (120_u32, 1_u32)] {
            let rate = f64::from(num) / f64::from(den);
            if max_time * rate <= max_last && aligns_to_grid(max_time, num, den) {
                return (num, den);
            }
        }
        return (default_num, default_den);
    }

    // Short clip (`0 < max_time < 1 / default_rate`): prefer a standard rate if it aligns
    // cleanly with at least 2 frames; otherwise derive an exact rational rate so frame 1 lands
    // directly on `max_time`.
    for &(num, den) in &[(30_u32, 1_u32), (60_u32, 1_u32), (120_u32, 1_u32)] {
        let rate = f64::from(num) / f64::from(den);
        if (max_time * rate).round() >= 1.0 && aligns_to_grid(max_time, num, den) {
            return (num, den);
        }
    }

    let us = (max_time * 1_000_000.0).round();
    if us >= 1.0 && us <= f64::from(u32::MAX) {
        let den_u64 = us as u64;
        let g = gcd_u64(1_000_000, den_u64);
        let num = (1_000_000 / g) as u32;
        let den = (den_u64 / g) as u32;
        if num > 0 && den > 0 {
            return (num, den);
        }
    }

    let num = (1.0 / max_time).ceil().clamp(30.0, 1_000_000.0) as u32;
    (num, 1)
}

fn aligns_to_grid(time: f64, num: u32, den: u32) -> bool {
    let rate = f64::from(num) / f64::from(den);
    let k = (time * rate).round();
    (time - exact_frame_time(k, num, den)).abs() <= GRID_SNAP_TOLERANCE_SEC
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn max_sparse_timestamp(raw: &RawClip) -> f64 {
    fn track_max<T>(track: &RawKeyframeTrack<T>) -> f64 {
        match track {
            RawKeyframeTrack::Sparse { times_sec, .. } => times_sec.last().copied().unwrap_or(0.0),
            RawKeyframeTrack::Uniform(_) => 0.0,
        }
    }
    let mut max_t = 0.0_f64;
    for joint in &raw.joints {
        if let Some(t) = &joint.rotation {
            max_t = max_t.max(track_max(t));
        }
        if let Some(t) = &joint.translation {
            max_t = max_t.max(track_max(t));
        }
        if let Some(t) = &joint.scale {
            max_t = max_t.max(track_max(t));
        }
    }
    if let Some(root) = &raw.root_motion {
        max_t = max_t.max(track_max(&root.translations));
        max_t = max_t.max(track_max(&root.rotations));
    }
    for scalar in &raw.scalars {
        max_t = max_t.max(track_max(&scalar.values));
    }
    max_t
}

fn snap_clip_sparse_timestamps(raw: &mut RawClip, num: u32, den: u32) {
    fn snap_track<T>(track: &mut RawKeyframeTrack<T>, num: u32, den: u32) {
        if let RawKeyframeTrack::Sparse { times_sec, .. } = track {
            let rate = f64::from(num) / f64::from(den);
            let len = times_sec.len();
            for i in 0..len {
                let t = times_sec[i];
                let grid_t = exact_frame_time((t * rate).round(), num, den);
                if (t - grid_t).abs() <= GRID_SNAP_TOLERANCE_SEC {
                    let after_prev = i == 0 || grid_t > times_sec[i - 1];
                    let before_next = i + 1 == len || grid_t < times_sec[i + 1];
                    if after_prev && before_next {
                        times_sec[i] = grid_t;
                    }
                }
            }
        }
    }
    for joint in &mut raw.joints {
        if let Some(t) = &mut joint.rotation {
            snap_track(t, num, den);
        }
        if let Some(t) = &mut joint.translation {
            snap_track(t, num, den);
        }
        if let Some(t) = &mut joint.scale {
            snap_track(t, num, den);
        }
    }
    if let Some(root) = &mut raw.root_motion {
        snap_track(&mut root.translations, num, den);
        snap_track(&mut root.rotations, num, den);
    }
    for scalar in &mut raw.scalars {
        snap_track(&mut scalar.values, num, den);
    }
}

#[test]
fn extreme_sparse_time_rejected_before_integer_conversion() {
    for t in [usize::MAX as f64, f64::MAX, f64::INFINITY] {
        assert!(validate_grid(t, 30, 1).is_err());
    }
}
