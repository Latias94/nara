use std::{
    borrow::Cow,
    collections::{BTreeMap, btree_map::Entry},
    mem::discriminant,
};

use bevy_ecs::{entity::Entity, world::World};
use nara_core::{Color, Quat, Vec4};
use nara_reflect::ComponentFieldPath;

use super::{
    KeyframeValue, PropertyAnimationError, PropertySample, apply_properties, playback::ClipStep,
    scene_target,
};

pub(super) fn apply_blend<'a>(
    world: &mut World,
    owner: Entity,
    clips: impl Iterator<Item = (f64, &'a ClipStep)>,
) -> Result<bool, PropertyAnimationError> {
    // Final UUIDs keep ordering stable even if instantiation allocates different entity IDs.
    let mut fields = BTreeMap::new();
    for (weight, clip) in clips {
        let mut clip_fields = BTreeMap::new();
        for sample in clip.samples() {
            let (id, entity) = match sample.target {
                Some(authored) => {
                    let (id, entity) = scene_target(world, owner, authored)?;
                    ((entity != owner).then_some(id), entity)
                }
                None => (None, owner),
            };
            if super::skipped_component(world, entity, sample.component) {
                continue;
            }
            // If two aliases in one clip address the same field, its last track wins.
            clip_fields.insert((id, sample.component, sample.path), (entity, sample.value));
        }
        for (key, (entity, value)) in clip_fields {
            match fields.entry(key) {
                Entry::Vacant(field) => {
                    field.insert((entity, BlendValue::new(value, weight)));
                }
                Entry::Occupied(mut field) => field.get_mut().1.add(key.2, value, weight)?,
            }
        }
    }

    let samples = fields
        .into_iter()
        .map(|((_, component, path), (target, field))| PropertySample {
            target,
            component,
            path,
            value: field.finish(),
        });
    apply_properties(world, samples, |_, target| Ok(Some(target)))
}

pub(in crate::animation) struct BlendValue<'a> {
    value: Cow<'a, KeyframeValue>,
    weight: f64,
    samples: Samples,
}

enum Samples {
    One,
    RotationPair { second: Quat, weight: f64 },
    Sum([f64; 4]),
}

impl<'a> BlendValue<'a> {
    pub(in crate::animation) fn new(value: Cow<'a, KeyframeValue>, weight: f64) -> Self {
        Self {
            value,
            weight,
            samples: Samples::One,
        }
    }

    pub(in crate::animation) fn add(
        &mut self,
        path: &ComponentFieldPath,
        value: Cow<'a, KeyframeValue>,
        weight: f64,
    ) -> Result<(), PropertyAnimationError> {
        if discriminant(self.value.as_ref()) != discriminant(value.as_ref()) {
            return Err(PropertyAnimationError::WrongValue(path.clone()));
        }
        match value.as_ref() {
            KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_) => {
                if weight > self.weight {
                    self.value = value;
                    self.weight = weight;
                }
            }
            KeyframeValue::Quat(second) if matches!(self.samples, Samples::One) => {
                self.samples = Samples::RotationPair {
                    second: *second,
                    weight,
                };
            }
            value => self.accumulate(value, weight),
        }
        Ok(())
    }

    pub(in crate::animation) fn add_ordered_rotation(
        &mut self,
        path: &ComponentFieldPath,
        value: Cow<'a, KeyframeValue>,
        weight: f64,
    ) -> Result<(), PropertyAnimationError> {
        if let (KeyframeValue::Quat(start), KeyframeValue::Quat(end)) =
            (self.value.as_ref(), value.as_ref())
        {
            // State fades preserve the same interpolation as new sources fade in from zero.
            self.weight += weight;
            let progress = (weight / self.weight) as f32;
            if start.is_normalized() && end.is_normalized() {
                self.value =
                    Cow::Owned(KeyframeValue::Quat(start.slerp(*end, progress).normalize()));
            }
            Ok(())
        } else {
            self.add(path, value, weight)
        }
    }

    fn accumulate(&mut self, next: &KeyframeValue, weight: f64) {
        // Keep the first rotation as the hemisphere reference and singular-sum fallback.
        let reference = channels(&self.value).as_dvec4();
        let rotation = matches!(next, KeyframeValue::Quat(_));
        let aligned = |value: Vec4| {
            let value = value.as_dvec4();
            if rotation && reference.dot(value) < 0.0 {
                -value
            } else {
                value
            }
        };
        let sum = match self.samples {
            Samples::One => reference * self.weight,
            Samples::RotationPair {
                second,
                weight: second_weight,
            } => {
                reference * self.weight
                    + aligned(Vec4::from_array(second.to_array())) * second_weight
            }
            Samples::Sum(sum) => sum.into(),
        };
        self.samples = Samples::Sum((sum + aligned(channels(next)) * weight).to_array());
        self.weight += weight;
    }

    pub(in crate::animation) fn finish(self) -> Cow<'a, KeyframeValue> {
        use KeyframeValue as Value;

        let channels = match self.samples {
            Samples::One => return self.value,
            Samples::RotationPair { second, weight } => {
                let progress = (weight / (self.weight + weight)) as f32;
                let end = Value::Quat(second);
                return Cow::Owned(self.value.interpolate(&end, progress).into_owned());
            }
            Samples::Sum(channels) => channels,
        };
        let mut sum = Vec4::ZERO.as_dvec4();
        *sum.as_mut() = channels;
        let value = if matches!(self.value.as_ref(), Value::Quat(_)) {
            let Some(unit) = sum.try_normalize() else {
                return self.value;
            };
            unit.as_vec4()
        } else {
            (sum / self.weight).as_vec4()
        };
        Cow::Owned(match self.value.as_ref() {
            Value::F32(_) => Value::F32(value.x),
            Value::Vec2(_) => Value::Vec2(value.truncate().truncate()),
            Value::Vec3(_) => Value::Vec3(value.truncate()),
            Value::Vec4(_) => Value::Vec4(value),
            Value::Quat(_) => Value::Quat(Quat::from_array(value.to_array())),
            Value::Color(_) => Value::Color(Color::rgba(value.x, value.y, value.z, value.w)),
            _ => return self.value,
        })
    }
}

fn channels(value: &KeyframeValue) -> Vec4 {
    use KeyframeValue as Value;

    match value {
        Value::F32(value) => Vec4::new(*value, 0.0, 0.0, 0.0),
        Value::Vec2(value) => value.extend(0.0).extend(0.0),
        Value::Vec3(value) => value.extend(0.0),
        Value::Vec4(value) => *value,
        Value::Quat(value) => Vec4::from_array(value.to_array()),
        Value::Color(Color { r, g, b, a }) => Vec4::new(*r, *g, *b, *a),
        Value::Bool(_) | Value::I64(_) | Value::String(_) => unreachable!("discrete key"),
    }
}
