//! Shared sampling and projection rules. The caller supplies geometry and world transforms.
use nara_dev_protocol::session_rpc::*;

pub type Point = [f32; 3];
pub type Hit = (String, f32);

pub use nara_dev_protocol::spatial_eval::evaluate_route_clearance as route_clearance;
use nara_dev_protocol::spatial_eval::{
    BODY_SAMPLE_FRACTIONS, normalize_hero_px_720p, sightline_is_clear, sightline_screen_rect,
    summarize_body_sightlines,
};

/// Authored camera parameters, in camera-local coordinates with forward along -Z.
pub struct Projection {
    pub name: String,
    pub viewport: Option<[f32; 4]>,
    pub normalized: Option<[f32; 4]>,
    pub aspect: Option<f32>,
    pub fov_y: f32,
    pub ortho_height: Option<f32>,
    pub near: f32,
    pub far: Option<f32>,
}

impl Projection {
    pub fn sightline<E>(
        &self,
        q: &SightlineQuery,
        mut position: impl FnMut(&str) -> Result<Point, E>,
        local: impl Fn(Point) -> Point,
        mut trace: impl FnMut(Point, Point, &str) -> Result<Option<Hit>, E>,
    ) -> Result<SightlineReport, E> {
        let h = q.reference_height_px;
        let w = h * self.aspect.unwrap_or(16. / 9.);
        let [x, y, width, height] = self.viewport.unwrap_or_else(|| {
            self.normalized.map_or([0., 0., w, h], |[l, t, r, b]| {
                [w * l, h * t, w * (r - l), h * (b - t)]
            })
        });
        let aspect = self.aspect.unwrap_or(width / height);
        let project = |world_pos| {
            let [u, v, z] = local(world_pos);
            let depth = -z;
            let extent = self
                .ortho_height
                .map_or_else(|| depth * (self.fov_y * 0.5).tan(), |h| h * 0.5);
            let nx = u / (extent * aspect);
            let ny = v / extent;
            let screen_pos = (extent > 0. && nx.is_finite() && ny.is_finite())
                .then_some([x + (nx + 1.) * width * 0.5, y + (1. - ny) * height * 0.5]);
            let in_frustum = depth >= self.near
                && self.far.is_none_or(|f| depth <= f)
                && nx.abs() <= 1.
                && ny.abs() <= 1.;
            let origin = if self.ortho_height.is_some() {
                [u, v, 0.]
            } else {
                [0.; 3]
            };
            (origin, screen_pos, in_frustum)
        };
        let mut sample =
            |label: &str, world_pos: Point, id: &str| -> Result<SightlinePointSample, E> {
                let (origin, screen_pos, in_frustum) = project(world_pos);
                let hit = trace(origin, world_pos, id)?;
                Ok(SightlinePointSample {
                    label: label.into(),
                    world_pos,
                    screen_pos,
                    in_frustum,
                    clear: sightline_is_clear(in_frustum, hit.is_some()),
                    blocker_entity: hit.as_ref().map(|h| h.0.clone()),
                    blocker_distance: hit.map(|h| h.1),
                })
            };
        let feet = position(&q.target_entity)?;
        let mut body_points = Vec::new();
        for (label, t) in BODY_SAMPLE_FRACTIONS {
            body_points.push(sample(
                label,
                [feet[0], feet[1] + q.target_height * t, feet[2]],
                &q.target_entity,
            )?);
        }
        let mut landmarks = Vec::new();
        for entity in &q.landmark_entities {
            let p = sample("landmark", position(entity)?, entity)?;
            landmarks.push(LandmarkSightline {
                entity: entity.clone(),
                in_frustum: p.in_frustum,
                clear: p.clear,
                screen_pos: p.screen_pos,
                blocker_entity: p.blocker_entity,
            });
        }
        // Measure full height independently of the inset occlusion probes.
        let top = [feet[0], feet[1] + q.target_height, feet[2]];
        let screen_rect = project(feet)
            .1
            .zip(project(top).1)
            .and_then(|(a, b)| sightline_screen_rect(&[a, b]));
        let hero_px_actual = screen_rect.map_or(0., |r| r[3]);
        let (all_clear, any_clear) = summarize_body_sightlines(&body_points);
        Ok(SightlineReport {
            camera_name: self.name.clone(),
            target_entity: q.target_entity.clone(),
            target_in_frustum: body_points.iter().any(|p| p.in_frustum),
            viewport_height_px: height,
            hero_px_actual,
            hero_px_720p: normalize_hero_px_720p(hero_px_actual, height),
            screen_rect,
            all_clear,
            any_clear,
            body_points,
            landmarks,
        })
    }
}
