use std::collections::BTreeMap;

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
    property: Option<PropertyInertializer>,
    #[cfg(feature = "skeletal-3d")]
    skeletal: Option<SkeletalInertializer>,
}

#[derive(Clone, Debug, PartialEq)]
struct PropertyInertializer {
    /// Deterministic target order keyed by each entity's first binding slot.
    entities: Vec<Entity>,
    config: InertializerConfig,
    state: InertializerState,
    cut_generation: u64,
    has_skipped: bool,
    unfastforwarded_dt: f32,
    last_output: Vec<afterpose::Transform>,
}

#[cfg(feature = "skeletal-3d")]
#[derive(Clone, Debug, PartialEq)]
struct SkeletalInertializer {
    bone_count: usize,
    config: InertializerConfig,
    state: InertializerState,
    cut_generation: u64,
    has_skipped: bool,
    unfastforwarded_dt: f32,
    last_output: Vec<afterpose::Transform>,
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
fn encode_afterpose_transform(t: afterpose::Transform, out: &mut nara_app::FixedBytes<'_>) {
    for x in t
        .translation
        .to_array()
        .into_iter()
        .chain(t.rotation.to_array())
        .chain(t.scale.to_array())
    {
        out.f32(x);
    }
}

#[inline]
fn nara_transform_to_afterpose(t: Transform) -> afterpose::Transform {
    afterpose::Transform::new(t.translation, t.orientation(), t.scale)
}

impl GraphInertializer {
    pub(super) const fn new() -> Self {
        Self {
            property: None,
            #[cfg(feature = "skeletal-3d")]
            skeletal: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.property = None;
        #[cfg(feature = "skeletal-3d")]
        {
            self.skeletal = None;
        }
    }

    #[cfg(feature = "skeletal-3d")]
    pub(super) fn clear_skeletal(&mut self) {
        self.skeletal = None;
    }

    #[must_use]
    pub(super) fn is_active(&self) -> bool {
        let prop = self
            .property
            .as_ref()
            .is_some_and(|item| item.state.is_active());
        #[cfg(feature = "skeletal-3d")]
        let skel = self
            .skeletal
            .as_ref()
            .is_some_and(|item| item.state.is_active());
        #[cfg(not(feature = "skeletal-3d"))]
        let skel = false;
        prop || skel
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
            if prop.state.is_active()
                && prop
                    .state
                    .fast_forward_spring_ticks(&prop.config, 1, dt_secs)
                    .is_ok()
            {
                prop.has_skipped = true;
            } else {
                prop.unfastforwarded_dt = (prop.unfastforwarded_dt + dt_secs).min(f32::MAX);
            }
        }
        #[cfg(feature = "skeletal-3d")]
        if let Some(skel) = &mut self.skeletal {
            if skel.state.is_active()
                && skel
                    .state
                    .fast_forward_spring_ticks(&skel.config, 1, dt_secs)
                    .is_ok()
            {
                skel.has_skipped = true;
            } else {
                skel.unfastforwarded_dt = (skel.unfastforwarded_dt + dt_secs).min(f32::MAX);
            }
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
            .is_none_or(|state| state.bone_count != bone_count);
        if rebuild {
            let Some(skeleton) = flat_skeleton(bone_count) else {
                return;
            };
            let config = InertializerConfig {
                mode: TransitionMode::Spring,
                default_halflife: cut_halflife.unwrap_or(0.1).max(1e-4),
                inertialize_scale: true,
                ..InertializerConfig::default()
            };
            let state = InertializerState::new(&skeleton, TransitionMode::Spring);
            self.skeletal = Some(SkeletalInertializer {
                bone_count,
                config,
                state,
                cut_generation: 0,
                has_skipped: false,
                unfastforwarded_dt: 0.0,
                last_output: locals.to_vec(),
            });
        }
        let skel = self.skeletal.as_mut().expect("skeletal inertializer");
        let dt = if dt_secs.is_finite() && dt_secs >= 0.0 {
            dt_secs
        } else {
            0.0
        };
        if let Some(halflife) = cut_halflife {
            if skel.has_skipped {
                let mut held = skel.last_output.clone();
                skel.state
                    .update_locals(&skel.config, &mut held, None, skel.unfastforwarded_dt);
                skel.last_output = held;
                skel.has_skipped = false;
                skel.unfastforwarded_dt = 0.0;
            }
            skel.config.default_halflife = halflife.max(1e-4);
            skel.config.inertialize_scale = true;
            skel.state
                .trigger_transition(&skel.config, locals, None, None);
            skel.cut_generation = skel.cut_generation.wrapping_add(1);
            skel.unfastforwarded_dt = 0.0;
        }
        let step_dt = (dt + skel.unfastforwarded_dt).min(f32::MAX);
        skel.has_skipped = false;
        skel.unfastforwarded_dt = 0.0;
        skel.state
            .update_locals(&skel.config, locals, None, step_dt);
        skel.last_output.clear();
        skel.last_output.extend_from_slice(locals);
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
        snapshot: &Snapshot,
        dt_secs: f32,
        keep_tracking: bool,
        cut_halflife: Option<f32>,
    ) {
        let already_active = self
            .property
            .as_ref()
            .is_some_and(|item| item.state.is_active());
        if !keep_tracking && cut_halflife.is_none() && !already_active && self.property.is_none() {
            return;
        }

        // Collect all bound Transform targets with whole translation/rotation/scale channels.
        struct TargetSlots {
            first_binding: usize,
            translation: Option<usize>,
            rotation: Option<usize>,
            scale: Option<usize>,
        }
        let mut by_entity: BTreeMap<Entity, TargetSlots> = BTreeMap::new();
        for (&binding_idx, sample) in &pose.fields {
            if sample.restore_native {
                continue;
            }
            let field = fields.field(binding_idx);
            if field.component.as_str() != Transform::COMPONENT_ID
                || field.path.segments().len() != 1
            {
                continue;
            }
            let Some(name) = field.path.top_level_field() else {
                continue;
            };
            let entry = by_entity.entry(field.target).or_insert(TargetSlots {
                first_binding: binding_idx,
                translation: None,
                rotation: None,
                scale: None,
            });
            entry.first_binding = entry.first_binding.min(binding_idx);
            match (name, &sample.value) {
                ("translation", KeyframeValue::Vec3(_)) => entry.translation = Some(binding_idx),
                ("rotation", KeyframeValue::Quat(_)) => entry.rotation = Some(binding_idx),
                ("scale", KeyframeValue::Vec3(_)) => entry.scale = Some(binding_idx),
                _ => {}
            }
        }
        let mut ordered: Vec<(Entity, TargetSlots)> = by_entity
            .into_iter()
            .filter(|(_, slots)| {
                slots.translation.is_some() || slots.rotation.is_some() || slots.scale.is_some()
            })
            .collect();
        if ordered.is_empty() {
            return;
        }
        ordered.sort_unstable_by_key(|(_, slots)| slots.first_binding);
        let entities: Vec<Entity> = ordered.iter().map(|(entity, _)| *entity).collect();

        let mut dst_locals = Vec::with_capacity(ordered.len());
        for &(entity, ref slots) in &ordered {
            let live = world.get::<Transform>(entity).copied().unwrap_or_default();
            let translation = slots
                .translation
                .and_then(|idx| match pose.fields.get(&idx)?.value {
                    KeyframeValue::Vec3(v) => Some(v),
                    _ => None,
                })
                .unwrap_or(live.translation);
            let rotation = slots
                .rotation
                .and_then(|idx| match pose.fields.get(&idx)?.value {
                    KeyframeValue::Quat(q) => Some(q),
                    _ => None,
                })
                .unwrap_or_else(|| live.orientation());
            let scale = slots
                .scale
                .and_then(|idx| match pose.fields.get(&idx)?.value {
                    KeyframeValue::Vec3(v) => Some(v),
                    _ => None,
                })
                .unwrap_or(live.scale);
            let rotation = if rotation.is_finite() && rotation.length_squared() > 1e-12 {
                rotation.normalize()
            } else {
                Quat::IDENTITY
            };
            dst_locals.push(afterpose::Transform::new(translation, rotation, scale));
        }

        let need_rebuild = self
            .property
            .as_ref()
            .is_none_or(|prop| prop.entities != entities);
        if need_rebuild {
            let Some(skeleton) = flat_skeleton(entities.len()) else {
                return;
            };
            let config = InertializerConfig {
                mode: TransitionMode::Spring,
                default_halflife: cut_halflife.unwrap_or(0.1).max(1e-4),
                inertialize_scale: true,
                ..InertializerConfig::default()
            };
            let mut state = InertializerState::new(&skeleton, TransitionMode::Spring);
            let prev_index: nara_ecs::bevy_ecs::entity::EntityHashMap<usize> = self
                .property
                .as_ref()
                .map(|prev| {
                    prev.entities
                        .iter()
                        .enumerate()
                        .map(|(idx, &entity)| (entity, idx))
                        .collect()
                })
                .unwrap_or_default();
            let mut seed_locals = Vec::with_capacity(ordered.len());
            let mut seed_vels = Vec::with_capacity(ordered.len());
            let mut has_seed = false;
            for &(entity, ref slots) in &ordered {
                let live = world.get::<Transform>(entity).copied().unwrap_or_default();
                let mut tr = nara_transform_to_afterpose(live);
                let mut vel = afterpose::JointVelocity::default();
                if let Some(prev) = &self.property
                    && let Some(&pos) = prev_index.get(&entity)
                    && let Some(&prev_tr) = prev.last_output.get(pos)
                {
                    tr = prev_tr;
                    has_seed = true;
                } else {
                    if let Some(idx) = slots.translation
                        && let Some((KeyframeValue::Vec3(v), sv)) = snapshot.field(idx)
                    {
                        tr.translation = *v;
                        vel.linear = Vec3::new(sv[0] as f32, sv[1] as f32, sv[2] as f32);
                        has_seed = true;
                    }
                    if let Some(idx) = slots.rotation
                        && let Some((KeyframeValue::Quat(q), sv)) = snapshot.field(idx)
                    {
                        if q.is_finite() && q.length_squared() > 1e-12 {
                            tr.rotation = q.normalize();
                        }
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
            if has_seed {
                let _ = state.try_seed_current_pose(&seed_locals, Some(&seed_vels));
            }
            self.property = Some(PropertyInertializer {
                entities,
                config,
                state,
                cut_generation: 0,
                has_skipped: false,
                unfastforwarded_dt: 0.0,
                last_output: seed_locals,
            });
        }

        let prop = self.property.as_mut().expect("property inertializer");
        let was_active = prop.state.is_active();
        let dt = if dt_secs.is_finite() && dt_secs >= 0.0 {
            dt_secs
        } else {
            0.0
        };
        if let Some(halflife) = cut_halflife {
            if prop.has_skipped {
                let mut held = prop.last_output.clone();
                prop.state
                    .update_locals(&prop.config, &mut held, None, prop.unfastforwarded_dt);
                prop.last_output = held;
                prop.has_skipped = false;
                prop.unfastforwarded_dt = 0.0;
            }
            prop.config.default_halflife = halflife.max(1e-4);
            prop.config.inertialize_scale = true;
            prop.state
                .trigger_transition(&prop.config, &dst_locals, None, None);
            prop.cut_generation = prop.cut_generation.wrapping_add(1);
            prop.unfastforwarded_dt = 0.0;
        }
        let step_dt = (dt + prop.unfastforwarded_dt).min(f32::MAX);
        prop.has_skipped = false;
        prop.unfastforwarded_dt = 0.0;
        prop.state
            .update_locals(&prop.config, &mut dst_locals, None, step_dt);
        prop.last_output.clone_from(&dst_locals);

        if was_active || cut_halflife.is_some() || prop.state.is_active() {
            for ((_, slots), output) in ordered.iter().zip(&dst_locals) {
                if let Some(idx) = slots.translation
                    && let Some(sample) = pose.fields.get_mut(&idx)
                {
                    sample.value = KeyframeValue::Vec3(output.translation);
                }
                if let Some(idx) = slots.rotation
                    && let Some(sample) = pose.fields.get_mut(&idx)
                {
                    sample.value = KeyframeValue::Quat(output.rotation);
                }
                if let Some(idx) = slots.scale
                    && let Some(sample) = pose.fields.get_mut(&idx)
                {
                    sample.value = KeyframeValue::Vec3(output.scale);
                }
            }
        }
    }

    pub(super) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        out.option(self.property.as_ref(), |out, prop| {
            out.len_prefix(prop.entities.len());
            for &entity in &prop.entities {
                out.entity(entity);
            }
            out.flag(prop.state.is_active());
            out.f32(prop.config.default_halflife);
            out.flag(prop.config.inertialize_scale);
            out.u64(prop.cut_generation);
            out.flag(prop.has_skipped);
            out.f32(prop.unfastforwarded_dt);
            out.text(&canonical_state_debug(&prop.state));
            out.len_prefix(prop.last_output.len());
            for &tr in &prop.last_output {
                encode_afterpose_transform(tr, out);
            }
        });
        #[cfg(feature = "skeletal-3d")]
        out.option(self.skeletal.as_ref(), |out, skel| {
            out.len_prefix(skel.bone_count);
            out.flag(skel.state.is_active());
            out.f32(skel.config.default_halflife);
            out.flag(skel.config.inertialize_scale);
            out.u64(skel.cut_generation);
            out.flag(skel.has_skipped);
            out.f32(skel.unfastforwarded_dt);
            out.text(&canonical_state_debug(&skel.state));
            out.len_prefix(skel.last_output.len());
            for &tr in &skel.last_output {
                encode_afterpose_transform(tr, out);
            }
        });
    }
}

/// Canonicalizes `InertializerState`'s full `Debug` representation (capturing clocks, skipped
/// ticks, previous samples, velocities, spring displacements/derivatives, and halflives) while
/// normalizing signed `-0.0` tokens to `0.0` so `PartialEq`-equal states share identical digests.
fn canonical_state_debug(state: &InertializerState) -> String {
    let raw = format!("{state:?}");
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"-0.0") {
            let prev_is_num =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'.');
            let next_is_digit = bytes
                .get(i + 4)
                .is_some_and(|b| b.is_ascii_digit() || *b == b'e' || *b == b'E');
            if !prev_is_num && !next_is_digit {
                out.push_str("0.0");
                i += 4;
                continue;
            }
        }
        let ch = raw[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
