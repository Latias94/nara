use std::{borrow::Cow, collections::BTreeMap, time::Duration};

use bevy_ecs::entity::Entity;
use nara_core::{Color, Quat};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};

use super::{AnimationGraphError, LayerMode, RootMotionDelta, root_motion::mirror_rotation};
use crate::{
    animation::{
        KeyframeValue, PropertyAnimationError, PropertyTrack,
        player::{BlendValue, PropertySample},
    },
    spatial::Transform3d,
};

type FieldKey<'a> = (Entity, &'a ComponentTypeId, &'a ComponentFieldPath);

#[derive(Default)]
pub(super) struct Pose<'a> {
    fields: BTreeMap<FieldKey<'a>, Sample<'a>>,
    pub(super) motion: Option<RootMotionDelta>,
}

struct Sample<'a> {
    value: Cow<'a, KeyframeValue>,
    reference: Cow<'a, KeyframeValue>,
}

impl<'a> Pose<'a> {
    pub(super) fn insert(
        &mut self,
        target: Entity,
        track: &'a PropertyTrack,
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
        self.fields.insert(
            (target, &track.component, &track.path),
            Sample {
                value: apply_mirror(track.sample(phase)),
                reference: apply_mirror(Cow::Borrowed(&track.keyframes()[0].value)),
            },
        );
    }

    pub(super) fn properties(self) -> impl Iterator<Item = PropertySample<'a, Entity>> {
        self.fields
            .into_iter()
            .map(|((target, component, path), sample)| PropertySample {
                target,
                component,
                path,
                value: sample.value,
            })
    }

    pub(super) fn blend(
        poses: impl IntoIterator<Item = (f64, Self)>,
    ) -> Result<Self, AnimationGraphError> {
        use std::collections::btree_map::Entry;

        let mut fields = BTreeMap::new();
        let mut motion = RootMotionDelta::IDENTITY;
        let mut has_motion = false;
        let mut total = 0.0;
        for (weight, pose) in poses.into_iter().filter(|(weight, _)| *weight > 0.0) {
            total += weight;
            has_motion |= pose.motion.is_some();
            motion = mix_motion(motion, pose.motion.unwrap_or_default(), weight / total);
            for (key, sample) in pose.fields {
                match fields.entry(key) {
                    Entry::Vacant(field) => {
                        field.insert((
                            BlendValue::new(sample.value, weight),
                            BlendValue::new(sample.reference, weight),
                        ));
                    }
                    Entry::Occupied(mut field) => {
                        let (value, reference) = field.get_mut();
                        value.add(key.2, sample.value, weight)?;
                        reference.add(key.2, sample.reference, weight)?;
                    }
                }
            }
        }
        Ok(Self {
            fields: fields
                .into_iter()
                .map(|(key, (value, reference))| {
                    (
                        key,
                        Sample {
                            value: value.finish(),
                            reference: reference.finish(),
                        },
                    )
                })
                .collect(),
            motion: has_motion.then_some(motion),
        })
    }

    pub(super) fn layer(
        mut self,
        overlay: Self,
        mode: LayerMode,
        weight: f64,
    ) -> Result<Self, AnimationGraphError> {
        for (key, upper) in overlay.fields {
            let base = self.fields.entry(key).or_insert_with(|| Sample {
                value: upper.reference.clone(),
                reference: upper.reference.clone(),
            });
            match mode {
                LayerMode::Additive => {
                    base.value = Cow::Owned(additive(&base.value, &upper, key.2, weight)?);
                }
                LayerMode::Override => {
                    base.value = override_value(base.value.clone(), upper.value, key.2, weight)?;
                    base.reference =
                        override_value(base.reference.clone(), upper.reference, key.2, weight)?;
                }
            }
        }
        if let Some(upper) = overlay.motion {
            let base = self.motion.unwrap_or_default();
            let motion = match mode {
                LayerMode::Additive => {
                    base.then(mix_motion(RootMotionDelta::IDENTITY, upper, weight))
                }
                LayerMode::Override => mix_motion(base, upper, weight),
            };
            self.motion = Some(valid_motion(motion)?);
        }
        Ok(self)
    }
}

fn override_value<'a>(
    lower: Cow<'a, KeyframeValue>,
    upper: Cow<'a, KeyframeValue>,
    path: &ComponentFieldPath,
    weight: f64,
) -> Result<Cow<'a, KeyframeValue>, AnimationGraphError> {
    if weight == 1.0 {
        return Ok(upper);
    }
    let mut blend = BlendValue::new(lower, 1.0 - weight);
    blend.add(path, upper, weight)?;
    Ok(blend.finish())
}

fn additive(
    base: &KeyframeValue,
    layer: &Sample<'_>,
    path: &ComponentFieldPath,
    weight: f64,
) -> Result<KeyframeValue, AnimationGraphError> {
    use KeyframeValue as V;

    let add = |base: f32, value: f32, reference: f32| {
        (f64::from(base) + (f64::from(value) - f64::from(reference)) * weight) as f32
    };
    let channels = |base: &Color, value: &Color, reference: &Color| {
        Color::rgba(
            add(base.r, value.r, reference.r),
            add(base.g, value.g, reference.g),
            add(base.b, value.b, reference.b),
            add(base.a, value.a, reference.a),
        )
    };
    let value = match (base, layer.value.as_ref(), layer.reference.as_ref()) {
        (V::F32(a), V::F32(b), V::F32(c)) => V::F32(add(*a, *b, *c)),
        (V::Vec2(a), V::Vec2(b), V::Vec2(c)) => {
            V::Vec2((a.as_dvec2() + (b.as_dvec2() - c.as_dvec2()) * weight).as_vec2())
        }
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
        _ => return Err(PropertyAnimationError::WrongValue(path.clone()).into()),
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
