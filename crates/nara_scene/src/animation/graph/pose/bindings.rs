use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
};

use bevy_ecs::{entity::Entity, world::World};
use nara_core::Vec4;
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};

use crate::{
    animation::{
        KeyframeValue, PropertyTrack,
        player::{read_rest_property, read_transform3d_rest},
    },
    spatial::Transform3d,
};

use super::AnimationGraphError;

type Paths = BTreeMap<Vec<ComponentFieldPathSegment>, usize>;
type Components = BTreeMap<ComponentTypeId, Paths>;

#[derive(Default)]
pub(in crate::animation::graph) struct Bindings {
    keys: BTreeMap<Entity, Components>,
    fields: Vec<Field>,
    transforms: BTreeMap<Entity, Transform3d>,
}

pub(in crate::animation::graph) struct Field {
    pub target: Entity,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
    rest: Option<KeyframeValue>,
}

impl Field {
    pub fn key(&self) -> (Entity, &ComponentTypeId, &ComponentFieldPath) {
        (self.target, &self.component, &self.path)
    }

    pub fn rest(&self) -> Result<&KeyframeValue, AnimationGraphError> {
        self.rest.as_ref().ok_or_else(|| self.missing_rest())
    }

    pub(super) fn missing_rest(&self) -> AnimationGraphError {
        AnimationGraphError::MissingRestPose {
            component: self.component.clone(),
            path: self.path.clone(),
        }
    }

    fn is_whole_rotation(&self) -> bool {
        self.component.as_str() == Transform3d::COMPONENT_ID
            && self.path.top_level_field() == Some("rotation")
    }

    pub(super) fn vector_path(&self) -> Option<VectorPath> {
        use ComponentFieldPathSegment::Field;

        if self.component.as_str() != Transform3d::COMPONENT_ID {
            return None;
        }
        let [Field(field), suffix @ ..] = self.path.segments() else {
            return None;
        };
        if !matches!(field.as_str(), "translation" | "scale") {
            return None;
        }
        match suffix {
            [] => Some(VectorPath::Whole),
            [Field(axis)] => vector_axis(axis).map(VectorPath::Axis),
            _ => None,
        }
    }
}

pub(super) enum VectorPath {
    Whole,
    Axis(usize),
}

fn vector_axis(axis: &str) -> Option<usize> {
    match axis {
        "x" => Some(0),
        "y" => Some(1),
        "z" => Some(2),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(in crate::animation::graph) struct BindingFields<'a> {
    bound: &'a Bindings,
    pending: &'a Bindings,
}

impl<'a> BindingFields<'a> {
    pub(super) fn field(self, index: usize) -> &'a Field {
        self.bound.field(self.pending, index)
    }

    pub(super) fn find(self, field: &Field, path: &[ComponentFieldPathSegment]) -> Option<usize> {
        self.bound
            .find(field.target, &field.component, path)
            .or_else(|| {
                self.pending
                    .find(field.target, &field.component, path)
                    .map(|index| self.bound.fields.len() + index)
            })
    }

    pub(super) fn vector_axes(self, field: &Field) -> [Option<usize>; 3] {
        let mut axes = [None; 3];
        let prefix = field.path.segments();
        for (bindings, offset) in [(self.bound, 0), (self.pending, self.bound.fields.len())] {
            let Some(paths) = bindings.paths(field.target, &field.component) else {
                continue;
            };
            for (path, &index) in
                paths.range::<[ComponentFieldPathSegment], _>((Excluded(prefix), Unbounded))
            {
                let Some(suffix) = path.strip_prefix(prefix) else {
                    break;
                };
                if let [ComponentFieldPathSegment::Field(axis)] = suffix
                    && let Some(axis) = vector_axis(axis)
                {
                    axes[axis] = Some(offset + index);
                }
            }
        }
        axes
    }

    pub(super) fn rest_for(self, field: &Field, authored: &KeyframeValue) -> Option<KeyframeValue> {
        if field.is_whole_rotation() {
            // The binding survives clip changes. Project the same saved rotation in the clip's kind.
            let transform = self
                .bound
                .transforms
                .get(&field.target)
                .or_else(|| self.pending.transforms.get(&field.target))?;
            read_transform3d_rest(transform, &field.path, authored).ok()
        } else {
            field.rest.clone()
        }
    }
}

impl Bindings {
    pub const fn new() -> Self {
        Self {
            keys: BTreeMap::new(),
            fields: Vec::new(),
            transforms: BTreeMap::new(),
        }
    }

    fn paths(&self, target: Entity, component: &ComponentTypeId) -> Option<&Paths> {
        self.keys.get(&target)?.get(component)
    }

    fn find(
        &self,
        target: Entity,
        component: &ComponentTypeId,
        path: &[ComponentFieldPathSegment],
    ) -> Option<usize> {
        self.paths(target, component)?.get(path).copied()
    }

    fn push(&mut self, field: Field) -> usize {
        let index = self.fields.len();
        self.keys
            .entry(field.target)
            .or_default()
            .entry(field.component.clone())
            .or_default()
            .insert(field.path.segments().to_vec(), index);
        self.fields.push(field);
        index
    }

    /// Hold new rest values separately until the tick's property writes are validated.
    pub fn bind(
        &self,
        pending: &mut Self,
        world: &World,
        target: Entity,
        track: &PropertyTrack,
    ) -> usize {
        let path = track.path.segments();
        if let Some(index) = self.find(target, &track.component, path) {
            return index;
        }
        let index = pending
            .find(target, &track.component, path)
            .unwrap_or_else(|| {
                let rest = if track.component.as_str() == Transform3d::COMPONENT_ID {
                    // A later axis track must also see the original value after a whole-vector write.
                    self.transforms
                        .get(&target)
                        .copied()
                        .or_else(|| {
                            let transform = world.get::<Transform3d>(target)?;
                            Some(*pending.transforms.entry(target).or_insert(*transform))
                        })
                        .and_then(|transform| {
                            // Restoration writes the original channels, including nonunit rotations.
                            let authored = if track.path.top_level_field() == Some("rotation") {
                                &KeyframeValue::Vec4(Vec4::ZERO)
                            } else {
                                &track.keyframes()[0].value
                            };
                            read_transform3d_rest(&transform, &track.path, authored).ok()
                        })
                } else {
                    read_rest_property(
                        world,
                        target,
                        &track.component,
                        &track.path,
                        &track.keyframes()[0].value,
                    )
                    .ok()
                };
                pending.push(Field {
                    target,
                    component: track.component.clone(),
                    path: track.path.clone(),
                    // Write-only custom properties still work when a layer never needs their rest value.
                    rest,
                })
            });
        self.fields.len() + index
    }

    pub fn field<'a>(&'a self, pending: &'a Self, index: usize) -> &'a Field {
        match self.fields.get(index) {
            Some(field) => field,
            None => &pending.fields[index - self.fields.len()],
        }
    }

    pub fn with_pending<'a>(&'a self, pending: &'a Self) -> BindingFields<'a> {
        BindingFields {
            bound: self,
            pending,
        }
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.fields.clear();
        self.transforms.clear();
    }

    pub fn commit(&mut self, pending: &mut Self) {
        if self.fields.is_empty() {
            std::mem::swap(self, pending);
        } else {
            for field in pending.fields.drain(..) {
                self.push(field);
            }
            pending.keys.clear();
            self.transforms.append(&mut pending.transforms);
        }
    }
}
