use std::collections::HashSet;

use nara_ecs::{ChildOf, Disabled, Entity, World};
use nara_scene_data::{
    SpatialDiscontinuity,
    spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, GlobalRenderOrder2d, GlobalTransform,
        OriginExempt, RenderOrder2d, SpatialAffineOverride, StaticTransform, Transform,
        WorldOriginOffset3d, is_origin_exempt,
    },
};

use super::{
    CanonicalDigest, RollbackLocal, RollbackWorldRunner,
    digest::{entity_order, push_rotation},
    scope::{EntityScope, entities_with},
};
use crate::NetError;

impl super::topology::FixedInput for Transform {
    type Value = ([f32; 3], [f32; 4], [f32; 3]);
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok((
            self.translation.to_array(),
            self.rotation.to_array(),
            self.scale.to_array(),
        ))
    }
    fn install(&mut self, (position, rotation, scale): Self::Value) -> Result<(), NetError> {
        self.translation = position.into();
        self.rotation = nara_core::Quat::from_array(rotation);
        self.scale = scale.into();
        Ok(())
    }
}

impl super::topology::FixedInput for GlobalTransform {
    type Value = [f32; 12];
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok(self.affine().to_cols_array())
    }
    fn install(&mut self, values: Self::Value) -> Result<(), NetError> {
        *self = Self::from_affine(nara_core::Affine3A::from_cols_array(&values));
        Ok(())
    }
}

// SpatialPlugin installs this fixed hook even in a world without timed entities.
impl super::topology::FixedInput for nara_scene_data::DespawnAfter {
    type Value = (
        std::time::Duration,
        std::time::Duration,
        bool,
        bool,
        bool,
        u32,
    );

    fn value(&self) -> Result<Self::Value, NetError> {
        let timer = self.timer();
        Ok((
            timer.duration(),
            timer.elapsed(),
            timer.mode() == nara_core::TimerMode::Repeating,
            timer.paused(),
            timer.finished(),
            timer.times_finished_this_tick(),
        ))
    }

    fn install(&mut self, values: Self::Value) -> Result<(), NetError> {
        use nara_core::{Timer, TimerMode};
        let invalid = || NetError::PortableCheckpoint("invalid fixed despawn timer".into());
        let (duration, elapsed, repeating, paused, finished, completions) = values;
        let mode = if repeating {
            TimerMode::Repeating
        } else {
            TimerMode::Once
        };
        let mut timer = Timer::new(duration, mode);
        if completions != 0 {
            let mut delta = duration.checked_mul(completions).ok_or_else(invalid)?;
            if repeating {
                delta = delta.checked_add(elapsed).ok_or_else(invalid)?;
            }
            timer.tick(delta);
        } else if !elapsed.is_zero() || finished {
            timer.set_elapsed(elapsed);
        }
        if paused {
            timer.pause();
        }
        *self.timer_mut() = timer;
        if self.value()? != values {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn register(runner: &mut RollbackWorldRunner) {
    // Spatial registration runs first, before any host or physics sections.
    super::topology::register_input::<nara_scene_data::DespawnAfter>(runner)
        .expect("the built-in despawn key is valid and the registry is still empty");
    runner.cover_plugin(nara_scene_data::spatial::SPATIAL_PLUGIN_ID);
    runner.register_scoped_capture::<nara_scene_data::EntityIdentity>(PartialEq::eq);
    runner.register_component_capture::<FloatingOrigin3d>(PartialEq::eq);
    runner.register_resource_capture::<FloatingOriginSettings3d>();
    runner.register_scoped_capture::<Transform>(PartialEq::eq);
    runner.register_scoped_capture::<GlobalTransform>(PartialEq::eq);
    runner.register_scoped_capture::<RenderOrder2d>(PartialEq::eq);
    runner.register_scoped_capture::<GlobalRenderOrder2d>(PartialEq::eq);
    runner.register_scoped_capture::<OriginExempt>(PartialEq::eq);
    runner.register_scoped_capture::<SpatialAffineOverride>(PartialEq::eq);
    runner.register_scoped_capture::<SpatialDiscontinuity>(PartialEq::eq);
    runner.register_scoped_capture::<StaticTransform>(PartialEq::eq);
    runner.register_scoped_capture::<ChildOf>(|left, right| left.parent() == right.parent());
    runner.register_scoped_capture::<Disabled>(|_, _| true);
}

pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
    super::scope::reject_local_components(
        world,
        &[world.component_id::<FloatingOrigin3d>()],
        "RollbackLocal entities cannot be FloatingOrigin3d anchors",
    )
}

pub(super) fn restore_host_origin(
    world: &mut World,
    saved_entities: &HashSet<Entity>,
    current: Option<WorldOriginOffset3d>,
    saved: Option<WorldOriginOffset3d>,
) {
    let current = current.unwrap_or_default().accumulated_offset;
    let saved = saved.unwrap_or_default().accumulated_offset;
    if current == saved {
        return;
    }
    let translate = |position: nara_core::Vec3| {
        let mut position = position.as_dvec3().to_array();
        for (axis, value) in position.iter_mut().enumerate() {
            *value += current[axis] - saved[axis];
        }
        nara_core::Vec3::from_array(position.map(|value| value as f32))
    };
    let mut visited = HashSet::new();
    let roots: Vec<_> = entities_with::<Transform>(world)
        .chain(
            entities_with::<GlobalTransform>(world)
                .filter(|&entity| world.get::<Transform>(entity).is_none()),
        )
        .filter(|entity| {
            (!saved_entities.contains(entity) || world.get::<RollbackLocal>(*entity).is_some())
                && !is_origin_exempt(world, *entity)
                && is_spatial_root(world, *entity, &mut visited)
        })
        .collect();
    for entity in roots {
        if let Some(mut transform) = world.get_mut::<Transform>(entity) {
            transform.translation = translate(transform.translation);
        }
        if let Some(mut exact) = world.get_mut::<SpatialAffineOverride>(entity) {
            for axis in 0..3 {
                exact.0.translation[axis] += current[axis] - saved[axis];
            }
        }
        if let Some(mut global) = world.get_mut::<GlobalTransform>(entity) {
            let mut affine = global.affine();
            affine.translation = translate(global.translation()).into();
            *global = GlobalTransform::from_affine(affine);
        }
    }
}

fn is_spatial_root(world: &World, entity: Entity, visited: &mut HashSet<Entity>) -> bool {
    visited.clear();
    let mut cursor = entity;
    while let Some(edge) = world.get::<ChildOf>(cursor) {
        cursor = edge.parent();
        if world.get::<Transform>(cursor).is_some() || !visited.insert(cursor) {
            return false;
        }
    }
    true
}

pub(super) fn write_digest(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
) -> Result<(), NetError> {
    let rows: Vec<_> = scope
        .entities()
        .iter()
        .copied()
        .filter(|&entity| {
            world.get::<Transform>(entity).is_some()
                || world.get::<SpatialAffineOverride>(entity).is_some()
                || world.get::<GlobalTransform>(entity).is_some()
                || world.get::<RenderOrder2d>(entity).is_some()
                || world.get::<GlobalRenderOrder2d>(entity).is_some()
                || world.get::<OriginExempt>(entity).is_some()
                || world.get::<StaticTransform>(entity).is_some()
                || world.get::<SpatialDiscontinuity>(entity).is_some()
        })
        .collect();
    if !rows.is_empty() {
        digest.push_str("spatial");
        digest.push_u64(rows.len() as u64);
        for entity in rows {
            scope.push_entity(digest, entity_order(world, entity));
            let local = world.get::<Transform>(entity);
            digest.push_bool(local.is_some());
            if let Some(local) = local {
                digest.push_vec3(local.translation)?;
                push_rotation(digest, local.rotation)?;
                digest.push_vec3(local.scale)?;
            }
            let exact = world.get::<SpatialAffineOverride>(entity);
            digest.push_bool(exact.is_some());
            if let Some(exact) = exact {
                for value in exact.0.to_cols_array() {
                    digest.push_f64(value)?;
                }
            }
            let global = world.get::<GlobalTransform>(entity);
            digest.push_bool(global.is_some());
            if let Some(global) = global {
                for value in global.affine().to_cols_array() {
                    digest.push_f32(value)?;
                }
            }
            let local_order = world.get::<RenderOrder2d>(entity);
            digest.push_bool(local_order.is_some());
            if let Some(order) = local_order {
                write_order(
                    digest,
                    order.layer,
                    order.sub_order,
                    order.y_sort_offset,
                    order.sort_group,
                )?;
            }
            let global_order = world.get::<GlobalRenderOrder2d>(entity);
            digest.push_bool(global_order.is_some());
            if let Some(order) = global_order {
                write_order(
                    digest,
                    order.layer,
                    order.sub_order,
                    order.y_sort_offset,
                    order.sort_group,
                )?;
            }
            digest.push_bool(world.get::<OriginExempt>(entity).is_some());
            digest.push_bool(world.get::<StaticTransform>(entity).is_some());
            digest.push_u64(
                world
                    .get::<SpatialDiscontinuity>(entity)
                    .map_or(0, SpatialDiscontinuity::generation),
            );
        }
    }
    let origin = world.get_resource::<WorldOriginOffset3d>();
    let settings = world.get_resource::<FloatingOriginSettings3d>();
    let anchors: Vec<_> = scope.rows::<FloatingOrigin3d>(world).collect();
    if origin.is_none() && settings.is_none() && anchors.is_empty() {
        return Ok(());
    }
    digest.push_str("floating-origin-3d");
    digest.push_bool(origin.is_some());
    if let Some(origin) = origin {
        digest.push_u64(origin.generation);
        digest.push_vec3(origin.last_delta)?;
        for value in origin.accumulated_offset {
            digest.push_f64(value)?;
        }
    }
    digest.push_bool(settings.is_some());
    if let Some(settings) = settings {
        digest.push_f32(settings.rebase_threshold)?;
        digest.push_f32(settings.grid_snap)?;
        digest.push_bool(settings.enabled);
        for axis in settings.axis_mask {
            digest.push_bool(axis);
        }
    }
    digest.push_u64(anchors.len() as u64);
    for (entity, _) in anchors {
        scope.push_entity(digest, entity_order(world, entity));
    }
    Ok(())
}

fn write_order(
    digest: &mut CanonicalDigest,
    layer: i32,
    sub_order: f32,
    y_sort_offset: Option<f32>,
    sort_group: Option<i32>,
) -> Result<(), NetError> {
    digest.push_i32(layer);
    digest.push_f32(sub_order)?;
    digest.push_bool(y_sort_offset.is_some());
    if let Some(value) = y_sort_offset {
        digest.push_f32(value)?;
    }
    digest.push_bool(sort_group.is_some());
    if let Some(value) = sort_group {
        digest.push_i32(value);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_scene_data::spatial::propagate_dirty_entities;

    #[test]
    fn spatial_digest_encodes_exact_affine_presence_precision_and_signed_zero() {
        let mut world = World::new();
        let entity = world
            .spawn(Transform::from_xyz(16_777_216.0, 0.0, 0.0))
            .id();
        let scope = EntityScope::collect(&world, vec![entity]).unwrap();
        let digest = |world: &World| {
            let mut digest = CanonicalDigest::new("nara.net.rollback.v1");
            write_digest(world, &scope, &mut digest)?;
            Ok::<_, NetError>(digest.finish())
        };
        propagate_dirty_entities(&mut world, &[entity]).unwrap();
        let published = *world.get::<GlobalTransform>(entity).unwrap();
        let absent = digest(&world).unwrap();
        let mut exact = published.affine().as_daffine3();
        world
            .entity_mut(entity)
            .insert(SpatialAffineOverride(exact));
        let initial = digest(&world).unwrap();
        assert_ne!(absent, initial);
        exact.translation.y = -0.0;
        exact.matrix3.x_axis.z = -0.0;
        world
            .entity_mut(entity)
            .insert(SpatialAffineOverride(exact));
        assert_eq!(digest(&world).unwrap(), initial);
        exact.translation.x += 0.25;
        world
            .entity_mut(entity)
            .insert(SpatialAffineOverride(exact));
        propagate_dirty_entities(&mut world, &[entity]).unwrap();
        assert_eq!(*world.get::<GlobalTransform>(entity).unwrap(), published);
        assert_ne!(digest(&world).unwrap(), initial);
        exact.translation.z = f64::INFINITY;
        world
            .entity_mut(entity)
            .insert(SpatialAffineOverride(exact));
        assert!(matches!(digest(&world), Err(NetError::Digest(_))));
    }
}
