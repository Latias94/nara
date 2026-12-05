//! World-space trails sampled from the completed spatial state.

use std::collections::VecDeque;

use nara_app::VirtualTime;
use nara_core::{Color, Vec2};
use nara_ecs::{Component, Query, Res};
use nara_scene::spatial::{GlobalTransform2d, Transform2d};

use crate::material::AlphaMode2d;

pub const MAX_POINTS_PER_TRAIL: usize = 256;

/// A ribbon following an entity's world-space path. The sprite render plugin samples the path
/// once per frame and ages it in virtual seconds. Width and color progress from head to tail.
#[derive(Debug, Clone, Component)]
#[require(Transform2d)]
pub struct Trail2d {
    pub lifetime: f32,
    pub min_vertex_distance: f32,
    /// Full width in world units at birth and expiry, respectively.
    pub width_start: f32,
    pub width_end: f32,
    pub color_start: Color,
    pub color_end: Color,
    pub alpha_mode: AlphaMode2d,
    pub layer: i32,
    /// When false, the existing strip ages until it expires. Resuming starts a new strip.
    pub emitting: bool,
    points: VecDeque<TrailPoint>,
    recording: bool,
}

impl Default for Trail2d {
    fn default() -> Self {
        Self {
            lifetime: 0.5,
            min_vertex_distance: 0.05,
            width_start: 1.0,
            width_end: 0.0,
            color_start: Color::WHITE,
            color_end: Color::WHITE.with_alpha(0.0),
            alpha_mode: AlphaMode2d::Blend,
            layer: 0,
            emitting: true,
            points: VecDeque::new(),
            recording: false,
        }
    }
}

impl Trail2d {
    /// Removes the current path, for example before teleporting the emitter.
    pub fn clear(&mut self) {
        self.points.clear();
        self.recording = false;
    }

    #[must_use]
    pub fn point_count(&self) -> usize {
        self.points.len()
    }

    fn advance(&mut self, position: Vec2, delta: f32) {
        if !self.lifetime.is_finite() || self.lifetime <= 0.0 {
            self.clear();
            return;
        }
        for point in &mut self.points {
            point.age += delta;
        }
        while self
            .points
            .front()
            .is_some_and(|point| point.age >= self.lifetime)
        {
            self.points.pop_front();
        }
        if !self.emitting || !position.is_finite() {
            self.recording = false;
            return;
        }
        let distance = f64::from(finite_width(self.min_vertex_distance).max(1e-5));
        if self.recording
            && self.points.back().is_some_and(|point| {
                (position.as_dvec2() - point.position.as_dvec2()).length_squared()
                    < distance * distance
            })
        {
            return;
        }
        if self.points.len() == MAX_POINTS_PER_TRAIL {
            self.points.pop_front();
        }
        self.points.push_back(TrailPoint {
            position,
            age: 0.0,
            break_before: !self.recording,
        });
        self.recording = true;
    }

    pub(crate) fn segments(&self) -> impl Iterator<Item = [TrailVertex; 2]> + '_ {
        (1..self.points.len()).filter_map(|end| {
            if self.points[end].break_before {
                return None;
            }
            let start = self.vertex(end - 1);
            let end = self.vertex(end);
            (start.offset != Vec2::ZERO || end.offset != Vec2::ZERO).then_some([start, end])
        })
    }

    fn vertex(&self, index: usize) -> TrailVertex {
        let point = &self.points[index];
        let previous = index
            .checked_sub(1)
            .filter(|_| !point.break_before)
            .map(|index| segment_normal(self.points[index].position, point.position));
        let next = self
            .points
            .get(index + 1)
            .filter(|next| !next.break_before)
            .map(|next| segment_normal(point.position, next.position));
        let join = match (previous, next) {
            (Some(previous), Some(next)) => {
                let miter = (previous + next).normalize_or(next);
                miter / miter.dot(next).max(0.5)
            }
            (Some(normal), None) | (None, Some(normal)) => normal,
            (None, None) => Vec2::ZERO,
        };
        let progress = (point.age / self.lifetime).clamp(0.0, 1.0);
        let width = finite_width(self.width_start) * (1.0 - progress)
            + finite_width(self.width_end) * progress;
        TrailVertex {
            center: point.position,
            offset: join * (0.5 * width),
            color: self.color_start.lerp(self.color_end, progress),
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
    age: f32,
    break_before: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TrailVertex {
    pub center: Vec2,
    pub offset: Vec2,
    pub color: Color,
}

pub(crate) fn record_trails(
    time: Res<VirtualTime>,
    mut trails: Query<(&GlobalTransform2d, &mut Trail2d)>,
) {
    let delta = time.delta_seconds();
    for (global, mut trail) in &mut trails {
        trail.advance(global.translation(), delta);
    }
}
