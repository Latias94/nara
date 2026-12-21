use std::f32::consts::{PI, TAU};

use super::{CameraBrain2d, VirtualCamera2d};
use crate::{
    blend::{EntityOrigin, ShotIndex, ShotOrigin},
    effects::{CameraCut, CameraCutReader},
    projected_pose,
};
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, Query, Res, With};
use nara_render_2d::camera::{Camera2d, CameraShot2d};
use nara_scene::{
    Name, SceneMember, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, InheritedVisibility, SpatialRoots},
};

impl CameraBrain2d {
    pub(super) fn advance(
        &mut self,
        (shots, index): (&VirtualCameras2d<'_, '_>, &ShotIndex),
        (fallback, fallback_origin): (CameraShot2d, ShotOrigin),
        roots: &mut SpatialRoots,
        delta: f64,
        cuts: &[CameraCut<'_>],
        can_display: impl Fn(CameraShot2d) -> bool,
    ) -> CameraShot2d {
        let channel = self.channel;
        let sample = |entity| {
            let item = shots.get(entity).ok()?;
            (item.1.channel == channel).then_some(())?;
            Some((item, sample_shot(item, fallback, &can_display)?))
        };
        let state = &mut self.state.blend;
        let fixed_cuts = self.state.fixed_cuts.drain(..);
        for cut in cuts.iter().rev().chain(fixed_cuts.as_slice().iter().rev()) {
            if let Some(entity) = matching_shot(shots, index, channel, cut, |item| {
                sample_shot(item, fallback, &can_display).is_some()
            }) {
                state.queue_cut(entity, cut.duration());
                break;
            }
        }
        let live_shot = state.timeline_shot(sample);
        let (chosen, cut) = live_shot.map_or_else(
            || (index.channel(channel).find_map(sample), None),
            |(shot, seconds)| (Some(shot), seconds),
        );
        let (entity, shot) = chosen.map_or((None, fallback), |(item, shot)| (Some(item.0), shot));
        let default = (self.default_blend_duration, self.default_blend_easing);
        let (duration, easing) = chosen.map_or(default, |((_, settings, ..), _)| {
            settings
                .transition
                .resolve((settings.blend_duration, settings.blend_easing), default)
        });
        let retargeted = state.retarget(
            entity,
            fallback,
            cut.unwrap_or(duration),
            easing,
            cut.is_some(),
        );
        let origin = entity.map_or_else(
            || fallback_origin.clone(),
            |entity| ShotOrigin::new(entity, roots),
        );
        state.set_shot_origin(origin, fallback_origin);
        state.sample(if retargeted { 0.0 } else { delta }, shot, blend_shot)
    }
}

type Candidate<'a> = (
    Entity,
    &'a VirtualCamera2d,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
pub(super) type VirtualCameras2d<'w, 's> = Query<'w, 's, Candidate<'static>>;

fn sample_shot(
    (_, settings, global, visibility, ..): Candidate<'_>,
    fallback: CameraShot2d,
    can_display: &impl Fn(CameraShot2d) -> bool,
) -> Option<CameraShot2d> {
    if !settings.enabled || !visibility.get() {
        return None;
    }
    let valid = |value: &f32| value.is_finite() && *value > 0.0;
    let shot = CameraShot2d {
        pose: projected_pose(global)?,
        viewport_height: settings
            .viewport_height
            .filter(valid)
            .unwrap_or(fallback.viewport_height),
        zoom: settings.zoom.filter(valid).unwrap_or(fallback.zoom),
    };
    can_display(shot).then_some(shot)
}

pub(super) fn rebase_brains(
    mut brains: Query<(Entity, &mut CameraBrain2d)>,
    mut roots: SpatialRoots,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
) {
    for (entity, mut brain) in &mut brains {
        brain.state.blend.rebase_shots(
            EntityOrigin::new(entity, &mut roots),
            &poses,
            -event.delta,
            |mut shot, translate| {
                shot.pose.translation = translate(shot.pose.translation.extend(0.0)).truncate();
                shot
            },
        );
    }
}

pub(super) fn index_shots(shots: &VirtualCameras2d<'_, '_>, index: &mut ShotIndex) {
    index.rebuild(
        shots
            .iter()
            .filter(|&(_, settings, _, visibility, ..)| settings.enabled && visibility.get())
            .map(|(entity, settings, ..)| (settings.channel, settings.priority, entity)),
    );
}

pub(super) fn capture_fixed_timeline_cuts(
    mut brains: Query<&mut CameraBrain2d, With<Camera2d>>,
    mut cuts: CameraCutReader,
) {
    if brains.is_empty() {
        cuts.discard::<true>();
        return;
    }
    cuts.for_each::<true>(|cut| {
        let cut = cut.into_owned();
        for mut brain in &mut brains {
            let pending = &mut brain.state.fixed_cuts;
            pending.retain(|previous| !previous.same_target(&cut));
            pending.push(cut.clone());
        }
    });
}

fn matching_shot(
    shots: &VirtualCameras2d<'_, '_>,
    index: &ShotIndex,
    channel: u32,
    cut: &CameraCut<'_>,
    eligible: impl Fn(Candidate<'_>) -> bool,
) -> Option<Entity> {
    index
        .channel(channel)
        .filter_map(|entity| shots.get(entity).ok())
        .filter(|&item| cut.matches(item.0, item.4, item.5) && eligible(item))
        .map(|item| item.0)
        .min_by_key(|entity| entity.to_bits())
}

fn blend_shot(from: CameraShot2d, to: CameraShot2d, weight: f32) -> CameraShot2d {
    if weight == 1.0 {
        return to;
    }
    let angle = |pose: Affine2| pose.matrix2.x_axis.y.atan2(pose.matrix2.x_axis.x);
    let start = angle(from.pose);
    let end = angle(to.pose);
    let turn = (end - start + PI).rem_euclid(TAU) - PI;
    let start_basis = Affine2::from_angle(-start).matrix2 * from.pose.matrix2;
    let end_basis = Affine2::from_angle(-end).matrix2 * to.pose.matrix2;
    // The rotated bases are upper triangular. Hold the reflection sign through the blend so
    // a transition between mirrored and unmirrored cameras cannot become singular.
    let basis = Affine2::from_cols(
        Vec2::X * (start_basis.x_axis.x * (1.0 - weight) + end_basis.x_axis.x * weight),
        Vec2::new(
            start_basis.y_axis.x * (1.0 - weight) + end_basis.y_axis.x * weight,
            (start_basis.y_axis.y.abs() * (1.0 - weight) + end_basis.y_axis.y.abs() * weight)
                .copysign(start_basis.y_axis.y),
        ),
        Vec2::ZERO,
    );
    let rotation = Affine2::from_angle(start + turn * weight);
    CameraShot2d {
        pose: Affine2 {
            matrix2: rotation.matrix2 * basis.matrix2,
            translation: from.pose.translation.lerp(to.pose.translation, weight),
        },
        zoom: from.zoom * (1.0 - weight) + to.zoom * weight,
        viewport_height: from.viewport_height * (1.0 - weight) + to.viewport_height * weight,
    }
}
