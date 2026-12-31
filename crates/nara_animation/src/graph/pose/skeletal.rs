use super::*;
use afterpose::Transform as Local;
use prepose::{LocalPose, PoseBlender};

pub(super) struct SkeletalBlendScratch {
    rest: LocalPose,
    source: LocalPose,
    blended: LocalPose,
    accumulator: prepose::PoseAccumulator,
}

fn convert(dst: &mut LocalPose, src: &[Local]) {
    let mut target = dst.as_mut();
    for (i, &t) in src.iter().enumerate() {
        target.set_transform(i, crate::skeletal_clip::afterpose_to_prepose_transform(t));
    }
}

impl PoseScratch {
    pub(super) fn blend_skeletal(
        &mut self,
        poses: &mut [(f64, Pose)],
    ) -> Result<Option<SkeletalPoseOutput>, AnimationGraphError> {
        let mut inputs = poses
            .iter()
            .enumerate()
            .filter_map(|(i, (w, p))| (*w > 0.).then_some((i, *w, p.skeletal.as_ref()?)));
        let Some((index, weight, first)) = inputs.next() else {
            return Ok(None);
        };
        let count = first.locals.len();
        let mut need_reference = !first.ref_locals.is_empty() || !first.ref_scalars.is_empty();
        let mut total = weight;
        let mut scalar_count = first.scalars.len();
        let mut single = true;
        for (_, w, pose) in inputs {
            if pose.locals.len() != count {
                return Err(AnimationGraphError::SkeletalSample(format!(
                    "cannot blend skeletal poses with mismatched joint counts ({count} vs {})",
                    pose.locals.len()
                )));
            }
            need_reference |= !pose.ref_locals.is_empty() || !pose.ref_scalars.is_empty();
            single = false;
            total += w;
            scalar_count = scalar_count.max(pose.scalars.len());
        }
        if single {
            return Ok(poses[index].1.skeletal.take());
        }
        let mut output = self.take_skeletal(first.rest_locals.clone());
        if self
            .blender
            .as_ref()
            .is_some_and(|s| s.rest.as_ref().joint_count() != count)
        {
            self.blender = None;
        }
        let scratch = self.blender.get_or_insert_with(|| SkeletalBlendScratch {
            rest: LocalPose::identity(count, true),
            source: LocalPose::identity(count, true),
            blended: LocalPose::identity(count, true),
            accumulator: prepose::PoseAccumulator::new(count, true),
        });
        convert(&mut scratch.rest, &output.rest_locals);
        let inv = 1. / total;
        let layers = || {
            poses
                .iter()
                .filter_map(|(w, p)| (*w > 0.).then_some(((*w * inv) as f32, p.skeletal.as_ref()?)))
        };
        // Stream each source once per channel in graph order. Only one converted pose is live.
        let config = prepose::BlendModeConfig {
            threshold: 1e-6,
            ..Default::default()
        };
        let error = |e: prepose::BlendError| AnimationGraphError::SkeletalSample(e.to_string());
        for (reference, out) in [(false, &mut output.locals), (true, &mut output.ref_locals)] {
            out.clear();
            if reference && !need_reference {
                continue;
            }
            if count == 0 {
                continue;
            }
            let mut acc = scratch.accumulator.as_mut();
            PoseBlender::begin(&mut acc);
            for (weight, pose) in layers() {
                convert(
                    &mut scratch.source,
                    if reference {
                        if pose.ref_locals.is_empty() {
                            &pose.rest_locals
                        } else {
                            &pose.ref_locals
                        }
                    } else {
                        &pose.locals
                    },
                );
                let layer = prepose::BlendLayer {
                    pose: scratch.source.as_ref(),
                    weight,
                    joint_mask: None,
                    coverage_mask: None,
                };
                PoseBlender::accumulate_layer(&mut acc, layer, config.simd_mode).map_err(error)?;
            }
            PoseBlender::finalize(
                &acc,
                scratch.rest.as_ref(),
                &config,
                &mut scratch.blended.as_mut(),
            )
            .map_err(error)?;
            out.resize(count, Local::IDENTITY);
            scratch
                .blended
                .as_ref()
                .write_to_writer(&mut crate::skeletal_clip::AfterposePoseWriter(out));
        }
        for (reference, out) in [
            (false, &mut output.scalars),
            (true, &mut output.ref_scalars),
        ] {
            out.clear();
            if reference && !need_reference {
                continue;
            }
            out.resize(scalar_count, 0.);
            for (w, pose) in layers() {
                let src = if reference {
                    &pose.ref_scalars
                } else {
                    &pose.scalars
                };
                for (a, b) in out.iter_mut().zip(src) {
                    *a += b * w;
                }
            }
        }
        output.validate()?;
        Ok(Some(output))
    }
}

fn interpolate(a: &mut Local, b: Local, w: f32) {
    let rotation = if a.rotation.dot(b.rotation) < 0. {
        -b.rotation
    } else {
        b.rotation
    };
    *a = Local::new(
        a.translation.lerp(b.translation, w),
        a.rotation.slerp(rotation, w).normalize(),
        a.scale.lerp(b.scale, w),
    );
}

fn additive_transform(a: Local, b: Local, ref_tr: Local, jw: f32) -> Local {
    let add_scale_axis = |base_s: f32, val_s: f32, ref_s: f32, jw: f32| -> f32 {
        if ref_s == 0.0 {
            return base_s;
        }
        let ratio = (f64::from(val_s) / f64::from(ref_s)).abs();
        let w64 = f64::from(jw);
        (f64::from(base_s) * (1.0 - w64 + ratio * w64)) as f32
    };
    let dt = b.translation - ref_tr.translation;
    let mut change = (ref_tr.rotation.conjugate() * b.rotation).normalize();
    if change.w < 0.0 {
        change = -change;
    }
    let add_rot = Quat::IDENTITY.slerp(change, jw).normalize();
    let out_scale = nara_core::Vec3::new(
        add_scale_axis(a.scale.x, b.scale.x, ref_tr.scale.x, jw),
        add_scale_axis(a.scale.y, b.scale.y, ref_tr.scale.y, jw),
        add_scale_axis(a.scale.z, b.scale.z, ref_tr.scale.z, jw),
    );
    Local::new(
        a.translation + dt * jw,
        (a.rotation * add_rot).normalize(),
        out_scale,
    )
}

pub(super) fn layer_skeletal_output(
    base: &mut SkeletalPoseOutput,
    upper: &SkeletalPoseOutput,
    mode: LayerMode,
    weight: f32,
    joint_mask: Option<&[f32]>,
    scalar_mask_weight: f32,
) -> Result<(), AnimationGraphError> {
    if base.locals.len() != upper.locals.len() {
        return Err(AnimationGraphError::SkeletalSample(format!(
            "cannot layer skeletal poses with mismatched joint counts ({} vs {})",
            base.locals.len(),
            upper.locals.len()
        )));
    }
    let layer_w = weight.clamp(0., 1.);
    for (i, (a, &b)) in base.locals.iter_mut().zip(&upper.locals).enumerate() {
        let w = (layer_w * joint_mask.and_then(|m| m.get(i)).copied().unwrap_or(1.)).clamp(0., 1.);
        if w <= 0. {
            continue;
        }
        match mode {
            LayerMode::Override => {
                interpolate(a, b, w);
                if let (Some(r), Some(&s)) = (base.ref_locals.get_mut(i), upper.ref_locals.get(i)) {
                    interpolate(r, s, w);
                }
            }
            LayerMode::Additive => {
                *a = additive_transform(
                    *a,
                    b,
                    upper.ref_locals.get(i).copied().unwrap_or(Local::IDENTITY),
                    w,
                )
            }
        }
    }
    let w = (layer_w * scalar_mask_weight).clamp(0., 1.);
    if w > 0. {
        for (reference, dst, src) in [
            (false, &mut base.scalars, &upper.scalars),
            (true, &mut base.ref_scalars, &upper.ref_scalars),
        ] {
            if reference && mode == LayerMode::Additive {
                continue;
            }
            dst.resize(dst.len().max(src.len()), 0.);
            for (i, (a, &b)) in dst.iter_mut().zip(src).enumerate() {
                match mode {
                    LayerMode::Override => *a = *a * (1. - w) + b * w,
                    LayerMode::Additive => {
                        *a += (b - upper.ref_scalars.get(i).copied().unwrap_or(0.)) * w
                    }
                }
            }
        }
    }
    base.validate()
}
