use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::Entry},
    time::Duration,
};

use nara_core::{Color, EntityUuid, Quat};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, Schema};

use super::{
    AnimationGraphError, BoneMask, LayerMode, RootMotionDelta, root_motion::mirror_rotation,
};
use crate::{
    animation::{KeyframeValue, PropertyAnimationError, PropertyTrack, player::BlendValue},
    spatial::Transform3d,
};

mod bindings;
#[cfg(test)]
mod tests;

pub(super) use bindings::{BindingFields, Bindings, Field};

use bindings::VectorPath;

type Fields = HashMap<usize, Sample>;

pub(super) struct Pose {
    pub(super) fields: Fields,
    pub(super) motion: Option<RootMotionDelta>,
}

pub(super) struct Sample {
    pub(super) value: KeyframeValue,
    reference: KeyframeValue,
    authored: Option<EntityUuid>,
    pub(super) uses_rest: bool,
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
        }
    }

    fn from_rest(upper: &Self, binding: &Field, fields: BindingFields<'_>) -> Option<Self> {
        let rest = fields.rest_for(binding, &upper.value)?;
        Some(Self {
            value: rest.clone(),
            reference: rest,
            authored: upper.authored,
            uses_rest: true,
        })
    }

    fn vec3_axis(
        &self,
        axis: usize,
        authored: Option<EntityUuid>,
        binding: &Field,
    ) -> Result<Self, AnimationGraphError> {
        let (KeyframeValue::Vec3(value), KeyframeValue::Vec3(reference)) =
            (&self.value, &self.reference)
        else {
            return Err(PropertyAnimationError::WrongValue(binding.path.clone()).into());
        };
        Ok(Self {
            value: KeyframeValue::F32(value[axis]),
            reference: KeyframeValue::F32(reference[axis]),
            authored,
            uses_rest: self.uses_rest,
        })
    }

    fn set_vec3_axis(
        &mut self,
        axis: usize,
        sample: &Self,
        binding: &Field,
    ) -> Result<(), AnimationGraphError> {
        let (
            KeyframeValue::Vec3(value),
            KeyframeValue::Vec3(reference),
            KeyframeValue::F32(axis_value),
            KeyframeValue::F32(axis_reference),
        ) = (
            &mut self.value,
            &mut self.reference,
            &sample.value,
            &sample.reference,
        )
        else {
            return Err(PropertyAnimationError::WrongValue(binding.path.clone()).into());
        };
        value[axis] = *axis_value;
        reference[axis] = *axis_reference;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct PoseScratch {
    fields: Vec<Fields>,
    inputs: Vec<Vec<(f64, Pose)>>,
    mixed: HashMap<usize, MixedSample>,
}

struct MixedSample {
    value: BlendValue<'static>,
    reference: BlendValue<'static>,
    authored: Option<EntityUuid>,
    uses_rest: bool,
}

impl PoseScratch {
    pub(super) fn take(&mut self) -> Pose {
        Pose {
            fields: self.fields.pop().unwrap_or_default(),
            motion: None,
        }
    }

    pub(super) fn recycle(&mut self, mut pose: Pose) {
        pose.fields.clear();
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

    pub(super) fn blend<'a>(
        &mut self,
        poses: impl IntoIterator<Item = (f64, Pose)>,
        field: impl Fn(usize) -> &'a Field,
    ) -> Result<Pose, AnimationGraphError> {
        self.blend_with(poses, field, false)
    }

    pub(super) fn crossfade<'a>(
        &mut self,
        poses: impl IntoIterator<Item = (f64, Pose)>,
        field: impl Fn(usize) -> &'a Field,
    ) -> Result<Pose, AnimationGraphError> {
        self.blend_with(poses, field, true)
    }

    fn blend_with<'a>(
        &mut self,
        poses: impl IntoIterator<Item = (f64, Pose)>,
        field: impl Fn(usize) -> &'a Field,
        ordered_rotations: bool,
    ) -> Result<Pose, AnimationGraphError> {
        let add = if ordered_rotations {
            BlendValue::add_ordered_rotation
        } else {
            BlendValue::add
        };
        self.mixed.clear();
        let mut motion = MotionBlend::default();
        for (weight, mut pose) in poses {
            if weight > 0.0 {
                motion.add(pose.motion, weight);
                for (key, sample) in pose.fields.drain() {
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
                            let path = &field(key).path;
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
        pose.fields.extend(self.mixed.drain().map(|(key, sample)| {
            (
                key,
                Sample {
                    value: sample.value.finish().into_owned(),
                    reference: sample.reference.finish().into_owned(),
                    authored: sample.authored,
                    uses_rest: sample.uses_rest,
                },
            )
        }));
        pose.motion = motion.finish()?;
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
        if self.fields.contains_key(&key) {
            return true;
        }
        let binding = fields.field(key);
        let path = binding.path.segments();
        (1..path.len()).rev().any(|len| {
            fields
                .find(binding, &path[..len])
                .is_some_and(|ancestor| self.fields.contains_key(&ancestor))
        })
    }

    pub(super) fn layer(
        &mut self,
        overlay: &mut Self,
        mode: LayerMode,
        weight: f64,
        mask: Option<&BoneMask>,
        root_weight: f64,
        fields: BindingFields<'_>,
    ) -> Result<(), AnimationGraphError> {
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
                Some(base.vec3_axis(axis, upper.authored, binding)?)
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
        if let Some(upper) = overlay.motion {
            let weight = weight * root_weight;
            let base = self.motion.unwrap_or_default();
            let motion = match mode {
                LayerMode::Additive => {
                    base.then(mix_motion(RootMotionDelta::IDENTITY, upper, weight))
                }
                LayerMode::Override => mix_motion(base, upper, weight),
            };
            self.motion = Some(valid_motion(motion)?);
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
            if axes == [None; 3] {
                continue;
            }
            let mut lower = self
                .fields
                .remove(&key)
                .or_else(|| Sample::from_rest(upper, binding, fields))
                .ok_or_else(|| binding.missing_rest())?;
            // Both whole and axis tracks blend against the pre-layer channels. An active upper
            // axis can still override its channel in the whole result at commit.
            for (axis, axis_key) in axes.into_iter().enumerate() {
                let Some(axis_key) = axis_key else { continue };
                let axis_binding = fields.field(axis_key);
                let axis_upper = overlay
                    .get(&axis_key)
                    .filter(|sample| weight_at(sample) != 0.0);
                if let Some(axis_lower) = self.fields.get(&axis_key) {
                    lower.set_vec3_axis(axis, axis_lower, axis_binding)?;
                    if axis_upper.is_none() {
                        self.fields.remove(&axis_key);
                    }
                } else if let Some(axis_upper) = axis_upper {
                    let axis_lower = lower.vec3_axis(axis, axis_upper.authored, axis_binding)?;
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
    let is_scale = field.component.as_str() == Transform3d::COMPONENT_ID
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

#[derive(Default)]
pub(super) struct MotionBlend {
    motion: RootMotionDelta,
    has_motion: bool,
    weight: f64,
}

impl MotionBlend {
    pub(super) fn add(&mut self, motion: Option<RootMotionDelta>, weight: f64) {
        if weight > 0.0 {
            self.weight += weight;
            self.has_motion |= motion.is_some();
            self.motion = mix_motion(
                self.motion,
                motion.unwrap_or_default(),
                weight / self.weight,
            );
        }
    }

    pub(super) fn finish(self) -> Result<Option<RootMotionDelta>, AnimationGraphError> {
        self.has_motion
            .then(|| valid_motion(self.motion))
            .transpose()
    }
}

fn mirror_value<'a>(
    track: &PropertyTrack,
    value: Cow<'a, KeyframeValue>,
) -> Cow<'a, KeyframeValue> {
    use ComponentFieldPathSegment::Field;
    use KeyframeValue as V;

    if track.component.as_str() != Transform3d::COMPONENT_ID {
        return value;
    }
    match (track.path.segments(), value.as_ref()) {
        ([Field(field)], V::Vec3(v)) if field == "translation" => {
            Cow::Owned(V::Vec3(nara_core::Vec3::new(-v.x, v.y, v.z)))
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

    if track.component.as_str() != Transform3d::COMPONENT_ID {
        return Ok(None);
    }
    match track.path.segments() {
        [Field(field)] if field == "translation" => Ok(Some(RootChannel::Translation)),
        [Field(field)] if field == "rotation" => Ok(Some(RootChannel::Rotation)),
        [Field(field), ..] if field == "translation" || field == "rotation" => {
            Err(AnimationGraphError::PartialRootTrack)
        }
        _ => Ok(None),
    }
}

pub(super) fn mix_motion(a: RootMotionDelta, b: RootMotionDelta, progress: f64) -> RootMotionDelta {
    RootMotionDelta {
        translation: a
            .translation
            .as_dvec3()
            .lerp(b.translation.as_dvec3(), progress)
            .as_vec3(),
        rotation: a.rotation.slerp(b.rotation, progress as f32).normalize(),
    }
}

pub(super) fn valid_motion(
    motion: RootMotionDelta,
) -> Result<RootMotionDelta, AnimationGraphError> {
    (motion.translation.is_finite() && motion.rotation.is_finite())
        .then_some(motion)
        .ok_or(AnimationGraphError::NonFiniteSample)
}
