use std::f32::consts::{PI, TAU};

use nara_core::{Affine2, Vec2};
use nara_ecs::{Component, Entity, Query, With};
use nara_render_core::{ViewportRect, view::orthographic_half_extents};
use nara_render_data::camera_effects::{CameraBlendState, CameraCutReader};
use nara_scene::{
    Name, SceneMember,
    animation::Easing,
    spatial::{GlobalTransform2d, InheritedVisibility, Transform2d},
};

use super::Camera2d;

/// A shot described by its world transform and optional orthographic lens overrides.
#[derive(Debug, Clone, Copy, Component)]
#[require(Transform2d)]
pub struct VirtualCamera2d {
    pub priority: i32,
    pub enabled: bool,
    pub channel: u32,
    pub viewport_height: Option<f32>,
    pub zoom: Option<f32>,
    /// A positive duration uses this shot's easing. Zero uses the brain's default transition.
    pub blend_duration: f32,
    pub blend_easing: Easing,
}

impl Default for VirtualCamera2d {
    fn default() -> Self {
        Self {
            priority: 0,
            enabled: true,
            channel: 0,
            viewport_height: None,
            zoom: None,
            blend_duration: 0.0,
            blend_easing: Easing::Linear,
        }
    }
}

/// Directs a physical camera using the highest-priority visible shot on its channel.
/// Equal priorities select the smallest entity ID. The initial priority selection cuts in.
#[derive(Debug, Component)]
#[require(Camera2d)]
pub struct CameraBrain2d {
    pub channel: u32,
    pub default_blend_duration: f32,
    pub default_blend_easing: Easing,
    state: CameraBlendState<CameraShot2d>,
}

impl Default for CameraBrain2d {
    fn default() -> Self {
        Self::new(0)
    }
}

impl CameraBrain2d {
    #[must_use]
    pub fn new(channel: u32) -> Self {
        Self {
            channel,
            default_blend_duration: 0.25,
            default_blend_easing: Easing::Linear,
            state: CameraBlendState::default(),
        }
    }

    #[must_use]
    pub fn with_default_blend(mut self, seconds: f32, easing: Easing) -> Self {
        self.default_blend_duration = seconds;
        self.default_blend_easing = easing;
        self
    }

    #[must_use]
    pub const fn active(&self) -> Option<Entity> {
        self.state.active()
    }

    #[must_use]
    pub fn blend_progress(&self) -> f32 {
        self.state.progress()
    }

    /// Restores priority selection after a timeline cut. Cuts hold their shot until released,
    /// superseded, or the shot becomes ineligible on this channel.
    pub fn clear_timeline_override(&mut self) {
        self.state.clear_timeline_override();
    }

    pub(super) fn advance(
        &mut self,
        shots: &VirtualCameras2d<'_, '_>,
        fallback: CameraShot2d,
        delta: f64,
    ) -> CameraShot2d {
        let channel = self.channel;
        let live_shot = self.state.timeline_shot(|entity| {
            let item = shots.get(entity).ok()?;
            eligible(item, channel).then_some(item)
        });
        let (chosen, cut) = live_shot.map_or_else(
            || {
                (
                    shots
                        .iter()
                        .filter(|&item| eligible(item, channel))
                        .min_by_key(priority),
                    None,
                )
            },
            |(shot, seconds)| (Some(shot), seconds),
        );
        let (entity, shot) = chosen.map_or((None, fallback), |(entity, settings, global, ..)| {
            let valid = |value: &f32| value.is_finite() && *value > 0.0;
            (
                Some(entity),
                CameraShot2d {
                    pose: global.affine(),
                    viewport_height: settings
                        .viewport_height
                        .filter(valid)
                        .unwrap_or(fallback.viewport_height),
                    zoom: settings.zoom.filter(valid).unwrap_or(fallback.zoom),
                },
            )
        });
        let (duration, easing) = chosen
            .map(|(_, settings, ..)| settings)
            .filter(|settings| settings.blend_duration.is_finite() && settings.blend_duration > 0.0)
            .map_or(
                (self.default_blend_duration, self.default_blend_easing),
                |settings| (settings.blend_duration, settings.blend_easing),
            );
        let retargeted = self.state.retarget(
            entity,
            fallback,
            cut.unwrap_or(duration),
            easing,
            cut.is_some(),
        );
        self.state.advance(
            if retargeted { 0.0 } else { delta },
            shot,
            CameraShot2d::mix,
        )
    }
}

type Candidate<'a> = (
    Entity,
    &'a VirtualCamera2d,
    &'a GlobalTransform2d,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
pub(super) type VirtualCameras2d<'w, 's> = Query<'w, 's, Candidate<'static>>;

fn eligible((_, settings, global, visibility, ..): Candidate<'_>, channel: u32) -> bool {
    if !(settings.enabled && settings.channel == channel && visibility.get()) {
        return false;
    }
    let pose = global.affine();
    let determinant = pose.matrix2.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

fn priority(&(entity, settings, ..): &Candidate<'_>) -> (std::cmp::Reverse<i32>, u64) {
    (std::cmp::Reverse(settings.priority), entity.to_bits())
}

pub(super) fn queue_timeline_cuts(
    mut brains: Query<&mut CameraBrain2d, With<Camera2d>>,
    shots: VirtualCameras2d,
    mut cuts: CameraCutReader,
) {
    cuts.for_each(|cut| {
        for mut brain in &mut brains {
            if let Some((entity, ..)) = shots
                .iter()
                .filter(|&item @ (entity, _, _, _, name, member)| {
                    eligible(item, brain.channel) && cut.matches(entity, name, member)
                })
                .min_by_key(|(entity, ..)| entity.to_bits())
            {
                brain.state.queue_cut(entity, cut.duration());
            }
        }
    });
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CameraShot2d {
    pub(super) pose: Affine2,
    pub(super) viewport_height: f32,
    pub(super) zoom: f32,
}

impl CameraShot2d {
    pub(super) const fn new(pose: Affine2, camera: &Camera2d) -> Self {
        Self {
            pose,
            viewport_height: camera.viewport_height,
            zoom: camera.zoom,
        }
    }

    pub(super) fn half_view(self, viewport: ViewportRect) -> Option<Vec2> {
        if !self.zoom.is_finite() || self.zoom <= 0.0 {
            return None;
        }
        orthographic_half_extents(self.viewport_height / self.zoom, viewport)
    }

    fn mix(from: Self, to: Self, weight: f32) -> Self {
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
        Self {
            pose: Affine2 {
                matrix2: rotation.matrix2 * basis.matrix2,
                translation: from.pose.translation.lerp(to.pose.translation, weight),
            },
            zoom: from.zoom * (1.0 - weight) + to.zoom * weight,
            viewport_height: from.viewport_height * (1.0 - weight) + to.viewport_height * weight,
        }
    }
}
