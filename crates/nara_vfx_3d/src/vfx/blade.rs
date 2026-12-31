use super::*;
use std::collections::VecDeque;
#[derive(Debug, Clone, Component)]
#[component(on_remove = clear_history)]
#[require(BladeHistory)]
#[component(on_discard = crate::authored::release::<nara_scene::components::BladeTrail3dSource,crate::authored::BladeSockets>)]
pub struct BladeTrail3d {
    pub root_socket: Option<Entity>,
    pub tip_socket: Option<Entity>,
    pub lifetime: f32,
    pub min_distance: f32,
    pub max_angle_radians: f32,
    pub teleport_distance: f32,
    pub max_points: usize,
    pub color: Color,
    pub emitting: bool,
    pub soft_depth: f32,
    pub blend: VfxBlendMode,
    pub lit: bool,
    pub texture: Option<AssetSlot<ImageAsset>>,
}
impl Default for BladeTrail3d {
    fn default() -> Self {
        Self {
            root_socket: None,
            tip_socket: None,
            lifetime: 0.25,
            min_distance: 0.01,
            max_angle_radians: 0.25,
            teleport_distance: 10.,
            max_points: 64,
            color: Color::WHITE,
            emitting: true,
            soft_depth: 0.,
            blend: Default::default(),
            lit: false,
            texture: None,
        }
    }
}
#[derive(Clone, Copy)]
#[cfg_attr(not(any(feature = "wgpu", test)), allow(dead_code))]
pub(super) struct Sample {
    pub center: Vec3,
    pub axis: Vec3,
    pub age: f32,
    pub cut: bool,
}
#[derive(Component, Default)]
pub(super) struct BladeHistory {
    pub points: VecDeque<Sample>,
    binding: Option<(Entity, Entity)>,
}
fn clear_history(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    ctx: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    if let Some(mut history) = world.get_mut::<BladeHistory>(ctx.entity) {
        *history = BladeHistory::default();
    }
}
impl BladeHistory {
    fn record(&mut self, blade: &BladeTrail3d, pose: Option<(Vec3, Vec3)>, dt: f32) {
        if !dt.is_finite() || dt < 0. {
            return;
        }
        if dt == 0. {
            self.binding = None;
            return;
        }
        let limit = blade.max_points.min(MAX_POINTS_PER_TRAIL);
        for p in &mut self.points {
            p.age += dt;
        }
        self.points.retain(|p| p.age < nonnegative(blade.lifetime));
        while self.points.len() > limit {
            self.points.pop_front();
        }
        let binding = blade.root_socket.zip(blade.tip_socket);
        let previous = self.binding.take();
        let Some((root, tip)) =
            pose.filter(|_| blade.emitting && limit > 1 && nonnegative(blade.lifetime) > 0.)
        else {
            return;
        };
        let center = (root + tip) * 0.5;
        let axis = (tip - root) * 0.5;
        if !center.is_finite()
            || !axis.length_squared().is_finite()
            || axis.length_squared() < 1e-12
        {
            return;
        }
        self.binding = binding;
        let mut cut = true;
        if let Some(last) = self
            .points
            .back()
            .copied()
            .filter(|_| previous.is_some() && binding == previous)
        {
            let distance = root
                .distance(last.center - last.axis)
                .max(tip.distance(last.center + last.axis));
            if distance.is_finite()
                && (nonnegative(blade.teleport_distance) == 0.
                    || distance <= blade.teleport_distance)
            {
                let rotation =
                    nara_core::Quat::from_rotation_arc(last.axis.normalize(), axis.normalize());
                let angle = rotation.angle_between(nara_core::Quat::IDENTITY);
                let step = nonnegative(blade.max_angle_radians).max(0.001);
                if distance <= 1e-6 || (distance < nonnegative(blade.min_distance) && angle < step)
                {
                    return;
                }
                let count = ((angle / step).ceil() as usize).clamp(1, limit);
                for i in 1..count {
                    let t = i as f32 / count as f32;
                    let dir = nara_core::Quat::IDENTITY.slerp(rotation, t) * last.axis.normalize();
                    self.points.push_back(Sample {
                        center: last.center.lerp(center, t),
                        axis: dir * (last.axis.length() * (1. - t) + axis.length() * t),
                        age: last.age * (1. - t),
                        cut: false,
                    });
                }
                cut = false;
            }
        }
        self.points.push_back(Sample {
            center,
            axis,
            age: 0.,
            cut,
        });
        while self.points.len() > limit {
            self.points.pop_front();
        }
    }
}
pub(super) fn record_blade_trails(
    time: Res<VirtualTime>,
    presentation: Option<Res<nara_render_data::CameraPresentationPoses>>,
    poses: Query<&GlobalTransform>,
    mut trails: Query<(&BladeTrail3d, &mut BladeHistory)>,
) {
    let resolve = |e| {
        let p = poses.get(e).ok()?;
        Some(Vec3::from(
            presentation
                .as_deref()
                .map_or_else(|| p.affine(), |v| v.resolve(e, p))
                .translation,
        ))
    };
    for (blade, mut history) in &mut trails {
        let pair = blade
            .root_socket
            .and_then(resolve)
            .zip(blade.tip_socket.and_then(resolve));
        history.record(blade, pair, time.delta_seconds());
    }
}

#[test]
fn invalid_time_is_not_a_pause_and_nan_teleport_disables_the_limit() {
    let blade = BladeTrail3d {
        root_socket: Some(Entity::PLACEHOLDER),
        tip_socket: Some(Entity::PLACEHOLDER),
        teleport_distance: f32::NAN,
        ..Default::default()
    };
    let mut history = BladeHistory::default();
    history.record(&blade, Some((Vec3::ZERO, Vec3::X)), 0.01);
    for dt in [-1., f32::INFINITY, f32::NAN] {
        history.record(&blade, None, dt);
    }
    history.record(&blade, Some((Vec3::Y, Vec3::X + Vec3::Y)), 0.01);
    assert_eq!(history.points.len(), 2);
    assert!(!history.points[1].cut);
    assert_eq!(history.points[0].age, 0.01);
}
