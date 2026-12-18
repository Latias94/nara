use std::f32::consts::{PI, TAU};

use crate::{
    CameraBlendState, CameraBlendTransition, CameraTransition, blend::ShotIndex,
    effects::CameraCutReader,
};
use nara_core::{Affine2, Vec2};
use nara_ecs::{Component, Entity, Query, ResMut, With};
use nara_reflect::Schema;
use nara_scene::{
    Easing, Name, SceneMember,
    spatial::{GlobalTransform2d, InheritedVisibility, Transform2d},
};

use nara_render_2d::camera::{Camera2d, CameraShot2d};

/// A shot described by its world transform and optional orthographic lens overrides.
#[derive(Debug, Clone, Copy, Component, Schema)]
#[schema(
    id = "nara.VirtualCamera2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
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
    /// Runtime transition override.
    #[schema(skip)]
    pub transition: CameraTransition,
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
            transition: CameraTransition::Inherit,
        }
    }
}

impl VirtualCamera2d {
    #[must_use]
    pub fn with_transition(mut self, transition: CameraTransition) -> Self {
        self.transition = transition;
        self
    }
}

/// Directs a physical camera using the highest-priority visible shot on its channel.
/// Equal priorities select the smallest entity ID. The initial priority selection cuts in.
#[derive(Debug, Component, Schema)]
#[schema(
    id = "nara.CameraBrain2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(Camera2d)]
pub struct CameraBrain2d {
    pub channel: u32,
    pub default_blend_duration: f32,
    pub default_blend_easing: Easing,
    #[schema(skip)]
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

    #[must_use]
    pub const fn transition(&self) -> Option<CameraBlendTransition<CameraShot2d>> {
        self.state.transition()
    }

    /// Restores priority selection after a timeline cut. Cuts hold their shot until released,
    /// superseded, or the shot becomes ineligible on this channel.
    pub fn clear_timeline_override(&mut self) {
        self.state.clear_timeline_override();
    }

    pub(super) fn advance(
        &mut self,
        shots: &VirtualCameras2d<'_, '_>,
        index: &ShotIndex,
        fallback: CameraShot2d,
        delta: f64,
    ) -> CameraShot2d {
        let channel = self.channel;
        let live_shot = self.state.timeline_shot(|entity| {
            let item = shots.get(entity).ok()?;
            (item.1.channel == channel && eligible(item)).then_some(item)
        });
        let (chosen, cut) = live_shot.map_or_else(
            || {
                (
                    index
                        .channel(channel)
                        .next()
                        .and_then(|entity| shots.get(entity).ok()),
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
        let default = (self.default_blend_duration, self.default_blend_easing);
        let (duration, easing) = chosen.map_or(default, |(_, settings, ..)| {
            settings
                .transition
                .resolve((settings.blend_duration, settings.blend_easing), default)
        });
        let retargeted = self.state.retarget(
            entity,
            fallback,
            cut.unwrap_or(duration),
            easing,
            cut.is_some(),
        );
        self.state
            .sample(if retargeted { 0.0 } else { delta }, shot, blend_shot)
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

fn eligible((_, settings, global, visibility, ..): Candidate<'_>) -> bool {
    if !(settings.enabled && visibility.get()) {
        return false;
    }
    let pose = global.affine();
    let determinant = pose.matrix2.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

fn index_shots(shots: &VirtualCameras2d<'_, '_>, index: &mut ShotIndex) {
    index.rebuild(
        shots
            .iter()
            .filter(|&item| eligible(item))
            .map(|(entity, settings, ..)| (settings.channel, settings.priority, entity)),
    );
}

pub(super) fn queue_timeline_cuts<const FIXED: bool>(
    mut brains: Query<&mut CameraBrain2d, With<Camera2d>>,
    shots: VirtualCameras2d,
    mut cuts: CameraCutReader,
    mut index: ResMut<ShotIndex>,
) {
    if brains.is_empty() {
        cuts.discard::<FIXED>();
        return;
    }
    // The presentation systems share this index. Fixed cuts only need it if a cut arrives.
    let mut indexed = !FIXED;
    if indexed {
        index_shots(&shots, &mut index);
    }
    cuts.for_each::<FIXED>(|cut| {
        if !indexed {
            index_shots(&shots, &mut index);
            indexed = true;
        }
        for mut brain in &mut brains {
            if let Some((entity, ..)) = index
                .channel(brain.channel)
                .filter_map(|entity| shots.get(entity).ok())
                .filter(|&(entity, _, _, _, name, member)| cut.matches(entity, name, member))
                .min_by_key(|(entity, ..)| entity.to_bits())
            {
                brain.state.queue_cut(entity, cut.duration());
            }
        }
    });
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
