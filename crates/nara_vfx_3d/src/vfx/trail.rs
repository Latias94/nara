use std::collections::VecDeque;

use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec3};
use nara_ecs::Component;
use nara_scene::spatial::Transform;

use super::{LifetimeCurve, nonnegative};

pub const MAX_POINTS_PER_TRAIL: usize = 256;

/// Sampling and appearance of a camera-facing world-space trail.
#[derive(Clone, Debug)]
pub struct TrailSettings3d {
    /// When false, existing points age without recording a path. Resuming starts a separate strip.
    pub emitting: bool,
    /// Point lifetime in virtual seconds.
    pub lifetime: f32,
    /// Minimum world-space travel between samples.
    pub min_distance: f32,
    /// Full width in world units over normalized point age, from head to tail.
    pub width: LifetimeCurve<f32>,
    /// Linear tint and opacity over normalized point age, from head to tail.
    pub color: LifetimeCurve<Color>,
    /// Optional resident image product. U runs across the strip and V runs from head to tail.
    pub texture: Option<AssetSlot<ImageAsset>>,
    /// Intersection fade distance in world units. Zero uses a hard depth test.
    pub soft_depth: f32,
    /// The sample limit, clamped to [`MAX_POINTS_PER_TRAIL`].
    pub max_points: usize,
}

impl Default for TrailSettings3d {
    fn default() -> Self {
        Self {
            emitting: true,
            lifetime: 0.5,
            min_distance: 0.05,
            width: LifetimeCurve::linear(0.25, 0.0),
            color: LifetimeCurve::linear(Color::WHITE, Color::rgba(1.0, 1.0, 1.0, 0.0)),
            texture: None,
            soft_depth: 0.0,
            max_points: 64,
        }
    }
}

/// Samples the entity's world path after transform propagation and draws it as a ribbon.
#[derive(Debug, Default, Component)]
#[require(Transform)]
#[component(on_discard = crate::authored::release::<nara_scene::components::Trail3dSource,()>)]
pub struct Trail3d {
    pub settings: TrailSettings3d,
    points: VecDeque<TrailPoint>,
    recording: bool,
}

impl Trail3d {
    #[must_use]
    pub fn new(settings: TrailSettings3d) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    /// Drops the current path, for example before a teleport.
    pub fn clear(&mut self) {
        self.points.clear();
        self.recording = false;
    }

    #[must_use]
    pub fn point_count(&self) -> usize {
        self.points.len()
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(super) fn points(&self) -> &VecDeque<TrailPoint> {
        &self.points
    }

    pub(super) fn rebase_positions(&mut self, position: impl Fn(Vec3) -> Vec3) {
        for point in &mut self.points {
            point.position = position(point.position);
        }
    }

    pub(super) fn advance(&mut self, position: Vec3, delta: f32) {
        if !delta.is_finite() || delta < 0. {
            return;
        }
        let lifetime = nonnegative(self.settings.lifetime);
        let limit = self.settings.max_points.min(MAX_POINTS_PER_TRAIL);
        if lifetime == 0.0 || limit == 0 {
            self.clear();
            return;
        }
        for point in &mut self.points {
            point.age += delta;
        }
        while self
            .points
            .front()
            .is_some_and(|point| point.age >= lifetime)
            || self.points.len() > limit
        {
            self.points.pop_front();
        }
        if !self.settings.emitting || !position.is_finite() {
            self.recording = false;
            return;
        }
        let distance = nonnegative(self.settings.min_distance).max(1e-5);
        if self.recording
            && self.points.back().is_some_and(|point| {
                (point.position.as_dvec3() - position.as_dvec3()).length_squared()
                    < f64::from(distance).powi(2)
            })
        {
            return;
        }
        if self.points.len() == limit {
            self.points.pop_front();
        }
        self.points.push_back(TrailPoint {
            position,
            age: 0.0,
            #[cfg(any(feature = "wgpu", test))]
            break_before: !self.recording,
        });
        self.recording = true;
    }
}

#[derive(Debug)]
pub(super) struct TrailPoint {
    pub(super) position: Vec3,
    pub(super) age: f32,
    #[cfg(any(feature = "wgpu", test))]
    pub(super) break_before: bool,
}
