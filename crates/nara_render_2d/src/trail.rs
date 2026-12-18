//! World-space trails sampled from the completed spatial state.

use std::collections::VecDeque;

use nara_app::VirtualTime;
use nara_core::{Color, Vec2};
use nara_ecs::{Commands, Component, Entity, Query, Res, With, Without};
pub use nara_render_data::{LifetimeRamp, Trail2d};
use nara_scene::spatial::GlobalTransform2d;

use crate::particles::{ParallaxAnchor2d, ParallaxHistory};

pub const MAX_POINTS_PER_TRAIL: usize = 256;

/// Optional curves on the same entity as a [`Trail2d`]. Each continuous strip runs from
/// 0 at its newest point to 1 at its oldest, with equal steps between samples.
/// Width and RGBA stops multiply the age-interpolated width and tint. A missing curve keeps
/// that channel's original age-based interpolation between the two authored endpoints.
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct Trail2dRamps {
    pub width_ramp: Option<LifetimeRamp<f32>>,
    pub color_ramp: Option<LifetimeRamp<Color>>,
}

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
        ramps: Option<&'a Trail2dRamps>,
    ) -> impl Iterator<Item = [TrailVertex; 2]> + 'a {
        let mut tail = 0;
        let mut head = 0;
        (1..self.points.len()).filter_map(move |end| {
            if self.points[end].break_before {
                tail = end;
                return None;
            }
            if ramps.is_some() && end > head {
                head = end;
                while head + 1 < self.points.len() && !self.points[head + 1].break_before {
                    head += 1;
                }
            }
            let vertex = |index| {
                let t = if head > tail {
                    (head - index) as f32 / (head - tail) as f32
                } else {
                    0.0
                };
                self.vertex(trail, ramps, index, t)
            };
            let start = vertex(end - 1);
            let end = vertex(end);
            (start.half_width > 0.0 || end.half_width > 0.0).then_some([start, end])
        })
    }

    fn vertex(
        &self,
        trail: &Trail2d,
        ramps: Option<&Trail2dRamps>,
        index: usize,
        t: f32,
    ) -> TrailVertex {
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
        let base_width = finite_width(trail.width_start) * (1.0 - progress)
            + finite_width(trail.width_end) * progress;
        let width = ramps
            .and_then(|ramps| ramps.width_ramp.as_ref())
            .map_or(base_width, |ramp| finite_width(base_width * ramp.sample(t)));
        let base_color = trail.color_start.lerp(trail.color_end, progress);
        let color = if let Some(ramp) = ramps.and_then(|ramps| ramps.color_ramp.as_ref()) {
            let stop = ramp.sample(t);
            Color::rgba(
                base_color.r * stop.r,
                base_color.g * stop.g,
                base_color.b * stop.b,
                base_color.a * stop.a,
            )
        } else {
            base_color
        };
        TrailVertex {
            center: point.position,
            half_width: 0.5 * width,
            previous,
            next,
            color,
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
#[test]
fn ramped_vertices_follow_each_strip_and_missing_curves_keep_age_interpolation() {
    let tint = Color::rgba(0.5, 0.25, 1.0, 0.5);
    let trail = Trail2d::default()
        .with_lifetime(1.0)
        .with_width(8.0, 4.0)
        .with_color(tint, Color::TRANSPARENT);
    let mut state = Trail2dState::default();
    for i in 0..6 {
        if i == 3 {
            state.recording = false;
        }
        state.advance(&trail, Vec2::X * (i * 8) as f32, 0.125, Default::default);
    }
    let ramps = Trail2dRamps {
        width_ramp: Some(LifetimeRamp::from_stops([
            (0.0, 0.5),
            (0.5, 2.0),
            (1.0, 0.25),
        ])),
        color_ramp: Some(LifetimeRamp::from_stops([
            (0.0, Color::WHITE),
            (0.5, Color::GREEN.with_alpha(0.5)),
            (1.0, Color::RED),
        ])),
    };
    let segments: Vec<_> = state.segments(&trail, Some(&ramps)).collect();
    assert_eq!(segments.len(), 4);
    for (strip, pair) in segments.as_chunks::<2>().0.iter().enumerate() {
        let [tail, mid] = pair[0];
        let [shared, head] = pair[1];
        assert_eq!(mid, shared);
        let widths = [[1.625, 6.0, 0.6875], [2.0, 7.5, 0.875]][strip];
        let colors = [
            [
                Color::rgba(0.3125, 0.15625, 0.625, 0.3125),
                Color::rgba(0.0, 0.125, 0.0, 0.125),
                Color::rgba(0.1875, 0.0, 0.0, 0.1875),
            ],
            [
                Color::rgba(0.5, 0.25, 1.0, 0.5),
                Color::rgba(0.0, 0.21875, 0.0, 0.21875),
                Color::rgba(0.375, 0.0, 0.0, 0.375),
            ],
        ][strip];
        assert_eq!([head.half_width, mid.half_width, tail.half_width], widths);
        assert_eq!([head.color, mid.color, tail.color], colors);
    }
    let empty = Trail2dRamps::default();
    for ramps in [None, Some(&empty)] {
        let [mid, head] = state.segments(&trail, ramps).last().unwrap();
        assert_eq!(head.half_width, 4.0);
        assert_eq!(mid.half_width, 3.75);
        assert_eq!(mid.color, tint.lerp(Color::TRANSPARENT, 0.125));
    }
}

#[cfg(test)]
#[path = "../tests/unit/trail/tests.rs"]
mod tests;
