//! World-space trails sampled from the completed spatial state.

use std::collections::VecDeque;

use nara_app::VirtualTime;
use nara_core::{Color, Vec2};
use nara_ecs::{Commands, Component, Entity, Query, Res, With, Without};
pub use nara_render_data::Trail2d;
use nara_scene::spatial::GlobalTransform2d;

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

    fn advance(&mut self, trail: &Trail2d, position: Vec2, delta: f32) {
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
        let distance = f64::from(finite_width(trail.min_vertex_distance).max(1e-5));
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
            (start.offset != Vec2::ZERO || end.offset != Vec2::ZERO).then_some([start, end])
        })
    }

    fn vertex(&self, trail: &Trail2d, index: usize) -> TrailVertex {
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
        let progress = (point.age / trail.lifetime).clamp(0.0, 1.0);
        let width = finite_width(trail.width_start) * (1.0 - progress)
            + finite_width(trail.width_end) * progress;
        TrailVertex {
            center: point.position,
            offset: join * (0.5 * width),
            color: trail.color_start.lerp(trail.color_end, progress),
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
    mut commands: Commands,
    time: Res<VirtualTime>,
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
        if let Some(mut state) = state {
            state.advance(trail, global.translation(), delta);
        } else {
            let mut state = Trail2dState::default();
            state.advance(trail, global.translation(), delta);
            commands.entity(entity).try_insert(state);
        }
    }
    for entity in &orphans {
        commands.entity(entity).try_remove::<Trail2dState>();
    }
}
