use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
};

use nara_core::{Quat, Vec4};
use nara_ecs::{Entity, World};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};

use crate::{
    KeyframeValue, PropertyAppliers, PropertyTrack,
    player::{
        read_component_field, read_registered_rest, read_rest_property, read_transform3d_rest,
    },
};
use nara_scene::spatial::{Transform2d, Transform3d};

use super::AnimationGraphError;

type Paths = BTreeMap<Vec<ComponentFieldPathSegment>, usize>;
type Components = BTreeMap<ComponentTypeId, Paths>;

#[derive(Default, Clone, PartialEq)]
pub(in crate::graph) struct Bindings {
    keys: BTreeMap<Entity, Components>,
    fields: Vec<Field>,
    transforms_2d: BTreeMap<Entity, Transform2d>,
    transforms_3d: BTreeMap<Entity, Transform3d>,
}

#[derive(Clone, PartialEq)]
pub(in crate::graph) struct Field {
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

    pub(super) fn rest_in_kind(&self, authored: &KeyframeValue) -> Option<KeyframeValue> {
        use KeyframeValue as Value;

        // The binding survives clip changes. Both schema shapes describe the same XYZW channels.
        Some(match (self.rest.as_ref()?, authored) {
            (Value::Vec4(channels), Value::Quat(_)) => {
                Value::Quat(Quat::from_array(channels.to_array()))
            }
            (Value::Quat(rotation), Value::Vec4(_)) => Value::Vec4(Vec4::from(*rotation)),
            (rest, _) => rest.clone(),
        })
    }

    pub(in crate::graph) fn missing_rest(&self) -> AnimationGraphError {
        AnimationGraphError::MissingRestPose {
            component: self.component.clone(),
            path: self.path.clone(),
        }
    }

    pub(super) fn is_whole_rotation(&self) -> bool {
        self.component.as_str() == Transform3d::COMPONENT_ID
            && self.path.top_level_field() == Some("rotation")
    }

    pub(in crate::graph) fn vector_path(&self) -> Option<VectorPath> {
        use ComponentFieldPathSegment::Field;

        let [Field(field), suffix @ ..] = self.path.segments() else {
            return None;
        };
        let width = match (self.component.as_str(), field.as_str()) {
            (Transform2d::COMPONENT_ID, "translation" | "scale") => 2,
            (Transform3d::COMPONENT_ID, "translation" | "scale") => 3,
            (Transform3d::COMPONENT_ID, "rotation") => 4,
            _ => return None,
        };
        match suffix {
            [] => Some(VectorPath::Whole),
            [Field(axis)] => vector_axis(axis)
                .filter(|&index| index < width)
                .map(VectorPath::Axis),
            _ => None,
        }
    }
}

pub(in crate::graph) enum VectorPath {
    Whole,
    Axis(usize),
}

fn vector_axis(axis: &str) -> Option<usize> {
    match axis {
        "x" => Some(0),
        "y" => Some(1),
        "z" => Some(2),
        "w" => Some(3),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(in crate::graph) struct BindingFields<'a> {
    bound: &'a Bindings,
    pending: &'a Bindings,
    appliers: Option<&'a PropertyAppliers>,
    planar_owner: Option<Entity>,
}

impl<'a> BindingFields<'a> {
    pub(in crate::graph) fn field(self, index: usize) -> &'a Field {
        self.bound.field(self.pending, index)
    }

    pub fn with_world(mut self, world: &'a World, planar_owner: Option<Entity>) -> Self {
        self.appliers = world.get_resource::<PropertyAppliers>();
        self.planar_owner = planar_owner;
        self
    }

    pub(in crate::graph) fn can_fold_axes(self, field: &Field) -> bool {
        self.appliers
            .is_none_or(|appliers| !appliers.has_transform_override(&field.component))
    }

    pub(super) fn is_planar_owner_rotation(self, field: &Field) -> bool {
        self.planar_owner == Some(field.target) && field.is_whole_rotation()
    }

    pub(in crate::graph) fn find(
        self,
        field: &Field,
        path: &[ComponentFieldPathSegment],
    ) -> Option<usize> {
        self.bound
            .find(field.target, &field.component, path)
            .or_else(|| {
                self.pending
                    .find(field.target, &field.component, path)
                    .map(|index| self.bound.fields.len() + index)
            })
    }

    pub(in crate::graph) fn vector_axes(self, field: &Field) -> [Option<usize>; 4] {
        let mut axes = [None; 4];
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
                if let [ComponentFieldPathSegment::Field(_)] = suffix
                    && let Some(VectorPath::Axis(axis)) = bindings.fields[index].vector_path()
                {
                    axes[axis] = Some(offset + index);
                }
            }
        }
        axes
    }
}

impl Bindings {
    pub const fn new() -> Self {
        Self {
            keys: BTreeMap::new(),
            fields: Vec::new(),
            transforms_2d: BTreeMap::new(),
            transforms_3d: BTreeMap::new(),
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
        let canonical = crate::material::canonical_alias(track.component.as_str(), &track.path);
        let path = canonical.as_ref().unwrap_or(&track.path);
        let segments = path.segments();
        if let Some(index) = self.find(target, &track.component, segments) {
            return index;
        }
        let index = pending
            .find(target, &track.component, segments)
            .unwrap_or_else(|| {
                let authored = &track.keyframes()[0].value;
                let registered_rest = || {
                    read_registered_rest(world, target, &track.component, &track.path, authored)
                        .ok()
                };
                // Capture the whole native transform before a write so later axes see the same rest.
                let rest = match track.component.as_str() {
                    Transform2d::COMPONENT_ID => {
                        let transform = self.transforms_2d.get(&target).or_else(|| {
                            let transform = world.get::<Transform2d>(target)?;
                            Some(&*pending.transforms_2d.entry(target).or_insert(*transform))
                        });
                        registered_rest().and_then(|rest| {
                            rest.or_else(|| {
                                read_component_field(transform?, &track.path, authored).ok()
                            })
                        })
                    }
                    Transform3d::COMPONENT_ID => {
                        let transform = self.transforms_3d.get(&target).or_else(|| {
                            let transform = world.get::<Transform3d>(target)?;
                            Some(&*pending.transforms_3d.entry(target).or_insert(*transform))
                        });
                        registered_rest().and_then(|rest| {
                            rest.or_else(|| {
                                // Restoration writes the original channels, including nonunit rotations.
                                let authored = if matches!(track.path.segments(), [ComponentFieldPathSegment::Field(field)] if field == "rotation") {
                                    &KeyframeValue::Vec4(Vec4::ZERO)
                                } else {
                                    authored
                                };
                                read_transform3d_rest(transform?, &track.path, authored).ok()
                            })
                        })
                    }
                    _ => read_rest_property(world, target, &track.component, path, authored)
                        .ok(),
                };
                pending.push(Field {
                    target,
                    component: track.component.clone(),
                    path: path.clone(),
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
            appliers: None,
            planar_owner: None,
        }
    }

    pub fn despawned<'a>(
        &'a self,
        world: &'a World,
        owner: Entity,
    ) -> impl Iterator<Item = Entity> + 'a {
        let entities = world.entities();
        self.keys
            .keys()
            .copied()
            .filter(move |&target| target != owner && !entities.contains_spawned(target))
    }

    pub fn remove_despawned(&mut self, targets: &[Entity], remap: &mut Vec<Option<usize>>) {
        for target in targets {
            self.keys.remove(target);
            self.transforms_2d.remove(target);
            self.transforms_3d.remove(target);
        }

        self.compact(remap);
    }

    /// Forget released material rests so the next activation samples its current binding.
    pub fn release_inactive_materials(
        &mut self,
        active: &std::collections::BTreeSet<(Entity, String)>,
        remap: &mut Vec<Option<usize>>,
    ) -> bool {
        let mut changed = false;
        for field in &self.fields {
            if field.component.as_str() == crate::MATERIAL_ANIMATION_COMPONENT_ID
                && !active.contains(&(field.target, crate::material::field_key(&field.path)))
                && let Some(paths) = self
                    .keys
                    .get_mut(&field.target)
                    .and_then(|components| components.get_mut(&field.component))
            {
                paths.remove(field.path.segments());
                changed = true;
            }
        }
        if changed {
            self.compact(remap);
        }
        changed
    }

    fn compact(&mut self, remap: &mut Vec<Option<usize>>) {
        remap.clear();
        let mut next = 0;
        self.fields.retain(|field| {
            let retained = self
                .keys
                .get_mut(&field.target)
                .and_then(|components| components.get_mut(&field.component))
                .and_then(|paths| paths.get_mut(field.path.segments()))
                .map(|index| {
                    *index = next;
                    next += 1;
                    *index
                });
            remap.push(retained);
            retained.is_some()
        });
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.fields.clear();
        self.transforms_2d.clear();
        self.transforms_3d.clear();
    }

    pub fn commit(&mut self, pending: &mut Self) {
        if self.fields.is_empty() {
            std::mem::swap(self, pending);
        } else {
            for field in pending.fields.drain(..) {
                self.push(field);
            }
            pending.keys.clear();
            self.transforms_2d.append(&mut pending.transforms_2d);
            self.transforms_3d.append(&mut pending.transforms_3d);
        }
    }
}

impl Bindings {
    pub(in crate::graph) fn targets(&self) -> impl Iterator<Item = Entity> + '_ {
        self.fields.iter().map(|field| field.target)
    }
    pub(in crate::graph) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        let mut two: Vec<_> = self.transforms_2d.iter().collect();
        two.sort_by_key(|(e, _)| out.order(**e));
        out.len_prefix(two.len());
        for (&e, t) in two {
            out.entity(e);
            out.floats(t.translation.to_array());
            out.f32(t.rotation);
            out.floats(t.scale.to_array());
        }
        let mut three: Vec<_> = self.transforms_3d.iter().collect();
        three.sort_by_key(|(e, _)| out.order(**e));
        out.len_prefix(three.len());
        for (&e, t) in three {
            out.entity(e);
            out.floats(t.translation.to_array());
            out.floats(t.rotation.to_array());
            out.floats(t.scale.to_array());
        }
        out.len_prefix(self.fields.len());
        for f in &self.fields {
            out.entity(f.target);
            out.text(f.component.as_str());
            out.text(&f.path.to_string());
            out.option(f.rest.as_ref(), crate::checkpoint::value);
        }
    }
}
