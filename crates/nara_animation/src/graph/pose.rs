use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, hash_map::Entry},
    time::Duration,
};

use nara_core::{Color, EntityUuid, Quat, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, Schema};

use super::{
    AnimationGraphError, BoneMask, LayerMode,
    root_motion::{mirror_rotation, yaw_free_tilt},
};
use crate::{KeyframeValue, PropertyAnimationError, PropertyTrack, player::BlendValue};
use nara_scene::spatial::Transform;

mod bindings;
mod motion;
#[cfg(test)]
#[path = "../../tests/unit/animation/graph/pose/tests.rs"]
mod tests;

pub(super) use bindings::{BindingFields, Bindings, Field, VectorPath};
pub(super) use motion::{Motion, MotionBlend, MotionScratch};

type Fields = HashMap<usize, Sample>;

#[cfg(feature = "skeletal-3d")]
#[derive(Clone, Debug)]
pub(super) struct SkeletalPoseOutput {
    pub(super) locals: Vec<afterpose::Transform>,
    pub(super) ref_locals: Vec<afterpose::Transform>,
    pub(super) scalars: Vec<f32>,
    pub(super) ref_scalars: Vec<f32>,
    pub(super) rest_locals: std::sync::Arc<[afterpose::Transform]>,
}

#[cfg(feature = "skeletal-3d")]
impl SkeletalPoseOutput {
    pub(super) fn validate(&self) -> Result<(), AnimationGraphError> {
        if self.locals.iter().chain(&self.ref_locals).all(|t| {
            t.translation.is_finite()
                && t.scale.is_finite()
                && t.rotation.is_finite()
                && t.rotation.length_squared() > 0.0
        }) && self
            .scalars
            .iter()
            .chain(&self.ref_scalars)
            .all(|v| v.is_finite())
        {
            Ok(())
        } else {
            Err(AnimationGraphError::NonFiniteSample)
        }
    }
}

pub(super) struct Pose {
    pub(super) fields: Fields,
    pub(super) motion: Option<Motion>,
    pub(super) phase_cycles: f64,
    #[cfg(feature = "skeletal-3d")]
    pub(super) skeletal: Option<SkeletalPoseOutput>,
}

pub(super) struct Sample {
    pub(super) value: KeyframeValue,
    reference: KeyframeValue,
    authored: Option<EntityUuid>,
    pub(super) uses_rest: bool,
    pub(super) restore_native: bool,
}

impl Sample {
    pub(super) fn new(
        value: KeyframeValue,
        reference: KeyframeValue,
        authored: Option<EntityUuid>,
    ) -> Self {
        Self {
            value,
            reference,
            authored,
            uses_rest: false,
            restore_native: false,
        }
    }

    pub(super) fn release(rest: KeyframeValue) -> Self {
        let mut sample = Self::new(rest.clone(), rest, None);
        sample.restore_native = true;
        sample
    }

    fn from_rest(upper: &Self, binding: &Field, fields: BindingFields<'_>) -> Option<Self> {
        let mut rest = binding.rest_in_kind(&upper.value)?;
        if let KeyframeValue::Quat(rotation) = &mut rest {
            if !rotation.is_finite() {
                return None;
            }
            *rotation = Transform {
                rotation: *rotation,
                ..Transform::IDENTITY
            }
            .orientation();
            if fields.is_planar_owner_rotation(binding) {
                *rotation = yaw_free_tilt(*rotation);
            }
        }
        Some(Self::rest(rest, upper.authored))
    }

    fn rest(rest: KeyframeValue, authored: Option<EntityUuid>) -> Self {
        Self {
            value: rest.clone(),
            reference: rest,
            authored,
            uses_rest: true,
            restore_native: false,
        }
    }

    fn axis(
        &self,
        axis: usize,
        authored: Option<EntityUuid>,
        binding: &Field,
    ) -> Result<Self, AnimationGraphError> {
        let read = |value| {
            vector_channel(value, axis)
                .map(KeyframeValue::F32)
                .ok_or_else(|| PropertyAnimationError::WrongValue(binding.path.clone()))
        };
        Ok(Self {
            value: read(&self.value)?,
            reference: read(&self.reference)?,
            authored,
            uses_rest: self.uses_rest,
            restore_native: self.restore_native,
        })
    }

    fn merge_axis(
        &mut self,
        axis: usize,
        sample: &Self,
        binding: &Field,
    ) -> Result<(), AnimationGraphError> {
        merge_vector_channel(&mut self.value, &sample.value, axis)
            .and_then(|()| merge_vector_channel(&mut self.reference, &sample.reference, axis))
            .ok_or_else(|| PropertyAnimationError::WrongValue(binding.path.clone()))?;
        Ok(())
    }

    fn use_rotation_channels(&mut self) {
        for value in [&mut self.value, &mut self.reference] {
            if let KeyframeValue::Quat(rotation) = value {
                *value = KeyframeValue::Vec4(Vec4::from(*rotation));
            }
        }
    }
}

pub(super) fn vector_channel(value: &KeyframeValue, axis: usize) -> Option<f32> {
    let channels: &[f32] = match value {
        KeyframeValue::Vec2(value) => value.as_ref(),
        KeyframeValue::Vec3(value) => value.as_ref(),
        KeyframeValue::Vec4(value) => value.as_ref(),
        KeyframeValue::Quat(value) => return value.to_array().get(axis).copied(),
        _ => return None,
    };
    channels.get(axis).copied()
}

pub(super) fn merge_vector_channel(
    value: &mut KeyframeValue,
    upper: &KeyframeValue,
    axis: usize,
) -> Option<()> {
    let KeyframeValue::F32(upper) = *upper else {
        return None;
    };
    // Rotation axes are raw authored channels. Quaternion interpolation requires unit inputs.
    if let KeyframeValue::Quat(rotation) = value {
        *value = KeyframeValue::Vec4(Vec4::from(*rotation));
    }
    let channels: &mut [f32] = match value {
        KeyframeValue::Vec2(value) => value.as_mut(),
        KeyframeValue::Vec3(value) => value.as_mut(),
        KeyframeValue::Vec4(value) => value.as_mut(),
        _ => return None,
    };
    *channels.get_mut(axis)? = upper;
    Some(())
}

#[derive(Default)]
pub(super) struct PoseScratch {
    #[cfg(feature = "skeletal-3d")]
    skeletal_pool: Vec<SkeletalPoseOutput>,
    #[cfg(feature = "skeletal-3d")]
    blender: Option<SkeletalBlendScratch>,
    fields: Vec<Fields>,
    inputs: Vec<Vec<(f64, Pose)>>,
    mixed: HashMap<usize, MixedSample>,
    axes: Vec<AxisOverlap>,
    projected_axes: HashMap<usize, [Option<AxisProjection>; 4]>,
    projected_samples: Vec<(usize, Sample)>,
    rotation_channels: HashSet<usize>,
}

struct MixedSample {
    value: BlendValue<'static>,
    reference: BlendValue<'static>,
    authored: Option<EntityUuid>,
    uses_rest: bool,
}

#[derive(Clone, Copy)]
struct AxisOverlap {
    key: usize,
    parent: usize,
    axis: usize,
}

#[derive(Clone, Copy)]
struct AxisProjection {
    key: usize,
    authored: Option<EntityUuid>,
}

impl AxisOverlap {
    fn find(key: usize, fields: BindingFields<'_>) -> Option<Self> {
        let field = fields.field(key);
        let path = field.path.segments();
        if path.len() == 2
            && let Some(VectorPath::Axis(axis)) = field.vector_path()
        {
            let parent = fields.find(field, &path[..1])?;
            Some(Self { key, parent, axis })
        } else {
            None
        }
    }

    fn fold(self, pose: &mut Pose, fields: BindingFields<'_>) -> Result<(), AnimationGraphError> {
        let upper = pose.fields.remove(&self.key).expect("collected axis");
        let lower = pose
            .fields
            .get_mut(&self.parent)
            .expect("collected whole vector");
        lower.merge_axis(self.axis, &upper, fields.field(self.key))
    }
}

impl PoseScratch {
    pub(super) fn take(&mut self) -> Pose {
        Pose {
            fields: self.fields.pop().unwrap_or_default(),
            motion: None,
            phase_cycles: 0.0,
            #[cfg(feature = "skeletal-3d")]
            skeletal: None,
        }
    }

    #[cfg(feature = "skeletal-3d")]
    pub(super) fn recycle_skeletal(&mut self, sample: SkeletalPoseOutput) {
        self.skeletal_pool.push(sample);
    }
    #[cfg(feature = "skeletal-3d")]
    pub(super) fn take_skeletal(
        &mut self,
        rest: std::sync::Arc<[afterpose::Transform]>,
    ) -> SkeletalPoseOutput {
        if let Some(mut sample) = self.skeletal_pool.pop() {
            sample.rest_locals = rest;
            sample
        } else {
            SkeletalPoseOutput {
                locals: vec![],
                ref_locals: vec![],
                scalars: vec![],
                ref_scalars: vec![],
                rest_locals: rest,
            }
        }
    }
    pub(super) fn recycle(&mut self, mut pose: Pose) {
        pose.fields.clear();
        #[cfg(feature = "skeletal-3d")]
        {
            if let Some(s) = pose.skeletal.take() {
                self.recycle_skeletal(s);
            }
        }
        self.fields.push(pose.fields);
    }

    pub(super) fn take_inputs(&mut self) -> Vec<(f64, Pose)> {
        self.inputs.pop().unwrap_or_default()
    }

    pub(super) fn recycle_inputs(&mut self, mut inputs: Vec<(f64, Pose)>) {
        for (_, pose) in inputs.drain(..) {
            self.recycle(pose);
        }
        self.inputs.push(inputs);
    }

    pub(super) fn fold_axes(
        &mut self,
        pose: &mut Pose,
        fields: BindingFields<'_>,
    ) -> Result<(), AnimationGraphError> {
        self.axes.clear();
        self.axes
            .extend(pose.fields.iter().filter_map(|(&key, axis)| {
                let overlap = AxisOverlap::find(key, fields)?;
                let whole = pose.fields.get(&overlap.parent)?;
                (axis.authored == whole.authored && fields.can_fold_axes(fields.field(key)))
                    .then_some(overlap)
            }));
        for overlap in self.axes.drain(..) {
            overlap.fold(pose, fields)?;
        }
        Ok(())
    }

    pub(super) fn blend(
        &mut self,
        poses: &mut Vec<(f64, Pose)>,
        fields: BindingFields<'_>,
    ) -> Result<Pose, AnimationGraphError> {
        self.blend_with(poses, fields, false)
    }

    pub(super) fn crossfade(
        &mut self,
        poses: &mut Vec<(f64, Pose)>,
        fields: BindingFields<'_>,
    ) -> Result<Pose, AnimationGraphError> {
        self.blend_with(poses, fields, true)
    }

    fn blend_with(
        &mut self,
        poses: &mut Vec<(f64, Pose)>,
        fields: BindingFields<'_>,
        ordered_rotations: bool,
    ) -> Result<Pose, AnimationGraphError> {
        let add = if ordered_rotations {
            BlendValue::add_ordered_rotation
        } else {
            BlendValue::add
        };
        self.mixed.clear();
        self.rotation_channels.clear();
        self.projected_axes.clear();
        for (_, pose) in poses.iter().filter(|(weight, _)| *weight > 0.0) {
            for (&key, sample) in &pose.fields {
                let binding = fields.field(key);
                if matches!(
                    binding.native_rest,
                    Some(crate::player::staging::NativeRest::CameraHeight(None))
                ) && binding.rest().is_err()
                    && poses
                        .iter()
                        .any(|(weight, other)| *weight > 0. && !other.fields.contains_key(&key))
                {
                    return Err(binding.missing_rest());
                }
                if let Some(overlap) = AxisOverlap::find(key, fields) {
                    self.projected_axes.entry(overlap.parent).or_default()[overlap.axis]
                        .get_or_insert(AxisProjection {
                            key,
                            authored: sample.authored,
                        });
                    if fields.field(overlap.parent).is_whole_rotation() {
                        self.rotation_channels.insert(overlap.parent);
                    }
                } else if matches!(sample.value, KeyframeValue::Vec4(_))
                    && fields.field(key).is_whole_rotation()
                {
                    self.rotation_channels.insert(key);
                }
            }
        }
        #[cfg(feature = "skeletal-3d")]
        let mut skeletal_inputs: Vec<(f64, SkeletalPoseOutput)> = Vec::new();
        for (weight, mut pose) in poses.drain(..) {
            if weight > 0.0 {
                #[cfg(feature = "skeletal-3d")]
                if let Some(skeletal) = pose.skeletal.take() {
                    skeletal_inputs.push((weight, skeletal));
                }
                // Each source contributes once per axis. An explicit channel takes precedence
                // over the same source's whole vector, and other sources fill it by projection.
                self.projected_samples.clear();
                for (&key, whole) in &pose.fields {
                    let Some(axes) = self.projected_axes.get(&key) else {
                        continue;
                    };
                    for (axis, projection) in axes.iter().enumerate() {
                        if let Some(AxisProjection { key, authored }) = *projection
                            && !pose.fields.contains_key(&key)
                        {
                            let sample = whole.axis(axis, authored, fields.field(key))?;
                            self.projected_samples.push((key, sample));
                        }
                    }
                }
                pose.fields.extend(self.projected_samples.drain(..));
                for (key, mut sample) in pose.fields.drain() {
                    if self.rotation_channels.contains(&key) {
                        sample.use_rotation_channels();
                    }
                    let value = Cow::Owned(sample.value);
                    let reference = Cow::Owned(sample.reference);
                    match self.mixed.entry(key) {
                        Entry::Vacant(slot) => {
                            slot.insert(MixedSample {
                                value: BlendValue::new(value, weight),
                                reference: BlendValue::new(reference, weight),
                                authored: sample.authored,
                                uses_rest: sample.uses_rest,
                            });
                        }
                        Entry::Occupied(mut slot) => {
                            let mixed = slot.get_mut();
                            let path = &fields.field(key).path;
                            add(&mut mixed.value, path, value, weight)?;
                            add(&mut mixed.reference, path, reference, weight)?;
                            mixed.uses_rest &= sample.uses_rest;
                        }
                    }
                }
            }
            self.recycle(pose);
        }
        let mut pose = self.take();
        #[cfg(feature = "skeletal-3d")]
        if !skeletal_inputs.is_empty() {
            pose.skeletal = if skeletal_inputs.len() == 1 {
                Some(skeletal_inputs.pop().unwrap().1)
            } else {
                let mut blended = self.take_skeletal(skeletal_inputs[0].1.rest_locals.clone());
                blend_skeletal_outputs(&skeletal_inputs, &mut self.blender, &mut blended)?;
                self.skeletal_pool
                    .extend(skeletal_inputs.into_iter().map(|(_, s)| s));
                Some(blended)
            };
        }
        pose.fields.extend(self.mixed.drain().map(|(key, sample)| {
            (
                key,
                Sample {
                    value: sample.value.finish().into_owned(),
                    reference: sample.reference.finish().into_owned(),
                    authored: sample.authored,
                    uses_rest: sample.uses_rest,
                    restore_native: false,
                },
            )
        }));
        self.fold_axes(&mut pose, fields)?;
        Ok(pose)
    }
}

impl Pose {
    pub(super) fn insert(
        &mut self,
        binding: usize,
        track: &PropertyTrack,
        phase: Duration,
        mirror: bool,
    ) {
        let apply_mirror = |value| {
            if mirror {
                mirror_value(track, value)
            } else {
                value
            }
        };
        let value = apply_mirror(track.sample(phase)).into_owned();
        let reference = apply_mirror(Cow::Borrowed(&track.keyframes()[0].value)).into_owned();
        self.fields
            .insert(binding, Sample::new(value, reference, track.target_child));
    }

    pub(super) fn covers(&self, key: usize, fields: BindingFields<'_>) -> bool {
        let held = |index| {
            self.fields
                .get(&index)
                .is_some_and(|sample| !sample.restore_native)
        };
        if held(key) {
            return true;
        }
        let binding = fields.field(key);
        let path = binding.path.segments();
        if binding.component.as_str() == Transform::COMPONENT_ID
            && let Some(ComponentFieldPathSegment::Field(rotation)) = path.first()
            && matches!(
                rotation.as_str(),
                "rotation" | "rotation_z" | "rotation_euler"
            )
            && self.fields.keys().any(|&key| {
                let other = fields.field(key);
                held(key)
                    && other.target == binding.target
                    && other.component == binding.component
                    && other.path.segments().len() == 1
                    && matches!(
                        other.path.top_level_field(),
                        Some("rotation" | "rotation_z" | "rotation_euler")
                    )
                    && other.path.top_level_field() != Some(rotation.as_str())
            })
        {
            return true;
        }
        (0..path.len())
            .rev()
            .any(|len| fields.find(binding, &path[..len]).is_some_and(held))
    }

    pub(super) fn replaces_whole_rotation_with_axes(
        &self,
        field: &Field,
        fields: BindingFields<'_>,
    ) -> bool {
        field.component.as_str() == Transform::COMPONENT_ID
            && field.path.segments().len() == 1
            && matches!(
                field.path.top_level_field(),
                Some("rotation" | "rotation_z" | "rotation_euler")
            )
            && self.fields.iter().any(|(&index, sample)| {
                let other = fields.field(index);
                !sample.restore_native
                    && other.target == field.target
                    && other.component == field.component
                    && matches!(other.path.segments(), [ComponentFieldPathSegment::Field(name), ComponentFieldPathSegment::Field(_)] if name == "rotation")
            })
    }

    #[allow(dead_code)]
    pub(super) fn layer(
        &mut self,
        overlay: &mut Self,
        mode: LayerMode,
        weight: f64,
        mask: Option<&BoneMask>,
        fields: BindingFields<'_>,
    ) -> Result<(), AnimationGraphError> {
        self.layer_with_skeletal_mask(
            overlay,
            mode,
            weight,
            mask,
            #[cfg(feature = "skeletal-3d")]
            None,
            fields,
        )
    }

    pub(super) fn layer_with_skeletal_mask(
        &mut self,
        overlay: &mut Self,
        mode: LayerMode,
        weight: f64,
        mask: Option<&BoneMask>,
        #[cfg(feature = "skeletal-3d")] skeletal_mask: Option<(&[f32], f32)>,
        fields: BindingFields<'_>,
    ) -> Result<(), AnimationGraphError> {
        #[cfg(feature = "skeletal-3d")]
        if let Some(upper_skeletal) = &overlay.skeletal {
            let (joint_mask, scalar_mask_weight) = match skeletal_mask {
                Some((joints, scalar)) => (Some(joints), scalar),
                None => (None, 1.0),
            };
            if let Some(base_skeletal) = &mut self.skeletal {
                layer_skeletal_output(
                    base_skeletal,
                    upper_skeletal,
                    mode,
                    weight as f32,
                    joint_mask,
                    scalar_mask_weight,
                )?;
            } else {
                let mut base_skeletal = SkeletalPoseOutput {
                    locals: upper_skeletal.rest_locals.to_vec(),
                    ref_locals: upper_skeletal.rest_locals.to_vec(),
                    scalars: vec![0.0_f32; upper_skeletal.scalars.len()],
                    ref_scalars: vec![0.0_f32; upper_skeletal.scalars.len()],
                    rest_locals: upper_skeletal.rest_locals.clone(),
                };
                layer_skeletal_output(
                    &mut base_skeletal,
                    upper_skeletal,
                    mode,
                    weight as f32,
                    joint_mask,
                    scalar_mask_weight,
                )?;
                self.skeletal = Some(base_skeletal);
            }
        }
        let weight_at = |sample: &Sample| {
            weight * mask.map_or(1.0, |mask| f64::from(mask.weight(sample.authored)))
        };
        self.prepare_vector_overlaps(&overlay.fields, weight_at, fields)?;
        for (key, mut upper) in overlay.fields.drain() {
            let weight = weight_at(&upper);
            if weight == 0.0 {
                continue;
            }
            let binding = fields.field(key);
            let projected = if let Some(VectorPath::Axis(axis)) = binding.vector_path()
                && !self.fields.contains_key(&key)
                && let Some(parent) = fields.find(binding, &binding.path.segments()[..1])
                && let Some(base) = self.fields.get(&parent)
            {
                Some(base.axis(axis, upper.authored, binding)?)
            } else {
                None
            };
            let base = match self.fields.entry(key) {
                Entry::Occupied(base) => base.into_mut(),
                Entry::Vacant(base) => {
                    match projected.or_else(|| Sample::from_rest(&upper, binding, fields)) {
                        Some(lower) => base.insert(lower),
                        None if matches!(mode, LayerMode::Override) && weight == 1.0 => {
                            upper.uses_rest = false;
                            base.insert(upper);
                            continue;
                        }
                        None => return Err(binding.missing_rest()),
                    }
                }
            };
            if binding.is_whole_rotation()
                && (matches!(base.value, KeyframeValue::Vec4(_))
                    || matches!(upper.value, KeyframeValue::Vec4(_)))
            {
                base.use_rotation_channels();
                upper.use_rotation_channels();
            }
            match mode {
                LayerMode::Additive => {
                    base.value = additive(&base.value, &upper, binding, weight)?;
                }
                LayerMode::Override => {
                    base.value = override_value(&base.value, &upper.value, &binding.path, weight)?;
                    base.reference =
                        override_value(&base.reference, &upper.reference, &binding.path, weight)?;
                }
            }
        }
        Ok(())
    }

    fn prepare_vector_overlaps(
        &mut self,
        overlay: &Fields,
        weight_at: impl Fn(&Sample) -> f64,
        fields: BindingFields<'_>,
    ) -> Result<(), AnimationGraphError> {
        for (&key, upper) in overlay {
            let binding = fields.field(key);
            if !matches!(binding.vector_path(), Some(VectorPath::Whole)) || weight_at(upper) == 0.0
            {
                continue;
            }
            let axes = fields.vector_axes(binding);
            let active_axis = |axis| overlay.get(&axis).filter(|sample| weight_at(sample) != 0.0);
            let has_lower_axis = axes
                .iter()
                .flatten()
                .any(|axis| self.fields.contains_key(axis));
            if !has_lower_axis
                && !axes
                    .iter()
                    .flatten()
                    .any(|&axis| active_axis(axis).is_some())
            {
                continue;
            }
            let previous = self.fields.remove(&key);
            let had_whole = previous.is_some();
            let mut lower = previous
                .or_else(|| {
                    if has_lower_axis && binding.is_whole_rotation() {
                        // The lower axes animate raw channels of the saved rotation.
                        let rest = binding.rest_in_kind(&KeyframeValue::Vec4(Vec4::ZERO))?;
                        Some(Sample::rest(rest, upper.authored))
                    } else {
                        Sample::from_rest(upper, binding, fields)
                    }
                })
                .ok_or_else(|| binding.missing_rest())?;
            // Both whole and axis tracks blend against the pre-layer channels. An active upper
            // axis can still override its channel in the whole result at commit.
            for (axis, axis_key) in axes.into_iter().enumerate() {
                let Some(axis_key) = axis_key else { continue };
                let axis_binding = fields.field(axis_key);
                let axis_upper = active_axis(axis_key);
                if let Some(axis_lower) = self.fields.get(&axis_key) {
                    lower.merge_axis(axis, axis_lower, axis_binding)?;
                    if axis_upper.is_none() {
                        self.fields.remove(&axis_key);
                    }
                } else if let Some(axis_upper) = axis_upper {
                    let axis_lower = if had_whole {
                        lower.axis(axis, axis_upper.authored, axis_binding)?
                    } else {
                        Sample::from_rest(axis_upper, axis_binding, fields)
                            .ok_or_else(|| axis_binding.missing_rest())?
                    };
                    self.fields.insert(axis_key, axis_lower);
                }
            }
            self.fields.insert(key, lower);
        }
        Ok(())
    }
}

fn override_value(
    lower: &KeyframeValue,
    upper: &KeyframeValue,
    path: &ComponentFieldPath,
    weight: f64,
) -> Result<KeyframeValue, AnimationGraphError> {
    if weight == 1.0 {
        return Ok(upper.clone());
    }
    let mut blend = BlendValue::new(Cow::Borrowed(lower), 1.0 - weight);
    blend.add(path, Cow::Borrowed(upper), weight)?;
    Ok(blend.finish().into_owned())
}

fn additive(
    base: &KeyframeValue,
    layer: &Sample,
    field: &Field,
    weight: f64,
) -> Result<KeyframeValue, AnimationGraphError> {
    use KeyframeValue as V;

    let add = |base: f32, value: f32, reference: f32| {
        (f64::from(base) + (f64::from(value) - f64::from(reference)) * weight) as f32
    };
    let scale = |base: f32, value: f32, reference: f32| {
        // Additive scale blends magnitudes. Use an override to change handedness.
        if reference == 0.0 {
            return base;
        }
        let ratio = (f64::from(value) / f64::from(reference)).abs();
        (f64::from(base) * (1.0 - weight + ratio * weight)) as f32
    };
    let is_scale = field.component.as_str() == Transform::COMPONENT_ID
        && matches!(field.path.segments().first(), Some(ComponentFieldPathSegment::Field(field)) if field == "scale");
    let channels = |base: &Color, value: &Color, reference: &Color| {
        Color::rgba(
            add(base.r, value.r, reference.r),
            add(base.g, value.g, reference.g),
            add(base.b, value.b, reference.b),
            add(base.a, value.a, reference.a),
        )
    };
    let value = match (base, &layer.value, &layer.reference) {
        (V::F32(a), V::F32(b), V::F32(c)) if is_scale => V::F32(scale(*a, *b, *c)),
        (V::F32(a), V::F32(b), V::F32(c)) => V::F32(add(*a, *b, *c)),
        (V::Vec2(a), V::Vec2(b), V::Vec2(c)) => {
            V::Vec2((a.as_dvec2() + (b.as_dvec2() - c.as_dvec2()) * weight).as_vec2())
        }
        (V::Vec3(a), V::Vec3(b), V::Vec3(c)) if is_scale => V::Vec3(nara_core::Vec3::new(
            scale(a.x, b.x, c.x),
            scale(a.y, b.y, c.y),
            scale(a.z, b.z, c.z),
        )),
        (V::Vec3(a), V::Vec3(b), V::Vec3(c)) => {
            V::Vec3((a.as_dvec3() + (b.as_dvec3() - c.as_dvec3()) * weight).as_vec3())
        }
        (V::Vec4(a), V::Vec4(b), V::Vec4(c)) => {
            V::Vec4((a.as_dvec4() + (b.as_dvec4() - c.as_dvec4()) * weight).as_vec4())
        }
        (V::Color(a), V::Color(b), V::Color(c)) => V::Color(channels(a, b, c)),
        (V::Quat(a), V::Quat(b), V::Quat(c)) => {
            let change = (c.conjugate() * *b).normalize();
            V::Quat((*a * Quat::IDENTITY.slerp(change, weight as f32)).normalize())
        }
        _ => return Err(PropertyAnimationError::WrongValue(field.path.clone()).into()),
    };
    value
        .is_finite()
        .then_some(value)
        .ok_or(AnimationGraphError::NonFiniteSample)
}

fn mirror_value<'a>(
    track: &PropertyTrack,
    value: Cow<'a, KeyframeValue>,
) -> Cow<'a, KeyframeValue> {
    use ComponentFieldPathSegment::Field;
    use KeyframeValue as V;

    if track.component.as_str() != Transform::COMPONENT_ID {
        return value;
    }
    match (track.path.segments(), value.as_ref()) {
        ([Field(field)], V::Vec3(v)) if field == "translation" => {
            Cow::Owned(V::Vec3(nara_core::Vec3::new(-v.x, v.y, v.z)))
        }
        ([Field(field)], V::F32(angle)) if field == "rotation_z" => Cow::Owned(V::F32(-angle)),
        ([Field(field)], V::Vec3(angles)) if field == "rotation_euler" => Cow::Owned(V::Vec3(
            nara_core::Vec3::new(angles.x, -angles.y, -angles.z),
        )),
        ([Field(field)], V::Vec4(q)) if field == "rotation" => {
            Cow::Owned(V::Vec4(Vec4::new(q.x, -q.y, -q.z, q.w)))
        }
        ([Field(field), Field(axis)], V::F32(value))
            if field == "rotation" && (axis == "y" || axis == "z") =>
        {
            Cow::Owned(V::F32(-value))
        }
        ([Field(field)], V::Quat(q)) if field == "rotation" => {
            Cow::Owned(V::Quat(mirror_rotation(*q)))
        }
        ([Field(field), Field(axis)], V::F32(x)) if field == "translation" && axis == "x" => {
            Cow::Owned(V::F32(-*x))
        }
        _ => value,
    }
}

pub(super) enum RootChannel {
    Translation,
    Rotation,
}

pub(super) fn root_channel(
    track: &PropertyTrack,
) -> Result<Option<RootChannel>, AnimationGraphError> {
    use ComponentFieldPathSegment::Field;

    if track.component.as_str() != Transform::COMPONENT_ID {
        return Ok(None);
    }
    match track.path.segments() {
        [Field(field)] if field == "translation" => Ok(Some(RootChannel::Translation)),
        [Field(field)] if field == "rotation" => Ok(Some(RootChannel::Rotation)),
        [Field(field), ..] if field == "rotation_z" || field == "rotation_euler" => Err(
            AnimationGraphError::UnsupportedRootRotationTrack(track.path.clone()),
        ),
        [Field(field), ..] if field == "translation" || field == "rotation" => {
            Err(AnimationGraphError::PartialRootTrack)
        }
        _ => Ok(None),
    }
}

#[cfg(feature = "skeletal-3d")]
struct SkeletalBlendScratch {
    count: usize,
    rest: prepose::LocalPose,
    sources: Vec<prepose::LocalPose>,
    blended: prepose::LocalPose,
    accumulator: prepose::PoseAccumulator,
}

#[cfg(feature = "skeletal-3d")]
fn blend_skeletal_outputs(
    inputs: &[(f64, SkeletalPoseOutput)],
    scratch: &mut Option<SkeletalBlendScratch>,
    output: &mut SkeletalPoseOutput,
) -> Result<(), AnimationGraphError> {
    let joint_count = inputs[0].1.locals.len();
    for (_, pose) in &inputs[1..] {
        if pose.locals.len() != joint_count {
            return Err(AnimationGraphError::SkeletalSample(format!(
                "cannot blend skeletal poses with mismatched joint counts ({joint_count} vs {})",
                pose.locals.len()
            )));
        }
    }
    let scalar_count = inputs
        .iter()
        .map(|(_, pose)| pose.scalars.len())
        .max()
        .unwrap_or(0);

    let mut total_weight = 0.0_f64;
    for &(w, _) in inputs {
        if w > 0.0 {
            total_weight += w;
        }
    }
    let inv_total = if total_weight > 0.0 {
        1.0 / total_weight
    } else {
        0.0
    };

    if scratch.as_ref().is_none_or(|s| s.count != joint_count) {
        *scratch = Some(SkeletalBlendScratch {
            count: joint_count,
            rest: prepose::LocalPose::identity(joint_count, true),
            sources: Vec::new(),
            blended: prepose::LocalPose::identity(joint_count, true),
            accumulator: prepose::PoseAccumulator::new(joint_count, true),
        });
    }
    let scratch = scratch.as_mut().unwrap();
    let convert = |pose: &mut prepose::LocalPose, transforms: &[afterpose::Transform]| {
        let mut target = pose.as_mut();
        for (index, &value) in transforms.iter().enumerate() {
            target.set_transform(
                index,
                crate::skeletal_clip::afterpose_to_prepose_transform(value),
            );
        }
    };
    convert(&mut scratch.rest, &output.rest_locals);
    if scratch.sources.len() < inputs.len() {
        scratch.sources.resize_with(inputs.len(), || {
            prepose::LocalPose::identity(joint_count, true)
        });
    }
    let mut blend =
        |extract: fn(&SkeletalPoseOutput) -> &[afterpose::Transform],
         out: &mut Vec<afterpose::Transform>|
         -> Result<(), AnimationGraphError> {
            let layers: Vec<_> = inputs
                .iter()
                .zip(&mut scratch.sources)
                .filter(|((w, _), _)| *w > 0.0)
                .map(|((w, sample), source)| {
                    convert(source, extract(sample));
                    prepose::BlendLayer {
                        pose: source.as_ref(),
                        weight: (*w * inv_total) as f32,
                        joint_mask: None,
                        coverage_mask: None,
                    }
                })
                .collect();
            if joint_count > 0 {
                prepose::PoseBlender::blend_layers(
                    &layers,
                    scratch.rest.as_ref(),
                    &prepose::BlendModeConfig {
                        threshold: 1e-6,
                        ..Default::default()
                    },
                    &mut scratch.accumulator.as_mut(),
                    &mut scratch.blended.as_mut(),
                )
                .map_err(|e| AnimationGraphError::SkeletalSample(e.to_string()))?;
            }
            out.clear();
            let blended = scratch.blended.as_ref();
            out.extend((0..joint_count).map(|i| {
                crate::skeletal_clip::prepose_to_afterpose_transform(blended.transform(i))
            }));
            Ok(())
        };
    blend(|p| &p.locals, &mut output.locals)?;
    blend(|p| &p.ref_locals, &mut output.ref_locals)?;
    let scalars = &mut output.scalars;
    let ref_scalars = &mut output.ref_scalars;
    scalars.clear();
    scalars.resize(scalar_count, 0.0);
    ref_scalars.clear();
    ref_scalars.resize(scalar_count, 0.0);
    for &(w, ref pose) in inputs {
        if w <= 0.0 {
            continue;
        }
        let nw = (w * inv_total) as f32;
        for (dst, &src) in scalars.iter_mut().zip(&pose.scalars) {
            *dst += src * nw;
        }
        for (dst, &src) in ref_scalars.iter_mut().zip(&pose.ref_scalars) {
            *dst += src * nw;
        }
    }

    output.validate()
}

#[cfg(feature = "skeletal-3d")]
fn layer_skeletal_output(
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
    let layer_w = weight.clamp(0.0, 1.0);
    if layer_w <= 0.0 {
        return Ok(());
    }
    let count = base.locals.len();
    let add_scale_axis = |base_s: f32, val_s: f32, ref_s: f32, jw: f32| -> f32 {
        if ref_s == 0.0 {
            return base_s;
        }
        let ratio = (f64::from(val_s) / f64::from(ref_s)).abs();
        let w64 = f64::from(jw);
        (f64::from(base_s) * (1.0 - w64 + ratio * w64)) as f32
    };
    match mode {
        LayerMode::Override => {
            for i in 0..count {
                let jw = (layer_w * joint_mask.and_then(|m| m.get(i).copied()).unwrap_or(1.0))
                    .clamp(0.0, 1.0);
                if jw <= 0.0 {
                    continue;
                }
                let a = base.locals[i];
                let b = upper.locals[i];
                let rot_b = if a.rotation.dot(b.rotation) < 0.0 {
                    -b.rotation
                } else {
                    b.rotation
                };
                base.locals[i] = afterpose::Transform::new(
                    a.translation.lerp(b.translation, jw),
                    a.rotation.slerp(rot_b, jw).normalize(),
                    a.scale.lerp(b.scale, jw),
                );
                if let (Some(ra), Some(&rb)) = (base.ref_locals.get_mut(i), upper.ref_locals.get(i))
                {
                    let rrot_b = if ra.rotation.dot(rb.rotation) < 0.0 {
                        -rb.rotation
                    } else {
                        rb.rotation
                    };
                    *ra = afterpose::Transform::new(
                        ra.translation.lerp(rb.translation, jw),
                        ra.rotation.slerp(rrot_b, jw).normalize(),
                        ra.scale.lerp(rb.scale, jw),
                    );
                }
            }
            let sw = (layer_w * scalar_mask_weight).clamp(0.0, 1.0);
            if sw > 0.0 {
                if upper.scalars.len() > base.scalars.len() {
                    base.scalars.resize(upper.scalars.len(), 0.0);
                }
                if upper.ref_scalars.len() > base.ref_scalars.len() {
                    base.ref_scalars.resize(upper.ref_scalars.len(), 0.0);
                }
                for (a, &b) in base.scalars.iter_mut().zip(&upper.scalars) {
                    *a = *a * (1.0 - sw) + b * sw;
                }
                for (a, &b) in base.ref_scalars.iter_mut().zip(&upper.ref_scalars) {
                    *a = *a * (1.0 - sw) + b * sw;
                }
            }
        }
        LayerMode::Additive => {
            for i in 0..count {
                let jw = (layer_w * joint_mask.and_then(|m| m.get(i).copied()).unwrap_or(1.0))
                    .clamp(0.0, 1.0);
                if jw <= 0.0 {
                    continue;
                }
                let a = base.locals[i];
                let b = upper.locals[i];
                let ref_tr = upper
                    .ref_locals
                    .get(i)
                    .copied()
                    .unwrap_or(afterpose::Transform::IDENTITY);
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
                let out = afterpose::Transform::new(
                    a.translation + dt * jw,
                    (a.rotation * add_rot).normalize(),
                    out_scale,
                );
                if !out.translation.is_finite()
                    || !out.rotation.is_finite()
                    || !out.scale.is_finite()
                {
                    return Err(AnimationGraphError::NonFiniteSample);
                }
                base.locals[i] = out;
            }
            let sw = (layer_w * scalar_mask_weight).clamp(0.0, 1.0);
            if sw > 0.0 {
                if upper.scalars.len() > base.scalars.len() {
                    base.scalars.resize(upper.scalars.len(), 0.0);
                }
                for (idx, &b) in upper.scalars.iter().enumerate() {
                    let ref_b = upper.ref_scalars.get(idx).copied().unwrap_or(0.0);
                    base.scalars[idx] += (b - ref_b) * sw;
                    if !base.scalars[idx].is_finite() {
                        return Err(AnimationGraphError::NonFiniteSample);
                    }
                }
            }
        }
    }
    Ok(())
}
