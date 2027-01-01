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
        property3d::{OrderField, OrderWrite},
        read_registered_rest, read_rest_property, read_transform3d_rest,
        staging::NativeRest,
    },
};
use nara_scene::spatial::{RenderOrder2d, Transform};

use super::AnimationGraphError;

type Paths = BTreeMap<Vec<ComponentFieldPathSegment>, usize>;
type Components = BTreeMap<ComponentTypeId, Paths>;

#[derive(Default, Clone, PartialEq)]
pub(in crate::graph) struct Bindings {
    keys: BTreeMap<Entity, Components>,
    fields: Vec<Field>,
    transforms: BTreeMap<Entity, Transform>,
    orders: BTreeMap<Entity, RenderOrder2d>,
}

#[derive(Clone, PartialEq)]
pub(in crate::graph) struct Field {
    pub target: Entity,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
    rest: Option<KeyframeValue>,
    pub(crate) native_rest: Option<NativeRest>,
    material_key: Option<String>,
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
        self.component.as_str() == Transform::COMPONENT_ID
            && self.path.top_level_field() == Some("rotation")
    }

    pub(in crate::graph) fn vector_path(&self) -> Option<VectorPath> {
        use crate::player::TransformField3d as Field;
        if self.component.as_str() != Transform::COMPONENT_ID {
            return None;
        }
        match Field::parse(&self.path)? {
            Field::Translation(axis) | Field::Rotation(axis) | Field::Scale(axis) => {
                Some(axis.map_or(VectorPath::Whole, VectorPath::Axis))
            }
            _ => None,
        }
    }
}

pub(in crate::graph) enum VectorPath {
    Whole,
    Axis(usize),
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
                let mut native_rest = None;
                let rest = match track.component.as_str() {
                    Transform::COMPONENT_ID => {
                        let transform = self.transforms.get(&target).or_else(|| {
                            let transform = world.get::<Transform>(target)?;
                            Some(&*pending.transforms.entry(target).or_insert(*transform))
                        });
                        registered_rest().and_then(|rest| {
                            rest.or_else(|| {
                                let transform = transform?;
                                let authored = match path.top_level_field() {
                                    Some("rotation") if path.segments().len() == 1 => {
                                        &KeyframeValue::Vec4(Vec4::ZERO)
                                    }
                                    Some("rotation_z" | "rotation_euler") => {
                                        native_rest =
                                            Some(NativeRest::Rotation(transform.rotation));
                                        authored
                                    }
                                    _ => authored,
                                };
                                read_transform3d_rest(transform, path, authored).ok()
                            })
                        })
                    }
                    RenderOrder2d::COMPONENT_ID => {
                        let order = self.orders.get(&target).or_else(|| {
                            let order = world.get::<RenderOrder2d>(target)?;
                            Some(&*pending.orders.entry(target).or_insert(*order))
                        });
                        registered_rest().and_then(|rest| {
                            rest.or_else(|| {
                                let order = order?;
                                let field = OrderField::parse(path)?;
                                native_rest = match field {
                                    OrderField::YSortOffset => Some(NativeRest::Order(
                                        OrderWrite::YSortOffset(order.y_sort_offset),
                                    )),
                                    OrderField::SortGroup => Some(NativeRest::Order(
                                        OrderWrite::SortGroup(order.sort_group),
                                    )),
                                    _ => None,
                                };
                                Some(field.read(order))
                            })
                        })
                    }
                    "nara.Camera" if path.top_level_field() == Some("orthographic_height") => world
                        .get::<nara_scene::components::CameraSource>(target)
                        .and_then(|camera| {
                            native_rest =
                                Some(NativeRest::CameraHeight(camera.orthographic_height));
                            camera.height().map(KeyframeValue::F32)
                        }),
                    _ => read_rest_property(world, target, &track.component, path, authored).ok(),
                };
                pending.push(Field {
                    material_key: (track.component.as_str()
                        == crate::MATERIAL_ANIMATION_COMPONENT_ID)
                        .then(|| crate::material::field_key(path)),
                    target,
                    component: track.component.clone(),
                    path: path.clone(),
                    // Write-only custom properties still work when a layer never needs their rest value.
                    rest,
                    native_rest,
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
            self.transforms.remove(target);
            self.orders.remove(target);
        }

        self.compact(remap);
    }

    /// Forget released material rests so the next activation samples its current binding.
    pub fn release_inactive_materials(
        &mut self,
        held: &[usize],
        remap: &mut Vec<Option<usize>>,
    ) -> Option<BTreeMap<Entity, std::collections::BTreeSet<String>>> {
        // Reuse the remap buffer as a membership table. Build the release filter
        // only when a material channel actually leaves the active pose.
        if !self.fields.iter().any(|f| f.material_key.is_some()) {
            return None;
        }
        remap.clear();
        remap.resize(self.fields.len(), None);
        for &i in held {
            remap[i] = Some(i);
        }
        if !self
            .fields
            .iter()
            .zip(&*remap)
            .any(|(f, index)| index.is_none() && f.material_key.is_some())
        {
            return None;
        }
        let mut active = BTreeMap::<_, std::collections::BTreeSet<_>>::new();
        for &i in held {
            let field = &self.fields[i];
            if let Some(key) = &field.material_key {
                active.entry(field.target).or_default().insert(key.clone());
            }
        }
        let mut changed = false;
        for field in &self.fields {
            if let Some(key) = &field.material_key
                && !active
                    .get(&field.target)
                    .is_some_and(|keys| keys.contains(key.as_str()))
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
        changed.then_some(active)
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

    /// Apply one channel-aware shift to both saved rest and display history.
    pub(in crate::graph) fn rebase(
        &mut self,
        roots: &mut nara_scene::SpatialRoots,
        delta: nara_core::Vec3,
        mut update: impl FnMut(usize, &dyn Fn(&mut KeyframeValue)),
    ) {
        use crate::player::TransformField3d;
        for (&target, transform) in &mut self.transforms {
            if roots.contains(target) {
                transform.translation -= delta;
            }
        }
        for (index, field) in self.fields.iter_mut().enumerate() {
            if field.component.as_str() != Transform::COMPONENT_ID {
                continue;
            }
            let Some(TransformField3d::Translation(axis)) = TransformField3d::parse(&field.path)
            else {
                continue;
            };
            if !roots.contains(field.target) {
                continue;
            }
            let shift = |value: &mut KeyframeValue| match (axis, value) {
                (None, KeyframeValue::Vec3(v)) => *v -= delta,
                (Some(i), KeyframeValue::F32(v)) => *v -= delta[i],
                _ => {}
            };
            if let Some(rest) = &mut field.rest {
                shift(rest);
            }
            update(index, &shift);
        }
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.fields.clear();
        self.transforms.clear();
        self.orders.clear();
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
            self.orders.append(&mut pending.orders);
        }
    }
}

impl Bindings {
    pub(in crate::graph) fn targets(&self) -> impl Iterator<Item = Entity> + '_ {
        self.fields.iter().map(|field| field.target)
    }
    pub(in crate::graph) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        let mut orders: Vec<_> = self.orders.iter().collect();
        orders.sort_unstable_by_key(|(entity, _)| out.order(**entity));
        out.len_prefix(orders.len());
        for (&entity, order) in orders {
            out.entity(entity);
            out.u64(order.layer as i64 as u64);
            out.f32(order.sub_order);
            out.option(order.y_sort_offset.as_ref(), |out, value| out.f32(*value));
            out.option(order.sort_group.as_ref(), |out, value| {
                out.u64(*value as i64 as u64)
            });
        }
        let mut three: Vec<_> = self.transforms.iter().collect();
        three.sort_unstable_by_key(|(e, _)| out.order(**e));
        out.len_prefix(three.len());
        for (&e, t) in three {
            out.entity(e);
            out.floats(t.translation.to_array());
            out.quat(t.rotation.to_array());
            out.floats(t.scale.to_array());
        }
        out.len_prefix(self.fields.len());
        for f in &self.fields {
            out.entity(f.target);
            out.text(f.component.as_str());
            out.text(&f.path.to_string());
            out.option(f.rest.as_ref(), crate::checkpoint::value);
            out.option(f.native_rest, |out, rest| match rest {
                NativeRest::CameraHeight(height) => {
                    out.tag(0);
                    out.option(height, |o, v| o.f32(v));
                }
                NativeRest::Rotation(q) => {
                    out.tag(1);
                    out.quat(q.to_array());
                }
                NativeRest::Order(OrderWrite::Layer(v)) => {
                    out.tag(2);
                    out.u64(v as u64);
                }
                NativeRest::Order(OrderWrite::SubOrder(v)) => {
                    out.tag(3);
                    out.f32(v);
                }
                NativeRest::Order(OrderWrite::YSortOffset(v)) => {
                    out.tag(4);
                    out.option(v, |o, x| o.f32(x));
                }
                NativeRest::Order(OrderWrite::SortGroup(v)) => {
                    out.tag(5);
                    out.option(v, |o, x| o.u64(x as u64));
                }
            });
        }
    }
}
