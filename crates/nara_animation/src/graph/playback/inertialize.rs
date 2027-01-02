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
    property: Option<PropertySpring>,
    #[cfg(feature = "skeletal-3d")]
    skeletal: Option<Spring<()>>,
    #[cfg(feature = "skeletal-3d")]
    presented_locals: Vec<afterpose::Transform>,
}

pub(super) type PropertySpring = Spring<Vec<Entity>>;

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

#[derive(Clone, Debug)]
pub(super) struct Spring<T> {
    entities: T,
    config: InertializerConfig,
    state: InertializerState,
    // Store solver history relative to a per-target f64 reference position. Moving
    // that reference preserves all internal velocities, clocks and residuals, and
    // recentering while inactive prevents unbounded drift across floating-origin rebases.
    origins: Vec<[f64; 3]>,
    rebased: bool,
    has_skipped: bool,
    fast_forwarded_dt: f32,
    unfastforwarded_dt: f32,
    last_input: Vec<afterpose::Transform>,
    last_output: Vec<afterpose::Transform>,
    last_velocities: Vec<afterpose::JointVelocity>,
    prev_output: Vec<afterpose::Transform>,
    relative_scratch: Vec<afterpose::Transform>,
}

impl<T: PartialEq> PartialEq for Spring<T> {
    fn eq(&self, other: &Self) -> bool {
        self.entities == other.entities
            && self.config == other.config
            && self.state == other.state
            && self.origins == other.origins
            && self.rebased == other.rebased
            && self.has_skipped == other.has_skipped
            && self.fast_forwarded_dt == other.fast_forwarded_dt
            && self.unfastforwarded_dt == other.unfastforwarded_dt
            && self.last_input == other.last_input
            && self.last_output == other.last_output
            && self.last_velocities == other.last_velocities
    }
}

fn subtract_origins(transforms: &mut [afterpose::Transform], origins: &[[f64; 3]]) {
    for (transform, origin) in transforms.iter_mut().zip(origins) {
        transform.translation = Vec3::new(
            (f64::from(transform.translation.x) - origin[0]) as f32,
            (f64::from(transform.translation.y) - origin[1]) as f32,
            (f64::from(transform.translation.z) - origin[2]) as f32,
        );
    }
}

fn add_origins(transforms: &mut [afterpose::Transform], origins: &[[f64; 3]]) {
    for (transform, origin) in transforms.iter_mut().zip(origins) {
        transform.translation = Vec3::new(
            (f64::from(transform.translation.x) + origin[0]) as f32,
            (f64::from(transform.translation.y) + origin[1]) as f32,
            (f64::from(transform.translation.z) + origin[2]) as f32,
        );
    }
}

fn compute_velocity(
    prev: afterpose::Transform,
    curr: afterpose::Transform,
    dt: f32,
) -> afterpose::JointVelocity {
    if !(dt.is_finite() && dt > 1e-6) {
        return afterpose::JointVelocity::default();
    }
    let inv_dt = 1.0 / f64::from(dt);
    let linear = Vec3::new(
        ((f64::from(curr.translation.x) - f64::from(prev.translation.x)) * inv_dt) as f32,
        ((f64::from(curr.translation.y) - f64::from(prev.translation.y)) * inv_dt) as f32,
        ((f64::from(curr.translation.z) - f64::from(prev.translation.z)) * inv_dt) as f32,
    );
    let mut delta_q = curr.rotation * prev.rotation.conjugate();
    if delta_q.w < 0.0 {
        delta_q = -delta_q;
    }
    let (axis, angle) = delta_q.normalize().to_axis_angle();
    let angular = axis * (angle / dt);
    afterpose::JointVelocity {
        linear: if linear.is_finite() {
            linear
        } else {
            Vec3::ZERO
        },
        angular: if angular.is_finite() {
            angular
        } else {
            Vec3::ZERO
        },
    }
}

fn lerp_transform(
    prev: afterpose::Transform,
    curr: afterpose::Transform,
    alpha: f64,
) -> afterpose::Transform {
    let lerp_vec3 = |a: Vec3, b: Vec3| {
        Vec3::new(
            (f64::from(a.x) + (f64::from(b.x) - f64::from(a.x)) * alpha) as f32,
            (f64::from(a.y) + (f64::from(b.y) - f64::from(a.y)) * alpha) as f32,
            (f64::from(a.z) + (f64::from(b.z) - f64::from(a.z)) * alpha) as f32,
        )
    };
    let translation = lerp_vec3(prev.translation, curr.translation);
    let scale = lerp_vec3(prev.scale, curr.scale);
    let rotation =
        normalized(prev.rotation.slerp(curr.rotation, alpha as f32)).unwrap_or(curr.rotation);
    afterpose::Transform::new(
        if translation.is_finite() {
            translation
        } else {
            curr.translation
        },
        rotation,
        if scale.is_finite() { scale } else { curr.scale },
    )
}

fn update_velocities(
    velocities: &mut [afterpose::JointVelocity],
    prev: &[afterpose::Transform],
    curr: &[afterpose::Transform],
    dt: f32,
) {
    if !(dt.is_finite() && dt > 1e-6) {
        return;
    }
    let inv_dt = 1.0 / f64::from(dt);
    for ((vel, prev_t), curr_t) in velocities.iter_mut().zip(prev).zip(curr) {
        let linear = Vec3::new(
            ((f64::from(curr_t.translation.x) - f64::from(prev_t.translation.x)) * inv_dt) as f32,
            ((f64::from(curr_t.translation.y) - f64::from(prev_t.translation.y)) * inv_dt) as f32,
            ((f64::from(curr_t.translation.z) - f64::from(prev_t.translation.z)) * inv_dt) as f32,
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

fn recenter_inactive_fields(
    state: &mut InertializerState,
    origins: &mut [[f64; 3]],
    rebased: &mut bool,
    relative: &mut Vec<afterpose::Transform>,
    last_velocities: &[afterpose::JointVelocity],
    reference: &[afterpose::Transform],
) {
    if state.is_active() {
        return;
    }
    if origins.is_empty() {
        *rebased = false;
        return;
    }
    let needs_recenter = *rebased
        || reference.iter().zip(origins.iter()).any(|(pose, origin)| {
            let dx = f64::from(pose.translation.x) - origin[0];
            let dy = f64::from(pose.translation.y) - origin[1];
            let dz = f64::from(pose.translation.z) - origin[2];
            dx * dx + dy * dy + dz * dz > 256.0 * 256.0
        });
    if !needs_recenter {
        return;
    }
    relative.clear();
    relative.reserve(reference.len().saturating_sub(relative.capacity()));
    for (pose, origin) in reference.iter().zip(origins.iter_mut()) {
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
    let _ = state.try_seed_current_pose(relative, Some(last_velocities));
    *rebased = false;
}

impl PropertySpring {
    fn copy_from_reuse(&mut self, other: &Self) {
        self.entities.clone_from(&other.entities);
        self.config.mode = other.config.mode;
        self.config.default_halflife = other.config.default_halflife;
        if self.config.bone_halflife_scale.len() == other.config.bone_halflife_scale.len() {
            self.config
                .bone_halflife_scale
                .copy_from_slice(&other.config.bone_halflife_scale);
        } else {
            self.config.bone_halflife_scale = other.config.bone_halflife_scale.clone();
        }
        self.config.inertialize_scale = other.config.inertialize_scale;
        self.config.dead_blend = other.config.dead_blend;
        if self.last_output.len() == other.last_output.len() {
            self.state.copy_from(&other.state);
        } else {
            self.state = other.state.clone();
        }
        self.origins.clone_from(&other.origins);
        self.rebased = other.rebased;
        self.has_skipped = other.has_skipped;
        self.fast_forwarded_dt = other.fast_forwarded_dt;
        self.unfastforwarded_dt = other.unfastforwarded_dt;
        self.last_input.clone_from(&other.last_input);
        self.last_output.clone_from(&other.last_output);
        self.last_velocities.clone_from(&other.last_velocities);
    }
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
            prev_output: Vec::new(),
            relative_scratch: Vec::new(),
            state: InertializerState::new(skeleton, TransitionMode::Spring),
            config: InertializerConfig {
                mode: TransitionMode::Spring,
                default_halflife: cut.unwrap_or(0.1).max(1e-4),
                inertialize_scale: true,
                ..Default::default()
            },
            has_skipped: false,
            fast_forwarded_dt: 0.0,
            unfastforwarded_dt: 0.0,
        }
    }

    fn flush_skipped(&mut self, in_velocities: Option<&[afterpose::JointVelocity]>) -> f32 {
        let elapsed = std::mem::take(&mut self.unfastforwarded_dt);
        let fast_forwarded = std::mem::take(&mut self.fast_forwarded_dt);
        self.has_skipped = false;
        self.prev_output.clone_from(&self.last_output);
        self.last_output.copy_from_slice(&self.last_input);
        subtract_origins(&mut self.last_output, &self.origins);
        self.state
            .update_locals(&self.config, &mut self.last_output, in_velocities, elapsed);
        add_origins(&mut self.last_output, &self.origins);
        let flush_dt = (elapsed + fast_forwarded).min(f32::MAX);
        update_velocities(
            &mut self.last_velocities,
            &self.prev_output,
            &self.last_output,
            flush_dt,
        );
        flush_dt
    }

    fn skip(&mut self, dt: f32) {
        if self.state.is_active()
            && self
                .state
                .fast_forward_spring_ticks(&self.config, 1, dt)
                .is_ok()
        {
            self.has_skipped = true;
            self.fast_forwarded_dt = (self.fast_forwarded_dt + dt).min(f32::MAX);
        } else {
            self.unfastforwarded_dt = (self.unfastforwarded_dt + dt).min(f32::MAX);
        }
    }

    #[cfg(any(feature = "skeletal-3d", test))]
    fn advance(&mut self, locals: &mut [afterpose::Transform], dt: f32, cut: Option<f32>) -> bool {
        self.advance_with_velocities(locals, None, dt, cut)
    }

    fn advance_with_velocities(
        &mut self,
        locals: &mut [afterpose::Transform],
        in_velocities: Option<&[afterpose::JointVelocity]>,
        dt: f32,
        cut: Option<f32>,
    ) -> bool {
        let was_active = self.state.is_active();
        if !was_active && self.rebased {
            // Recenter before evaluating a cut or tracking step so any accumulated
            // floating-origin rebases never degrade f32 relative translation precision.
            recenter_inactive_fields(
                &mut self.state,
                &mut self.origins,
                &mut self.rebased,
                &mut self.relative_scratch,
                &self.last_velocities,
                &self.last_output,
            );
        }
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        let elapsed = std::mem::take(&mut self.unfastforwarded_dt);
        let fast_forwarded_dt = std::mem::take(&mut self.fast_forwarded_dt);
        let step = if let Some(halflife) = cut {
            if was_active && (self.has_skipped || elapsed > 0.0) {
                // Reuse the output buffer to decay the offset against the raw destination,
                // then restore absolute coordinates so `prev_output` matches `locals`.
                self.last_output.copy_from_slice(&self.last_input);
                subtract_origins(&mut self.last_output, &self.origins);
                self.state
                    .update_locals(&self.config, &mut self.last_output, None, elapsed);
                add_origins(&mut self.last_output, &self.origins);
            }
            self.config.default_halflife = halflife.max(1e-4);

            dt
        } else {
            (dt + elapsed).min(f32::MAX)
        };
        self.has_skipped = false;
        self.prev_output.clone_from(&self.last_output);
        self.last_input.copy_from_slice(locals);
        subtract_origins(locals, &self.origins);
        if cut.is_some() {
            self.state
                .trigger_transition(&self.config, locals, None, None);
        }
        self.state
            .update_locals(&self.config, locals, in_velocities, step);
        add_origins(locals, &self.origins);
        let vel_dt = if cut.is_some() {
            step
        } else {
            (step + fast_forwarded_dt).min(f32::MAX)
        };
        if let Some(vels) = in_velocities
            && !was_active
            && !self.state.is_active()
            && cut.is_none()
        {
            self.last_velocities.copy_from_slice(vels);
        } else {
            update_velocities(&mut self.last_velocities, &self.prev_output, locals, vel_dt);
        }
        self.last_output.copy_from_slice(locals);
        if !self.state.is_active() {
            recenter_inactive_fields(
                &mut self.state,
                &mut self.origins,
                &mut self.rebased,
                &mut self.relative_scratch,
                &self.last_velocities,
                locals,
            );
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
        self.presented_locals.clear();
    }

    pub(super) fn has_property(&self) -> bool {
        self.property.is_some()
    }

    #[cfg(all(test, feature = "skeletal-3d"))]
    pub(super) fn has_skeletal_spring(&self) -> bool {
        self.skeletal.is_some()
    }

    pub(super) fn stage_property_into(&self, staged: &mut Option<PropertySpring>) {
        match (&self.property, staged.as_mut()) {
            (Some(src), Some(dst)) => dst.copy_from_reuse(src),
            (Some(src), None) => *staged = Some(src.clone()),
            (None, _) => *staged = None,
        }
    }

    pub(super) fn swap_property(&mut self, staged: &mut Option<PropertySpring>) {
        std::mem::swap(&mut self.property, staged);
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
    /// In `CrossFade` mode without an active transition or cut, copies into lightweight
    /// `presented_locals` without allocating a `Spring` or computing per-bone angular velocities.
    #[cfg(feature = "skeletal-3d")]
    pub(super) fn apply_skeletal(
        &mut self,
        locals: &mut [afterpose::Transform],
        dt_secs: f32,
        keep_tracking: bool,
        cut_halflife: Option<f32>,
    ) {
        let bone_count = locals.len();
        if bone_count == 0 {
            self.clear_skeletal();
            return;
        }
        if !keep_tracking && cut_halflife.is_none() && self.skeletal.is_none() {
            self.presented_locals.clear();
            self.presented_locals.extend_from_slice(locals);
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
            let spring = if self.presented_locals.len() == bone_count {
                let mut spring = Spring::new(
                    (),
                    std::mem::take(&mut self.presented_locals),
                    &skeleton,
                    cut_halflife,
                );
                let _ = spring
                    .state
                    .try_seed_current_pose(&spring.last_output, None);
                spring
            } else {
                Spring::new((), locals.to_vec(), &skeleton, cut_halflife)
            };
            self.skeletal = Some(spring);
        }
        if let Some(spring) = &mut self.skeletal {
            spring.advance(locals, dt_secs, cut_halflife);
            if !keep_tracking && !spring.state.is_active() {
                self.presented_locals.clear();
                self.presented_locals.extend_from_slice(&spring.last_output);
                self.skeletal = None;
            }
        }
    }

    #[cfg(feature = "skeletal-3d")]
    pub(super) fn presented_locals(&self) -> Option<&[afterpose::Transform]> {
        if let Some(spring) = &self.skeletal {
            Some(spring.last_output.as_slice())
        } else if !self.presented_locals.is_empty() {
            Some(self.presented_locals.as_slice())
        } else {
            None
        }
    }
}

/// Runs `afterpose` single-cut spring inertialization on bound ECS `Transform` fields in `pose`.
/// When neither `keep_tracking` nor `cut_halflife` nor an active transition is present, this
/// is a zero-cost no-op that leaves property poses bit-identical.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_property_spring(
    property: &mut Option<PropertySpring>,
    world: &World,
    pose: &mut Pose,
    fields: BindingFields<'_>,
    scratch: &mut PropertyScratch,
    snapshot: &Snapshot,
    dt_secs: f32,
    keep_tracking: bool,
    cut_halflife: Option<f32>,
) -> bool {
    if !keep_tracking && cut_halflife.is_none() && property.is_none() {
        return false;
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
        *property = None;
        return false;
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

    let need_rebuild = property.as_ref().is_none_or(|prop| {
        !prop
            .entities
            .iter()
            .eq(ordered.iter().map(|(entity, _)| entity))
    });
    let mut advance_velocities: Option<Vec<afterpose::JointVelocity>> = None;
    if need_rebuild {
        let Some(skeleton) = flat_skeleton(ordered.len()) else {
            return false;
        };
        let dt = if dt_secs.is_finite() {
            dt_secs.max(0.0)
        } else {
            0.0
        };
        let mut flushed_dt = 0.0_f32;
        let mut continuing_analytic_vels: Option<Vec<afterpose::JointVelocity>> = None;
        if let Some(old) = property.as_mut()
            && old.state.is_active()
            && (old.has_skipped || old.unfastforwarded_dt > 0.0)
        {
            if cut_halflife.is_none() {
                let pending_flush_dt =
                    (old.unfastforwarded_dt + old.fast_forwarded_dt).min(f32::MAX);
                let total_dt = (pending_flush_dt + dt).min(f32::MAX);
                if pending_flush_dt > 0.0 && total_dt > 0.0 {
                    let alpha = (f64::from(pending_flush_dt) / f64::from(total_dt)).clamp(0.0, 1.0);
                    let mut dst_by_entity = EntityHashMap::default();
                    dst_by_entity.reserve(ordered.len());
                    for (new_idx, &(entity, _)) in ordered.iter().enumerate() {
                        dst_by_entity.insert(entity, new_idx);
                    }
                    let mut old_vels =
                        vec![afterpose::JointVelocity::default(); old.entities.len()];
                    let mut new_vels = vec![afterpose::JointVelocity::default(); ordered.len()];
                    let mut any_continuing = false;
                    for (old_idx, &entity) in old.entities.iter().enumerate() {
                        if let Some(&new_idx) = dst_by_entity.get(&entity) {
                            let prior_in = old.last_input[old_idx];
                            let dst = dst_locals[new_idx];
                            let vel = compute_velocity(prior_in, dst, total_dt);
                            old_vels[old_idx] = vel;
                            new_vels[new_idx] = vel;
                            old.last_input[old_idx] = lerp_transform(prior_in, dst, alpha);
                            any_continuing = true;
                        }
                    }
                    flushed_dt = old.flush_skipped(any_continuing.then_some(old_vels.as_slice()));
                    if any_continuing {
                        continuing_analytic_vels = Some(new_vels);
                    }
                } else {
                    flushed_dt = old.flush_skipped(None);
                }
            } else {
                flushed_dt = old.flush_skipped(None);
            }
        }
        let old_was_active = property.as_ref().is_some_and(|p| p.state.is_active());
        let old_halflife = property.as_ref().map(|p| p.config.default_halflife);
        let old_unfastforwarded = property.as_ref().map_or(0.0, |p| p.unfastforwarded_dt);
        let previous: EntityHashMap<_> = property
            .iter()
            .flat_map(|p| {
                p.entities.iter().copied().enumerate().map(|(i, entity)| {
                    (
                        entity,
                        (p.last_output[i], p.last_velocities[i], p.last_input[i]),
                    )
                })
            })
            .collect();
        let mut seed_locals = Vec::with_capacity(ordered.len());
        let mut seed_vels = Vec::with_capacity(ordered.len());
        let mut continuing_inputs = Vec::with_capacity(ordered.len());
        let mut has_seed = false;
        for &(entity, ref slots) in ordered.iter() {
            let live = world.get::<Transform>(entity).copied().unwrap_or_default();
            let mut tr = nara_transform_to_afterpose(live);
            let mut vel = afterpose::JointVelocity::default();
            let mut prior_input = None;
            if let Some(&(prior_out, prior_vel, prior_in)) = previous.get(&entity) {
                tr = prior_out;
                vel = prior_vel;
                prior_input = Some(prior_in);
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
            continuing_inputs.push(prior_input);
        }
        let entities = ordered.iter().map(|(entity, _)| *entity).collect();
        let mut spring = Spring::new(
            entities,
            seed_locals,
            &skeleton,
            cut_halflife.or(old_halflife),
        );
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
        if !old_was_active && cut_halflife.is_none() {
            if let Some(mut vels) = continuing_analytic_vels.take() {
                for (i, prior_in) in continuing_inputs.iter().enumerate() {
                    if prior_in.is_none() {
                        vels[i] = compute_velocity(spring.last_output[i], dst_locals[i], dt);
                    }
                }
                advance_velocities = Some(vels);
            } else {
                spring.unfastforwarded_dt = (old_unfastforwarded + flushed_dt).min(f32::MAX);
            }
        }
        if has_seed {
            let mut relative = spring.last_output.clone();
            for seed in &mut relative {
                seed.translation = Vec3::ZERO;
            }
            let _ = spring
                .state
                .try_seed_current_pose(&relative, Some(&seed_vels));
        }
        // Preserve active spring decay for continuing entities when the entity set changes
        // without an explicit cut so decaying bones never snap to `dst_locals`.
        if old_was_active && cut_halflife.is_none() && continuing_inputs.iter().any(Option::is_some)
        {
            let mut prior_inputs_rel = Vec::with_capacity(ordered.len());
            let mut mask = Vec::with_capacity(ordered.len());
            for (i, prior_in) in continuing_inputs.into_iter().enumerate() {
                if let Some(input) = prior_in {
                    prior_inputs_rel.push(input);
                    mask.push(1.0);
                } else {
                    prior_inputs_rel.push(dst_locals[i]);
                    mask.push(0.0);
                }
            }
            subtract_origins(&mut prior_inputs_rel, &spring.origins);
            spring.state.trigger_transition(
                &spring.config,
                &prior_inputs_rel,
                continuing_analytic_vels.as_deref(),
                Some(&mask),
            );
            advance_velocities = continuing_analytic_vels;
        }
        drop(previous);
        *property = Some(spring);
    }
    if let Some(prop) = property.as_mut() {
        if prop.advance_with_velocities(
            dst_locals,
            advance_velocities.as_deref(),
            dt_secs,
            cut_halflife,
        ) {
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
        let active = prop.state.is_active();
        if !keep_tracking && !active {
            *property = None;
            return false;
        }
        return active;
    }
    false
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
