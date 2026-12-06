use std::{collections::BTreeMap, mem::discriminant, time::Duration};

use bevy_ecs::{entity::Entity, world::World};
use nara_core::{Color, Quat, Vec2, Vec3, Vec4};
use nara_reflect::{ComponentCodecError, ComponentFieldPathError};

use super::{MachineState, Node, NodeState, Playback, TickScratch};
use crate::animation::{
    KeyframeValue as Value, PropertyAnimationError,
    graph::{
        AnimationGraphError, AnimationStateEventKind,
        loader::RuntimeGraph,
        pose::{
            BindingFields, Field, Pose, Sample, VectorPath, merge_vector_channel, vector_channel,
        },
    },
    player::read_rest_property,
};

pub(super) fn migrate_states(
    previous: &Playback,
    data: &RuntimeGraph,
    entity: Entity,
    scratch: &mut TickScratch,
) {
    migrate(
        previous,
        previous.asset.graph.0.root(),
        data,
        data.root(),
        entity,
        scratch,
    );
}

fn migrate(
    previous: &Playback,
    old: usize,
    data: &RuntimeGraph,
    new: usize,
    entity: Entity,
    scratch: &mut TickScratch,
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
            migrate(previous, *a, data, *b, entity, scratch);
            migrate(previous, *al, data, *bl, entity, scratch);
        }
        (Node::Layer { base, .. }, _) => migrate(previous, *base, data, new, entity, scratch),
        (_, Node::Layer { base, .. }) => migrate(previous, old, data, *base, entity, scratch),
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
                scratch.nodes[new] = NodeState::Machine(MachineState {
                    current,
                    ..MachineState::default()
                });
                migrate(
                    previous,
                    old_state.node,
                    data,
                    new_machine.states[current].node,
                    entity,
                    scratch,
                );
            } else {
                scratch.queue_state_events(
                    entity,
                    old_state,
                    AnimationStateEventKind::Exit,
                    Duration::ZERO,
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
                    migrate(previous, ac[index], data, child, entity, scratch);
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
                    migrate(previous, ac[index], data, child, entity, scratch);
                }
            }
        }
        _ => {}
    }
}

pub(super) struct Snapshot(BTreeMap<usize, CommittedField>);

#[derive(Clone)]
struct CommittedField {
    value: Value,
    velocity: [f64; 4],
}

impl Snapshot {
    pub(super) const fn new() -> Self {
        Self(BTreeMap::new())
    }

    pub(super) fn capture(
        &self,
        world: &World,
        fields: BindingFields<'_>,
        samples: &[(usize, Value)],
        delta: Duration,
    ) -> Self {
        let fields = fields.with_world(world, None);
        Self(
            samples
                .iter()
                .map(|(index, sample)| {
                    let value = read(world, fields.field(*index), sample)
                        .unwrap_or_else(|_| sample.clone());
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
                    (*index, CommittedField { value, velocity })
                })
                .collect(),
        )
    }

    pub(super) fn remap(&mut self, indices: &[Option<usize>]) {
        remap(&mut self.0, indices);
    }

    fn previous(
        &self,
        fields: BindingFields<'_>,
        index: usize,
        shape: &Value,
        live: impl FnOnce() -> Option<Value>,
    ) -> Option<CommittedField> {
        if let Some(previous) = self.0.get(&index)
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
                let previous = self.0.get(&parent)?;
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
                    if let Some(previous) = index.and_then(|index| self.0.get(&index))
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

#[derive(Clone)]
pub(super) struct DeadBlend {
    duration: Duration,
    elapsed: Duration,
    offsets: BTreeMap<usize, Offset>,
}

#[derive(Clone)]
struct Offset {
    destination: Value,
    difference: [f64; 4],
    velocity: [f64; 4],
}

impl DeadBlend {
    pub(super) fn start(
        world: &World,
        pose: &mut Pose,
        fields: BindingFields<'_>,
        previous: &Snapshot,
        duration: Duration,
    ) -> Result<Option<Self>, AnimationGraphError> {
        let fields = fields.with_world(world, None);
        for (&index, old) in &previous.0 {
            if pose.covers(index, fields) {
                continue;
            }
            let field = fields.field(index);
            if target_gone(world, field, &old.value) {
                continue;
            }
            let rest = field.rest()?.clone();
            if !rest.is_finite() {
                return Err(AnimationGraphError::NonFiniteSample);
            }
            pose.fields
                .insert(index, Sample::new(rest.clone(), rest.clone(), None));
        }
        if duration.is_zero() {
            return Ok(None);
        }
        let mut offsets = BTreeMap::new();
        for (&index, sample) in &mut pose.fields {
            let live = || read(world, fields.field(index), &sample.value).ok();
            if let Some(outgoing) = previous
                .previous(fields, index, &sample.value, live)
                .or_else(|| {
                    live().map(|value| CommittedField {
                        value,
                        velocity: [0.0; 4],
                    })
                })
                && let Some(difference) = difference(&sample.value, &outgoing.value)
            {
                offsets.insert(
                    index,
                    Offset {
                        destination: sample.value.clone(),
                        difference,
                        velocity: outgoing.velocity,
                    },
                );
                sample.value = outgoing.value;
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
    ) -> Result<Option<Self>, AnimationGraphError> {
        self.elapsed = self.elapsed.saturating_add(delta).min(self.duration);
        let elapsed = self.elapsed.as_secs_f64();
        let t = elapsed / self.duration.as_secs_f64();
        let decay = (1.0 - t) * (1.0 - t) * (1.0 + 2.0 * t);
        // A state may stop writing a channel before its offset has decayed. Finish at
        // that channel's latest unblended sample, or its rest pose if it was retired.
        let missing: Vec<_> = self
            .offsets
            .iter()
            .filter(|&(&index, offset)| {
                !pose.covers(index, fields)
                    && !target_gone(world, fields.field(index), &offset.destination)
            })
            .map(|(&index, offset)| {
                let value = &offset.destination;
                (index, Sample::new(value.clone(), value.clone(), None))
            })
            .collect();
        pose.fields.extend(missing);
        for (&index, offset) in &mut self.offsets {
            let Some(sample) = pose.fields.get_mut(&index) else {
                continue;
            };
            if discriminant(&offset.destination) != discriminant(&sample.value) {
                offset.difference = [0.0; 4];
                offset.velocity = [0.0; 4];
            }
            offset.destination = sample.value.clone();
            if decay > 0.0 {
                let correction = std::array::from_fn(|i| {
                    (offset.difference[i] + offset.velocity[i] * elapsed) * decay
                });
                apply_difference(&mut sample.value, correction)?;
            }
        }
        Ok((self.elapsed < self.duration).then_some(self))
    }

    pub(super) fn remap(&mut self, indices: &[Option<usize>]) {
        remap(&mut self.offsets, indices);
    }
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

fn target_gone(world: &World, field: &Field, value: &Value) -> bool {
    matches!(
        read(world, field, value),
        Err(PropertyAnimationError::MissingComponent(_) | PropertyAnimationError::MissingApplier(_))
            | Err(PropertyAnimationError::Schema(
                ComponentCodecError::FieldPath(ComponentFieldPathError::IndexOutOfBounds { .. })
            ))
    )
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
