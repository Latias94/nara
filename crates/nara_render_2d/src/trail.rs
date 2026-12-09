//! World-space trails sampled from the completed spatial state.

use std::collections::VecDeque;

use nara_app::VirtualTime;
use nara_core::{Color, Vec2};
use nara_ecs::{Commands, Component, Entity, Query, Res, With, Without};
pub use nara_render_data::Trail2d;
use nara_scene::spatial::GlobalTransform2d;

use crate::particles::{ParallaxAnchor2d, ParallaxHistory};

pub const MAX_POINTS_PER_TRAIL: usize = 256;

/// The sampled path of a [`Trail2d`], owned by the sprite renderer.
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct Trail2dState {
    points: VecDeque<TrailPoint>,
    recording: bool,
}

impl Trail2dState {
    /// Removes the current path, for example before teleporting the emitter.
    pub fn clear(&mut self) {
        self.points.clear();
        self.recording = false;
    }

    #[must_use]
    pub fn point_count(&self) -> usize {
        self.points.len()
    }

    fn advance(
        &mut self,
        trail: &Trail2d,
        position: Vec2,
        delta: f32,
        capture_anchor: impl FnOnce() -> ParallaxAnchor2d,
    ) {
        if !trail.lifetime.is_finite() || trail.lifetime <= 0.0 {
            self.clear();
            return;
        }
        for point in &mut self.points {
            point.age += delta;
        }
        while self
            .points
            .front()
            .is_some_and(|point| point.age >= trail.lifetime)
        {
            self.points.pop_front();
        }
        if !trail.emitting || !position.is_finite() {
            self.recording = false;
            return;
        }
        let anchor = capture_anchor();
        let distance = f64::from(finite_width(trail.min_vertex_distance).max(1e-5));
        if self.recording
            && self.points.back().is_some_and(|point| {
                let current = anchor.place_precise(position, Vec2::ZERO);
                let previous = point
                    .parallax_anchor
                    .place_precise(point.position, Vec2::ZERO);
                let presented_distance = (current[0] - previous[0]).hypot(current[1] - previous[1]);
                presented_distance < distance
                    && (position.as_dvec2() - point.position.as_dvec2()).length() < distance
            })
        {
            return;
        }
        if self.points.len() == MAX_POINTS_PER_TRAIL {
            self.points.pop_front();
        }
        self.points.push_back(TrailPoint {
            position,
            parallax_anchor: anchor,
            age: 0.0,
            break_before: !self.recording,
        });
        self.recording = true;
    }

    pub(crate) fn segments<'a>(
        &'a self,
        trail: &'a Trail2d,
    ) -> impl Iterator<Item = [TrailVertex; 2]> + 'a {
        (1..self.points.len()).filter_map(move |end| {
            if self.points[end].break_before {
                return None;
            }
            let start = self.vertex(trail, end - 1);
            let end = self.vertex(trail, end);
            (start.half_width > 0.0 || end.half_width > 0.0).then_some([start, end])
        })
    }

    fn vertex(&self, trail: &Trail2d, index: usize) -> TrailVertex {
        let point = &self.points[index];
        let sample = |point: &TrailPoint| (point.position, point.parallax_anchor);
        let previous = index
            .checked_sub(1)
            .filter(|_| !point.break_before)
            .map(|index| sample(&self.points[index]));
        let next = self
            .points
            .get(index + 1)
            .filter(|next| !next.break_before)
            .map(sample);
        let progress = (point.age / trail.lifetime).clamp(0.0, 1.0);
        let width = finite_width(trail.width_start) * (1.0 - progress)
            + finite_width(trail.width_end) * progress;
        TrailVertex {
            center: point.position,
            half_width: 0.5 * width,
            previous,
            next,
            color: trail.color_start.lerp(trail.color_end, progress),
            parallax_anchor: point.parallax_anchor,
        }
    }
}

fn finite_width(width: f32) -> f32 {
    if width.is_finite() {
        width.max(0.0)
    } else {
        0.0
    }
}

fn segment_normal(start: Vec2, end: Vec2) -> Vec2 {
    (end.as_dvec2() - start.as_dvec2())
        .perp()
        .normalize_or_zero()
        .as_vec2()
}

#[derive(Debug, Clone, Copy)]
struct TrailPoint {
    position: Vec2,
    parallax_anchor: ParallaxAnchor2d,
    age: f32,
    break_before: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TrailVertex {
    pub center: Vec2,
    half_width: f32,
    previous: Option<(Vec2, ParallaxAnchor2d)>,
    next: Option<(Vec2, ParallaxAnchor2d)>,
    pub color: Color,
    pub parallax_anchor: ParallaxAnchor2d,
}

impl TrailVertex {
    pub(crate) fn place(self, camera: Vec2) -> (Vec2, Vec2) {
        let center = self.parallax_anchor.place(self.center, camera);
        let place = |(position, anchor): (Vec2, ParallaxAnchor2d)| anchor.place(position, camera);
        let previous = self
            .previous
            .map(|point| segment_normal(place(point), center));
        let next = self.next.map(|point| segment_normal(center, place(point)));
        let join = match (previous, next) {
            (Some(previous), Some(next)) => {
                let miter = (previous + next).normalize_or(next);
                miter / miter.dot(next).max(0.5)
            }
            (Some(normal), None) | (None, Some(normal)) => normal,
            (None, None) => Vec2::ZERO,
        };
        (center, join * self.half_width)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ProjectedTrailEnd {
    pub center: Vec2,
    pub offset: Vec2,
    pub color: Color,
}

pub(crate) fn record_trails(
    mut commands: Commands,
    time: Res<VirtualTime>,
    mut parallax: ParallaxHistory,
    mut trails: Query<(
        Entity,
        &GlobalTransform2d,
        &Trail2d,
        Option<&mut Trail2dState>,
    )>,
    orphans: Query<Entity, (With<Trail2dState>, Without<Trail2d>)>,
) {
    let delta = time.delta_seconds();
    for (entity, global, trail, state) in &mut trails {
        let capture_anchor = || parallax.capture(entity);
        if let Some(mut state) = state {
            state.advance(trail, global.translation(), delta, capture_anchor);
        } else {
            let mut state = Trail2dState::default();
            state.advance(trail, global.translation(), delta, capture_anchor);
            commands.entity(entity).try_insert(state);
        }
    }
    for entity in &orphans {
        commands.entity(entity).try_remove::<Trail2dState>();
    }
}

#[cfg(test)]
#[path = "../tests/unit/trail/tests.rs"]
mod tests;
