use nara_ecs::bevy_ecs::entity::EntityHashMap;

use afterpose::inertialize::{InertializerConfig, InertializerState, TransitionMode};
use nara_core::{Quat, Vec3};
use nara_ecs::{Entity, World};
use nara_reflect::Schema;
use nara_scene::spatial::Transform;

use super::reload::Snapshot;
use crate::{
    KeyframeValue,
    graph::pose::{BindingFields, Pose},
};

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct GraphInertializer {
    property: Option<Spring<Vec<Entity>>>,
    #[cfg(feature = "skeletal-3d")]
    skeletal: Option<Spring<()>>,
}

#[derive(Default)]
pub(super) struct PropertyScratch {
    targets: EntityHashMap<TargetSlots>,
    ordered: Vec<(Entity, TargetSlots)>,
    locals: Vec<afterpose::Transform>,
}

struct TargetSlots {
    first_binding: usize,
    translation: Option<usize>,
    translation_axes: [Option<usize>; 3],
    rotation: Option<usize>,
    scale: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
struct Spring<T> {
    entities: T,
    config: InertializerConfig,
    state: InertializerState,
    // Store solver history relative to a per-target f64 reference position. Moving
    // that reference preserves all internal velocities, clocks and residuals, and
    // recentering while inactive prevents unbounded drift across floating-origin rebases.
    origins: Vec<[f64; 3]>,
    rebased: bool,
    has_skipped: bool,
    unfastforwarded_dt: f32,
    last_input: Vec<afterpose::Transform>,
    last_output: Vec<afterpose::Transform>,
    last_velocities: Vec<afterpose::JointVelocity>,
}

impl<T> Spring<T> {
    fn new(
        entities: T,
        last_output: Vec<afterpose::Transform>,
        skeleton: &afterpose::Skeleton,
        cut: Option<f32>,
    ) -> Self {
        let len = last_output.len();
        Self {
            entities,
            origins: Vec::new(),
            rebased: false,
            last_input: last_output.clone(),
            last_output,
            last_velocities: vec![afterpose::JointVelocity::default(); len],
            state: InertializerState::new(skeleton, TransitionMode::Spring),
            config: InertializerConfig {
                mode: TransitionMode::Spring,
                default_halflife: cut.unwrap_or(0.1).max(1e-4),
                inertialize_scale: true,
                ..Default::default()
            },
            has_skipped: false,
            unfastforwarded_dt: 0.0,
        }
    }
    fn recenter_inactive(&mut self, reference: &[afterpose::Transform]) {
        if self.state.is_active() {
            return;
        }
        let needs_recenter = self.rebased
            || reference.iter().zip(&self.origins).any(|(pose, origin)| {
                let dx = f64::from(pose.translation.x) - origin[0];
                let dy = f64::from(pose.translation.y) - origin[1];
                let dz = f64::from(pose.translation.z) - origin[2];
                dx * dx + dy * dy + dz * dz > 256.0 * 256.0
            });
        if !needs_recenter {
            return;
        }
        let mut relative = Vec::with_capacity(reference.len());
        for (pose, origin) in reference.iter().zip(&mut self.origins) {
            *origin = [
                f64::from(pose.translation.x),
                f64::from(pose.translation.y),
                f64::from(pose.translation.z),
            ];
            relative.push(afterpose::Transform::new(
                Vec3::ZERO,
                pose.rotation,
                pose.scale,
            ));
        }
        let _ = self
            .state
            .try_seed_current_pose(&relative, Some(&self.last_velocities));
        self.rebased = false;
    }
    fn update_tracked_velocities(
        &mut self,
        prev: &[afterpose::Transform],
        curr: &[afterpose::Transform],
        dt: f32,
    ) {
        if !(dt.is_finite() && dt > 1e-6) {
            return;
        }
        let inv_dt = 1.0 / f64::from(dt);
        for ((vel, prev_t), curr_t) in self.last_velocities.iter_mut().zip(prev).zip(curr) {
            let linear = Vec3::new(
                ((f64::from(curr_t.translation.x) - f64::from(prev_t.translation.x)) * inv_dt)
                    as f32,
                ((f64::from(curr_t.translation.y) - f64::from(prev_t.translation.y)) * inv_dt)
                    as f32,
                ((f64::from(curr_t.translation.z) - f64::from(prev_t.translation.z)) * inv_dt)
                    as f32,
            );
            let mut delta_q = curr_t.rotation * prev_t.rotation.conjugate();
            if delta_q.w < 0.0 {
                delta_q = -delta_q;
            }
            let (axis, angle) = delta_q.normalize().to_axis_angle();
            let angular = axis * (angle / dt);
            if linear.is_finite() {
                vel.linear = linear;
            }
            if angular.is_finite() {
                vel.angular = angular;
            }
        }
    }
    fn skip(&mut self, dt: f32) {
        if self.state.is_active()
            && self
                .state
                .fast_forward_spring_ticks(&self.config, 1, dt)
                .is_ok()
        {
            self.has_skipped = true;
        } else {
            self.unfastforwarded_dt = (self.unfastforwarded_dt + dt).min(f32::MAX);
        }
    }
    fn advance(&mut self, locals: &mut [afterpose::Transform], dt: f32, cut: Option<f32>) -> bool {
        let was_active = self.state.is_active();
        if !was_active {
            // Recenter before evaluating a cut or tracking step so any accumulated
            // floating-origin rebases never degrade f32 relative translation precision.
            let anchor = self.last_output.clone();
            self.recenter_inactive(&anchor);
        }
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        let elapsed = std::mem::take(&mut self.unfastforwarded_dt);
        let step = if let Some(halflife) = cut {
            if self.has_skipped || elapsed > 0.0 {
                // Reuse the output buffer to decay the offset against the raw destination.
                self.last_output.copy_from_slice(&self.last_input);
                for (output, origin) in self.last_output.iter_mut().zip(&self.origins) {
                    output.translation = Vec3::new(
                        (f64::from(output.translation.x) - origin[0]) as f32,
                        (f64::from(output.translation.y) - origin[1]) as f32,
                        (f64::from(output.translation.z) - origin[2]) as f32,
                    );
                }
                self.state
                    .update_locals(&self.config, &mut self.last_output, None, elapsed);
            }
            self.config.default_halflife = halflife.max(1e-4);

            dt
        } else {
            (dt + elapsed).min(f32::MAX)
        };
        self.has_skipped = false;
        let prev_output = self.last_output.clone();
        self.last_input.copy_from_slice(locals);
        for (local, origin) in locals.iter_mut().zip(&self.origins) {
            local.translation = Vec3::new(
                (f64::from(local.translation.x) - origin[0]) as f32,
                (f64::from(local.translation.y) - origin[1]) as f32,
                (f64::from(local.translation.z) - origin[2]) as f32,
            );
        }
        if cut.is_some() {
            self.state
                .trigger_transition(&self.config, locals, None, None);
        }
        self.state.update_locals(&self.config, locals, None, step);
        for (local, origin) in locals.iter_mut().zip(&self.origins) {
            local.translation = Vec3::new(
                (f64::from(local.translation.x) + origin[0]) as f32,
                (f64::from(local.translation.y) + origin[1]) as f32,
                (f64::from(local.translation.z) + origin[2]) as f32,
            );
        }
        self.update_tracked_velocities(&prev_output, locals, step);
        self.last_output.copy_from_slice(locals);
        if !self.state.is_active() {
            self.recenter_inactive(locals);
        }
        was_active || cut.is_some() || self.state.is_active()
    }
}

fn flat_skeleton(bone_count: usize) -> Option<afterpose::Skeleton> {
    if bone_count == 0 {
        return None;
    }
    let mut builder = afterpose::SkeletonBuilder::new(afterpose::CoordSystem::RH_Y_UP);
    for _ in 0..bone_count {
        builder.add_bone(None, afterpose::Transform::IDENTITY);
    }
    builder.build().ok().map(|(skeleton, _)| skeleton)
}

#[inline]
fn nara_transform_to_afterpose(t: Transform) -> afterpose::Transform {
    afterpose::Transform::new(t.translation, t.orientation(), t.scale)
}

fn normalized(q: Quat) -> Option<Quat> {
    let norm = q.length_squared();
    (norm.is_finite() && norm > 1e-12).then(|| q.normalize())
}
impl GraphInertializer {
    pub(super) fn rebase(&mut self, roots: &mut nara_scene::SpatialRoots, delta: Vec3) {
        let Some(prop) = &mut self.property else {
            return;
        };
        for (i, &target) in prop.entities.iter().enumerate() {
            if roots.contains(target) {
                prop.last_input[i].translation -= delta;
                prop.last_output[i].translation -= delta;
                prop.origins[i][0] -= f64::from(delta.x);
                prop.origins[i][1] -= f64::from(delta.y);
                prop.origins[i][2] -= f64::from(delta.z);
                prop.rebased = true;
            }
        }
    }

    #[cfg(feature = "skeletal-3d")]
    pub(super) fn clear_skeletal(&mut self) {
        self.skeletal = None;
    }

    #[must_use]
    pub(super) fn is_active(&self) -> bool {
        #[cfg(feature = "skeletal-3d")]
        if self.skeletal.as_ref().is_some_and(|s| s.state.is_active()) {
            return true;
        }
        self.property.as_ref().is_some_and(|s| s.state.is_active())
    }

    pub(super) fn remove_despawned(&mut self, despawned: &[Entity]) {
        if despawned.is_empty() {
            return;
        }
        if let Some(prop) = &self.property
            && prop
                .entities
                .iter()
                .any(|entity| despawned.contains(entity))
        {
            self.property = None;
        }
    }

    /// Advances active spring inertializers analytically during URO skipped ticks so
    /// pose-decimated characters converge identically when evaluation resumes. Also tracks
    /// elapsed time while inactive or when variable step sizes prevent fixed-dt fast-forward.
    pub(super) fn fast_forward_uro(&mut self, dt_secs: f32) {
        if !(dt_secs.is_finite() && dt_secs > 0.0) {
            return;
        }
        if let Some(prop) = &mut self.property {
            prop.skip(dt_secs);
        }
        #[cfg(feature = "skeletal-3d")]
        if let Some(skel) = &mut self.skeletal {
            skel.skip(dt_secs);
        }
    }

    /// Runs `afterpose` single-cut spring inertialization directly on a skeletal local pose slice.
    #[cfg(feature = "skeletal-3d")]
    pub(super) fn apply_skeletal(
        &mut self,
        locals: &mut [afterpose::Transform],
        dt_secs: f32,
        cut_halflife: Option<f32>,
    ) {
        let bone_count = locals.len();
        if bone_count == 0 {
            return;
        }
        let rebuild = self
            .skeletal
            .as_ref()
            .is_none_or(|state| state.last_output.len() != bone_count);
        if rebuild {
            let Some(skeleton) = flat_skeleton(bone_count) else {
                return;
            };
            self.skeletal = Some(Spring::new((), locals.to_vec(), &skeleton, cut_halflife));
        }
        if let Some(spring) = &mut self.skeletal {
            spring.advance(locals, dt_secs, cut_halflife);
        }
    }

    /// Runs `afterpose` single-cut spring inertialization on bound ECS `Transform` fields in `pose`.
    /// When neither `keep_tracking` nor `cut_halflife` nor an active transition is present, this
    /// is a zero-cost no-op that leaves property poses bit-identical.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_property_pose(
        &mut self,
        world: &World,
        pose: &mut Pose,
        fields: BindingFields<'_>,
        scratch: &mut PropertyScratch,
        snapshot: &Snapshot,
        dt_secs: f32,
        keep_tracking: bool,
        cut_halflife: Option<f32>,
    ) {
        if !keep_tracking && cut_halflife.is_none() && self.property.is_none() {
            return;
        }
        let PropertyScratch {
            targets: by_entity,
            ordered,
            locals: dst_locals,
        } = scratch;
        ordered.clear();
        dst_locals.clear();
        for (&binding_idx, sample) in &pose.fields {
            if sample.restore_native {
                continue;
            }
            let field = fields.field(binding_idx);
            use crate::player::TransformField3d;
            if field.component.as_str() != Transform::COMPONENT_ID {
                continue;
            }
            let Some(channel) = TransformField3d::parse(&field.path) else {
                continue;
            };
            let entry = by_entity.entry(field.target).or_insert(TargetSlots {
                first_binding: binding_idx,
                translation: None,
                translation_axes: [None; 3],
                rotation: None,
                scale: None,
            });
            entry.first_binding = entry.first_binding.min(binding_idx);
            match (channel, &sample.value) {
                (TransformField3d::Translation(Some(axis)), KeyframeValue::F32(_)) => {
                    entry.translation_axes[axis] = Some(binding_idx)
                }
                (TransformField3d::Translation(None), KeyframeValue::Vec3(_)) => {
                    entry.translation = Some(binding_idx)
                }
                (TransformField3d::Rotation(None), KeyframeValue::Quat(_)) => {
                    entry.rotation = Some(binding_idx)
                }
                (TransformField3d::Scale(None), KeyframeValue::Vec3(_)) => {
                    entry.scale = Some(binding_idx)
                }
                _ => {}
            }
        }
        ordered.extend(by_entity.drain().filter(|(_, slots)| {
            slots.translation.is_some()
                || slots.translation_axes.iter().any(Option::is_some)
                || slots.rotation.is_some()
                || slots.scale.is_some()
        }));
        if ordered.is_empty() {
            self.property = None;
            return;
        }
        ordered.sort_unstable_by_key(|(_, slots)| slots.first_binding);
        for &(entity, ref slots) in ordered.iter() {
            let live = world.get::<Transform>(entity).copied().unwrap_or_default();
            let mut local = nara_transform_to_afterpose(live);
            let value = |slot: Option<usize>| Some(&pose.fields.get(&slot?)?.value);
            if let Some(KeyframeValue::Vec3(v)) = value(slots.translation) {
                local.translation = *v;
            }
            for (axis, slot) in slots.translation_axes.into_iter().enumerate() {
                if let Some(KeyframeValue::F32(v)) = value(slot) {
                    local.translation[axis] = *v;
                }
            }
            if let Some(KeyframeValue::Vec3(v)) = value(slots.scale) {
                local.scale = *v;
            }
            if let Some(KeyframeValue::Quat(q)) = value(slots.rotation) {
                local.rotation = *q;
            }
            local.rotation = normalized(local.rotation).unwrap_or(Quat::IDENTITY);
            dst_locals.push(local);
        }

        let need_rebuild = self.property.as_ref().is_none_or(|prop| {
            !prop
                .entities
                .iter()
                .eq(ordered.iter().map(|(entity, _)| entity))
        });
        if need_rebuild {
            let Some(skeleton) = flat_skeleton(ordered.len()) else {
                return;
            };
            let previous: EntityHashMap<_> = self
                .property
                .iter()
                .flat_map(|p| p.entities.iter().copied().zip(&p.last_output))
                .collect();
            let mut seed_locals = Vec::with_capacity(ordered.len());
            let mut seed_vels = Vec::with_capacity(ordered.len());
            let mut has_seed = false;
            for &(entity, ref slots) in ordered.iter() {
                let live = world.get::<Transform>(entity).copied().unwrap_or_default();
                let mut tr = nara_transform_to_afterpose(live);
                let mut vel = afterpose::JointVelocity::default();
                if let Some(&&prior) = previous.get(&entity) {
                    tr = prior;
                    has_seed = true;
                } else {
                    if let Some(idx) = slots.translation
                        && let Some((KeyframeValue::Vec3(v), sv)) = snapshot.field(idx)
                    {
                        tr.translation = *v;
                        vel.linear = Vec3::new(sv[0] as f32, sv[1] as f32, sv[2] as f32);
                        has_seed = true;
                    }
                    for (axis, slot) in slots.translation_axes.into_iter().enumerate() {
                        if let Some((KeyframeValue::F32(position), velocity)) =
                            slot.and_then(|i| snapshot.field(i))
                        {
                            tr.translation[axis] = *position;
                            vel.linear[axis] = velocity[0] as f32;
                            has_seed = true;
                        }
                    }
                    if let Some(idx) = slots.rotation
                        && let Some((KeyframeValue::Quat(q), sv)) = snapshot.field(idx)
                    {
                        tr.rotation = normalized(*q).unwrap_or(tr.rotation);
                        vel.angular = Vec3::new(sv[0] as f32, sv[1] as f32, sv[2] as f32);
                        has_seed = true;
                    }
                    if let Some(idx) = slots.scale
                        && let Some((KeyframeValue::Vec3(v), _)) = snapshot.field(idx)
                    {
                        tr.scale = *v;
                        has_seed = true;
                    }
                }
                seed_locals.push(tr);
                seed_vels.push(vel);
            }
            let entities = ordered.iter().map(|(entity, _)| *entity).collect();
            let mut spring = Spring::new(entities, seed_locals, &skeleton, cut_halflife);
            spring.origins = spring
                .last_output
                .iter()
                .map(|t| {
                    [
                        f64::from(t.translation.x),
                        f64::from(t.translation.y),
                        f64::from(t.translation.z),
                    ]
                })
                .collect();
            spring.last_velocities.clone_from(&seed_vels);
            if has_seed {
                let mut relative = spring.last_output.clone();
                for seed in &mut relative {
                    seed.translation = Vec3::ZERO;
                }
                let _ = spring
                    .state
                    .try_seed_current_pose(&relative, Some(&seed_vels));
            }
            drop(previous);
            self.property = Some(spring);
        }
        if let Some(prop) = &mut self.property
            && prop.advance(dst_locals, dt_secs, cut_halflife)
        {
            for ((_, slots), output) in ordered.iter().zip(dst_locals) {
                for (axis, slot) in slots.translation_axes.into_iter().enumerate() {
                    if let Some(sample) = slot.and_then(|idx| pose.fields.get_mut(&idx)) {
                        sample.value = KeyframeValue::F32(output.translation[axis]);
                    }
                }
                for (slot, value) in [
                    (slots.translation, KeyframeValue::Vec3(output.translation)),
                    (slots.rotation, KeyframeValue::Quat(output.rotation)),
                    (slots.scale, KeyframeValue::Vec3(output.scale)),
                ] {
                    if let Some(sample) = slot.and_then(|idx| pose.fields.get_mut(&idx)) {
                        sample.value = value;
                    }
                }
            }
        }
    }

    #[cfg(feature = "skeletal-3d")]
    pub(super) fn presented_locals(&self) -> Option<&[afterpose::Transform]> {
        self.skeletal.as_ref().map(|s| s.last_output.as_slice())
    }
}

#[test]
fn cut_after_skip_uses_the_unfiltered_destination() {
    let skeleton = flat_skeleton(1).unwrap();
    let mut dst = [afterpose::Transform::IDENTITY];
    let mut spring = Spring::new((), dst.to_vec(), &skeleton, None);
    spring.advance(&mut dst, 0.01, None);
    dst[0].translation.x = 10.;
    spring.advance(&mut dst, 0.01, Some(0.1));
    assert_ne!(dst[0].translation.x, 10.);
    spring.skip(0.01);
    assert!(spring.has_skipped);
    let mut expected = spring.clone();
    let mut raw = [afterpose::Transform::IDENTITY];
    raw[0].translation.x = 10.;
    expected.advance(&mut raw, 0., None);
    let mut next = [afterpose::Transform::IDENTITY];
    let mut actual = next;
    expected.advance(&mut next, 0.01, Some(0.1));
    spring.advance(&mut actual, 0.01, Some(0.1));
    assert_eq!(actual, next);
}

#[test]
fn cut_decays_unfastforwarded_time_without_a_successful_skip() {
    let skeleton = flat_skeleton(1).unwrap();
    let mut input = [afterpose::Transform::IDENTITY];
    let mut spring = Spring::new((), input.to_vec(), &skeleton, None);
    spring.advance(&mut input, 0.01, None);
    input[0].translation.x = 10.;
    spring.advance(&mut input, 0.01, Some(0.1));
    let mut reference = spring.clone();
    input[0].translation.x = 10.;
    reference.advance(&mut input, 0.075, None);
    spring.unfastforwarded_dt = 0.075;
    let mut expected = [afterpose::Transform::IDENTITY];
    let mut actual = expected;
    reference.advance(&mut expected, 0.01, Some(0.1));
    spring.advance(&mut actual, 0.01, Some(0.1));
    assert_eq!(actual, expected);
}
