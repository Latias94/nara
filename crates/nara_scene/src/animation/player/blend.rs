use std::{
    borrow::Cow,
    collections::{BTreeMap, btree_map::Entry},
    mem::discriminant,
};

use bevy_ecs::{entity::Entity, world::World};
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
            // If two aliases in one clip address the same field, its last track wins.
            clip_fields.insert((id, sample.component, sample.path), (entity, sample.value));
        }
        for (key, (entity, value)) in clip_fields {
            match fields.entry(key) {
                Entry::Vacant(field) => {
                    field.insert((entity, BlendValue { value, weight }));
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
            value: field.value,
        });
    apply_properties(world, samples, false, |_, target| Ok(Some(target)))
}

struct BlendValue<'a> {
    value: Cow<'a, KeyframeValue>,
    weight: f64,
}

impl<'a> BlendValue<'a> {
    fn add(
        &mut self,
        path: &ComponentFieldPath,
        value: Cow<'a, KeyframeValue>,
        weight: f64,
    ) -> Result<(), PropertyAnimationError> {
        if discriminant(self.value.as_ref()) != discriminant(value.as_ref()) {
            return Err(PropertyAnimationError::WrongValue(path.clone()));
        }
        if matches!(
            value.as_ref(),
            KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_)
        ) {
            if weight > self.weight {
                self.value = value;
                self.weight = weight;
            }
        } else {
            self.weight += weight;
            let progress = (weight / self.weight) as f32;
            self.value = Cow::Owned(self.value.interpolate(&value, progress).into_owned());
        }
        Ok(())
    }
}
