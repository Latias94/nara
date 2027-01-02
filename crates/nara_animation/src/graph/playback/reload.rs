use std::{collections::BTreeMap, f32::consts::TAU, mem::discriminant, time::Duration};

use nara_core::{Color, Quat, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_reflect::{ComponentCodecError, ComponentFieldPathError};

use super::{MachineState, Node, NodeState, Playback, TickScratch};
use crate::{
    KeyframeValue as Value, PropertyAnimationError,
    graph::{
        AnimationGraphError, AnimationStateEventKind,
        loader::RuntimeGraph,
        pose::{
            BindingFields, Field, Pose, Sample, VectorPath, merge_vector_channel, vector_channel,
        },
        root_motion::RootMotionContext,
    },
    player::{read_rest_property, staging::NativeRest},
};
use nara_scene::spatial::Transform;

pub(super) fn migrate_states(
    previous: &Playback,
    data: &RuntimeGraph,
    entity: Entity,
    scratch: &mut TickScratch,
) {
    let old = &previous.asset.graph.0;
    let mut retained = vec![false; old.nodes.len()];
    migrate(
        previous,
        old.root(),
        data,
        data.root(),
        &mut scratch.nodes,
        &mut retained,
    );
    for (slot, retained) in retained.into_iter().enumerate() {
        if !retained
            && let NodeState::Machine(state) = &previous.nodes[slot]
            && let Node::Machine(machine) = &old.nodes[slot].kind
        {
            scratch.queue_state_events(
                entity,
                &machine.states[state.current],
                AnimationStateEventKind::Exit,
                Duration::ZERO,
            );
        }
    }
}

fn migrate(
    previous: &Playback,
    old: usize,
    data: &RuntimeGraph,
    new: usize,
    nodes: &mut [NodeState],
    retained: &mut [bool],
) {
    let old_node = &previous.asset.graph.0.nodes[old].kind;
    let new_node = &data.nodes[new].kind;
    match (old_node, new_node) {
        (
            Node::Layer {
                base: a, layer: al, ..
            },
            Node::Layer {
                base: b, layer: bl, ..
            },
        ) => {
            migrate(previous, *a, data, *b, nodes, retained);
            migrate(previous, *al, data, *bl, nodes, retained);
        }
        (Node::Layer { base, .. }, _) => migrate(previous, *base, data, new, nodes, retained),
        (_, Node::Layer { base, .. }) => migrate(previous, old, data, *base, nodes, retained),
        (Node::Machine(old_machine), _) => {
            let NodeState::Machine(active) = &previous.nodes[old] else {
                return;
            };
            let old_state = &old_machine.states[active.current];
            if let Node::Machine(new_machine) = new_node
                && let Some(current) = new_machine
                    .states
                    .iter()
                    .position(|state| state.name == old_state.name)
            {
                // Keep the activity by name. The new subtree owns its own clocks and fade.
                retained[old] = true;
                nodes[new] = NodeState::Machine(MachineState {
                    current,
                    ..MachineState::default()
                });
                migrate(
                    previous,
                    old_state.node,
                    data,
                    new_machine.states[current].node,
                    nodes,
                    retained,
                );
            }
        }
        (
            Node::Blend1D {
                positions: a,
                children: ac,
                ..
            },
            Node::Blend1D {
                positions: b,
                children: bc,
                ..
            },
        ) => {
            for (position, &child) in b.iter().zip(bc) {
                if let Some(index) = a.iter().position(|old| old == position) {
                    migrate(previous, ac[index], data, child, nodes, retained);
                }
            }
        }
        (
            Node::Blend2D {
                space: a,
                children: ac,
                ..
            },
            Node::Blend2D {
                space: b,
                children: bc,
                ..
            },
        ) => {
            for (position, &child) in b.points.iter().zip(bc) {
                if let Some(index) = a.points.iter().position(|old| old == position) {
                    migrate(previous, ac[index], data, child, nodes, retained);
                }
            }
        }
        _ => {}
    }
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct Snapshot(Vec<(usize, CommittedField)>);

#[derive(Clone, PartialEq)]
struct CommittedField {
    value: Value,
    velocity: [f64; 4],
}

impl Snapshot {
    fn get(&self, index: usize) -> Option<&CommittedField> {
        self.0
            .binary_search_by_key(&index, |&(i, _)| i)
            .ok()
            .map(|pos| &self.0[pos].1)
    }

    pub(super) fn rebase(&mut self, index: usize, shift: &dyn Fn(&mut Value)) {
        if let Ok(pos) = self.0.binary_search_by_key(&index, |&(i, _)| i) {
            shift(&mut self.0[pos].1.value);
        }
    }

    pub(super) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(super) fn samples(&self) -> impl Iterator<Item = (usize, &Value)> {
        self.0.iter().map(|(i, f)| (*i, &f.value))
    }

    pub(super) fn capture_into(
        &self,
        world: &World,
        fields: BindingFields<'_>,
        samples: &[(usize, Value)],
        display_only: bool,
        delta: Duration,
        dst: &mut Self,
    ) {
        let fields = fields.with_world(world, None);
        dst.0.clear();
        dst.0.reserve(samples.len());
        for (index, sample) in samples {
            let field = fields.field(*index);
            let value =
                if display_only || matches!(field.native_rest, Some(NativeRest::Rotation(_))) {
                    sample.clone()
                } else {
                    read(world, field, sample).unwrap_or_else(|_| sample.clone())
                };
            let velocity = self
                .previous(fields, *index, &value, || Some(value.clone()))
                .and_then(|previous| {
                    if delta.is_zero() {
                        Some(previous.velocity)
                    } else {
                        difference(&previous.value, &value)
                            .map(|diff| diff.map(|channel| channel / delta.as_secs_f64()))
                    }
                })
                .unwrap_or_default();
            dst.0.push((*index, CommittedField { value, velocity }));
        }
        dst.0.sort_unstable_by_key(|&(index, _)| index);
        debug_assert!(dst.0.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    pub(super) fn remap(&mut self, indices: &[Option<usize>]) {
        self.0.retain_mut(|(index, _)| {
            let Some(retained) = indices[*index] else {
                return false;
            };
            *index = retained;
            true
        });
        self.0.sort_unstable_by_key(|&(index, _)| index);
    }

    pub(super) fn contains(&self, index: usize) -> bool {
        self.0.binary_search_by_key(&index, |&(i, _)| i).is_ok()
    }

    pub(super) fn field(&self, index: usize) -> Option<(&Value, [f64; 4])> {
        self.get(index).map(|entry| (&entry.value, entry.velocity))
    }

    fn previous(
        &self,
        fields: BindingFields<'_>,
        index: usize,
        shape: &Value,
        live: impl FnOnce() -> Option<Value>,
    ) -> Option<CommittedField> {
        if let Some(previous) = self.get(index)
            && discriminant(&previous.value) == discriminant(shape)
        {
            return Some(previous.clone());
        }
        let field = fields.field(index);
        if !fields.can_fold_axes(field) {
            return None;
        }
        // A replacement can switch between a vector track and individual axis tracks.
        // Keep the committed values and velocities for the channels both layouts address.
        match field.vector_path()? {
            VectorPath::Axis(axis) => {
                let parent = fields.find(field, &field.path.segments()[..1])?;
                let previous = self.get(parent)?;
                if matches!(previous.value, Value::Quat(_)) {
                    return None;
                }
                Some(CommittedField {
                    value: Value::F32(vector_channel(&previous.value, axis)?),
                    velocity: [previous.velocity[axis], 0.0, 0.0, 0.0],
                })
            }
            VectorPath::Whole
                if matches!(shape, Value::Vec2(_) | Value::Vec3(_) | Value::Vec4(_)) =>
            {
                let mut value = live()?;
                let mut velocity = [0.0; 4];
                let mut found = false;
                for (axis, index) in fields.vector_axes(field).into_iter().enumerate() {
                    if let Some(previous) = index.and_then(|index| self.get(index))
                        && merge_vector_channel(&mut value, &previous.value, axis).is_some()
                    {
                        velocity[axis] = previous.velocity[0];
                        found = true;
                    }
                }
                found.then_some(CommittedField { value, velocity })
            }
            VectorPath::Whole => None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct DeadBlend {
    duration: Duration,
    elapsed: Duration,
    offsets: BTreeMap<usize, Offset>,
}

#[derive(Clone, PartialEq)]
struct Offset {
    outgoing: CommittedField,
    destination: Value,
    settle: Option<Value>,
    relative_rotation: Vec3,
}

impl Offset {
    fn follow_destination(&mut self, pose: &Pose, fields: BindingFields<'_>, index: usize) {
        if let Some(sample) = pose.fields.get(&index) {
            self.destination = sample.value.clone();
            self.settle = None;
            return;
        }
        let field = fields.field(index);
        if !fields.can_fold_axes(field) {
            return;
        }
        match field.vector_path() {
            Some(VectorPath::Axis(axis)) => {
                if let Some(sample) = fields
                    .find(field, &field.path.segments()[..1])
                    .and_then(|parent| pose.fields.get(&parent))
                    && let Some(channel) = vector_channel(&sample.value, axis)
                {
                    self.destination = Value::F32(channel);
                }
            }
            Some(VectorPath::Whole) if linear_vector(&self.destination) => {
                // Absent channels finish at their last destination while authored axes keep moving.
                for (axis, index) in fields.vector_axes(field).into_iter().enumerate() {
                    if let Some(sample) = index.and_then(|index| pose.fields.get(&index)) {
                        merge_vector_channel(&mut self.destination, &sample.value, axis);
                    }
                }
            }
            _ => {}
        }
    }

    fn correction(&mut self, elapsed: f64, decay: f64) -> Result<[f64; 4], AnimationGraphError> {
        let velocity = self.outgoing.velocity.map(|v| v * elapsed);
        let mut outgoing = self.outgoing.value.clone();
        if matches!(outgoing, Value::Quat(_)) {
            apply_difference(&mut outgoing, velocity)?;
        }
        let Some(diff) = difference(&self.destination, &outgoing) else {
            return Ok([0.0; 4]);
        };
        Ok(if matches!(outgoing, Value::Quat(_)) {
            // Keep the equivalent rotation vector closest to the previous frame across π.
            let shortest = rotation_vector(diff);
            if let Some(axis) = shortest
                .try_normalize()
                .or_else(|| self.relative_rotation.try_normalize())
            {
                let angle = shortest.length();
                let turns = ((self.relative_rotation.dot(axis) - angle) / TAU).round();
                self.relative_rotation = axis * (angle + turns * TAU);
            }
            self.relative_rotation
                .extend(0.0)
                .to_array()
                .map(|channel| f64::from(channel) * decay)
        } else {
            std::array::from_fn(|i| (diff[i] + velocity[i]) * decay)
        })
    }
}

impl DeadBlend {
    pub(super) fn rebase(&mut self, index: usize, shift: &dyn Fn(&mut Value)) {
        if let Some(offset) = self.offsets.get_mut(&index) {
            shift(&mut offset.outgoing.value);
            shift(&mut offset.destination);
            if let Some(settle) = &mut offset.settle {
                shift(settle);
            }
        }
    }

    pub(super) fn owns(&self, index: usize) -> bool {
        self.offsets.contains_key(&index)
    }

    pub(super) fn start(
        world: &World,
        pose: &mut Pose,
        fields: BindingFields<'_>,
        previous: &Snapshot,
        duration: Duration,
        root: Option<RootMotionContext>,
    ) -> Result<Option<Self>, AnimationGraphError> {
        let fields = fields.with_world(world, None);
        let mut settle = BTreeMap::new();
        for &(index, ref old) in &previous.0 {
            if pose.covers(index, fields) {
                continue;
            }
            let field = fields.field(index);
            if root_owns(root, field) || !target_available(world, field, &old.value, true)? {
                continue;
            }
            if matches!(field.native_rest, Some(NativeRest::CameraHeight(None))) {
                pose.fields
                    .insert(index, Sample::release(old.value.clone()));
                continue;
            }
            let rest = field.rest()?;
            if !rest.is_finite() {
                return Err(AnimationGraphError::NonFiniteSample);
            }
            let mut value = rest.clone();
            if !duration.is_zero()
                && matches!(old.value, Value::Quat(_))
                && let Value::Vec4(channels) = rest
            {
                let transform = Transform {
                    rotation: Quat::from_array(channels.to_array()),
                    ..Transform::IDENTITY
                };
                value = Value::Quat(transform.orientation());
                settle.insert(index, rest.clone());
            }
            let sample = if duration.is_zero()
                || difference(&value, &old.value).is_none()
                || pose.replaces_whole_rotation_with_axes(field, fields)
            {
                Sample::release(value)
            } else {
                Sample::new(value.clone(), value, None)
            };
            pose.fields.insert(index, sample);
        }
        if duration.is_zero() {
            return Ok(None);
        }
        let mut offsets = BTreeMap::new();
        for (&index, sample) in &mut pose.fields {
            if sample.restore_native {
                continue;
            }
            let field = fields.field(index);
            let live = || read(world, field, &sample.value).ok();
            if !root_owns(root, field)
                && let Some(outgoing) = previous
                    .previous(fields, index, &sample.value, live)
                    .or_else(|| {
                        live().map(|value| CommittedField {
                            value,
                            velocity: [0.0; 4],
                        })
                    })
                && let Some(initial) = difference(&sample.value, &outgoing.value)
            {
                let relative_rotation = if matches!(sample.value, Value::Quat(_)) {
                    rotation_vector(initial)
                } else {
                    Vec3::ZERO
                };
                let destination = std::mem::replace(&mut sample.value, outgoing.value.clone());
                offsets.insert(
                    index,
                    Offset {
                        outgoing,
                        destination,
                        settle: settle.remove(&index),
                        relative_rotation,
                    },
                );
            }
        }
        Ok((!offsets.is_empty()).then_some(Self {
            duration,
            elapsed: Duration::ZERO,
            offsets,
        }))
    }

    pub(super) fn step(
        mut self,
        world: &World,
        pose: &mut Pose,
        fields: BindingFields<'_>,
        delta: Duration,
        root: Option<RootMotionContext>,
    ) -> Result<Option<Self>, AnimationGraphError> {
        let fields = fields.with_world(world, None);
        self.elapsed = self.elapsed.saturating_add(delta).min(self.duration);
        let elapsed = self.elapsed.as_secs_f64();
        let finished = self.elapsed == self.duration;
        let t = elapsed / self.duration.as_secs_f64();
        let decay = (1.0 - t) * (1.0 - t) * (1.0 + 2.0 * t);
        self.offsets
            .retain(|&index, _| !root_owns(root, fields.field(index)));

        let mut missing = Vec::new();
        for (&index, offset) in &mut self.offsets {
            let field = fields.field(index);
            offset.follow_destination(pose, fields, index);
            if !pose.covers(index, fields)
                && target_available(world, field, &offset.destination, false)?
            {
                let release = finished || pose.replaces_whole_rotation_with_axes(field, fields);
                let destination = if release {
                    offset.settle.as_ref().unwrap_or(&offset.destination)
                } else {
                    &offset.destination
                };
                missing.push((
                    index,
                    if release {
                        Sample::release(destination.clone())
                    } else {
                        Sample::new(destination.clone(), destination.clone(), None)
                    },
                ));
            }
        }
        pose.fields.extend(missing);
        if finished {
            return Ok(None);
        }
        self.offsets.retain(|index, _| {
            !pose
                .fields
                .get(index)
                .is_some_and(|sample| sample.restore_native)
        });

        for (&index, sample) in &mut pose.fields {
            if sample.restore_native {
                continue;
            }
            let field = fields.field(index);
            let offset = self.offsets.get_mut(&index);
            let has_offset = offset.is_some();
            let mut correction = offset
                .map(|offset| offset.correction(elapsed, decay))
                .transpose()?
                .unwrap_or_default();
            if fields.can_fold_axes(field) {
                match field.vector_path() {
                    Some(VectorPath::Axis(axis)) if !has_offset => {
                        if let Some(parent) = fields
                            .find(field, &field.path.segments()[..1])
                            .and_then(|parent| self.offsets.get_mut(&parent))
                            .filter(|parent| linear_vector(&parent.destination))
                        {
                            correction[0] = parent.correction(elapsed, decay)?[axis];
                        }
                    }
                    Some(VectorPath::Whole) if linear_vector(&sample.value) => {
                        for (axis, index) in fields.vector_axes(field).into_iter().enumerate() {
                            if let Some(offset) =
                                index.and_then(|index| self.offsets.get_mut(&index))
                            {
                                correction[axis] = offset.correction(elapsed, decay)?[0];
                            }
                        }
                    }
                    _ => {}
                }
            }
            if correction != [0.0; 4] {
                apply_difference(&mut sample.value, correction)?;
            }
        }
        Ok((!self.offsets.is_empty()).then_some(self))
    }

    pub(super) fn remap(&mut self, indices: &[Option<usize>]) {
        remap(&mut self.offsets, indices);
    }
}

fn linear_vector(value: &Value) -> bool {
    matches!(value, Value::Vec2(_) | Value::Vec3(_) | Value::Vec4(_))
}

fn rotation_vector([x, y, z, _]: [f64; 4]) -> Vec3 {
    Vec3::new(x as f32, y as f32, z as f32)
}

fn root_owns(root: Option<RootMotionContext>, field: &Field) -> bool {
    root.is_some_and(|root| root.extracts_full_pose(field.target, &field.component, &field.path))
}

fn remap<T>(fields: &mut BTreeMap<usize, T>, indices: &[Option<usize>]) {
    *fields = std::mem::take(fields)
        .into_iter()
        .filter_map(|(index, value)| indices[index].map(|retained| (retained, value)))
        .collect();
}

fn read(world: &World, field: &Field, sample: &Value) -> Result<Value, PropertyAnimationError> {
    read_rest_property(world, field.target, &field.component, &field.path, sample)
}

fn target_available(
    world: &World,
    field: &Field,
    value: &Value,
    require_rest: bool,
) -> Result<bool, AnimationGraphError> {
    match read(world, field, value) {
        Ok(_) => Ok(true),
        Err(PropertyAnimationError::MissingComponent(_))
        | Err(PropertyAnimationError::Schema(ComponentCodecError::FieldPath(
            ComponentFieldPathError::IndexOutOfBounds { .. },
        ))) => Ok(false),
        Err(PropertyAnimationError::MissingApplier(_)) if require_rest => Err(field.missing_rest()),
        // An active offset already has a validated destination for a write-only property.
        Err(PropertyAnimationError::MissingApplier(_)) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn difference(from: &Value, to: &Value) -> Option<[f64; 4]> {
    let channels = |value: &Value| {
        Some(
            match value {
                Value::F32(x) => [*x, 0.0, 0.0, 0.0],
                Value::Vec2(v) => [v.x, v.y, 0.0, 0.0],
                Value::Vec3(v) => [v.x, v.y, v.z, 0.0],
                Value::Vec4(v) => v.to_array(),
                Value::Color(c) => [c.r, c.g, c.b, c.a],
                _ => return None,
            }
            .map(f64::from),
        )
    };
    if discriminant(from) != discriminant(to) {
        return None;
    }
    if let (Value::Quat(a), Value::Quat(b)) = (from, to) {
        let mut relative = normalize(*b)? * normalize(*a)?.conjugate();
        if relative.w < 0.0 {
            relative = -relative;
        }
        return Some(
            relative
                .to_scaled_axis()
                .extend(0.0)
                .to_array()
                .map(f64::from),
        );
    }
    let (from, to) = (channels(from)?, channels(to)?);
    from.iter()
        .chain(&to)
        .all(|v| v.is_finite())
        .then(|| std::array::from_fn(|i| to[i] - from[i]))
}

fn apply_difference(value: &mut Value, delta: [f64; 4]) -> Result<(), AnimationGraphError> {
    let sum = |channel: f32, index: usize| {
        let limit = f64::from(f32::MAX);
        (f64::from(channel) + delta[index]).clamp(-limit, limit) as f32
    };
    *value = match *value {
        Value::F32(x) => Value::F32(sum(x, 0)),
        Value::Vec2(v) => Value::Vec2(Vec2::new(sum(v.x, 0), sum(v.y, 1))),
        Value::Vec3(v) => Value::Vec3(Vec3::new(sum(v.x, 0), sum(v.y, 1), sum(v.z, 2))),
        Value::Vec4(v) => Value::Vec4(Vec4::new(
            sum(v.x, 0),
            sum(v.y, 1),
            sum(v.z, 2),
            sum(v.w, 3),
        )),
        Value::Color(c) => Value::Color(Color::rgba(
            sum(c.r, 0),
            sum(c.g, 1),
            sum(c.b, 2),
            sum(c.a, 3),
        )),
        Value::Quat(rotation) => {
            let angle = delta[0].hypot(delta[1]).hypot(delta[2]);
            if angle == 0.0 {
                return Ok(());
            }
            let [x, y, z, _] = delta;
            let axis = Vec3::from_array([x, y, z].map(|v| (v / angle) as f32));
            let rotation = normalize(
                Quat::from_axis_angle(axis, (angle % std::f64::consts::TAU) as f32) * rotation,
            )
            .ok_or(AnimationGraphError::NonFiniteSample)?;
            Value::Quat(rotation)
        }
        _ => return Ok(()),
    };
    Ok(())
}

fn normalize(rotation: Quat) -> Option<Quat> {
    Vec4::from(rotation)
        .try_normalize()
        .map(|channels| Quat::from_array(channels.to_array()))
}
