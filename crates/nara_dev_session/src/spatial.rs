//! Shared sampling and projection rules. The caller supplies geometry and world transforms.
use nara_dev_protocol::session_rpc::*;

pub type Point = [f32; 3];
pub type Hit = (String, f32);

/// Sample each shared waypoint once. Bound both the walk and its potential diagnostics.
pub fn route_clearance<E>(
    q: &RouteClearanceQuery,
    mut ray: impl FnMut(Point, f32) -> Result<Option<Hit>, E>,
    mut overlap: impl FnMut(Point) -> Result<Vec<Hit>, E>,
    invalid: impl Fn(&str) -> E,
) -> Result<RouteClearanceReport, E> {
    q.validate().map_err(|e| invalid(&e))?;
    let mut report = RouteClearanceReport {
        pass: false,
        sample_count: 0,
        worst_step_delta: 0.,
        min_headroom: None,
        gaps: vec![],
        step_violations: vec![],
        headroom_intrusions: vec![],
        body_collisions: vec![],
    };
    let mut previous: Option<f32> = None;
    // Start above the permissible step to measure overshoots, below normal headroom.
    let lift = (q.step_height.max(0.5) * 2.).min(q.agent_height * 0.6);
    let depth = q.ground_probe_depth + lift;
    for (segment_index, pair) in q.waypoints.windows(2).enumerate() {
        let [a, b] = [pair[0], pair[1]];
        let distance = (b[0] - a[0]).hypot(b[1] - a[1]).hypot(b[2] - a[2]);
        let steps = ((distance / q.sample_step).ceil() as usize).max(1);
        if steps.saturating_add(usize::from(segment_index == 0)) > 8192 - report.sample_count {
            return Err(invalid("route exceeds 8192 samples"));
        }
        for i in usize::from(segment_index != 0)..=steps {
            let sample_index = report.sample_count;
            report.sample_count += 1;
            let t = i as f32 / steps as f32;
            let mut pos: Point = std::array::from_fn(|j| a[j] * (1. - t) + b[j] * t);
            let issue =
                |position, measured, limit, blocker_entity, detail: &str| RouteClearanceIssue {
                    segment_index,
                    sample_index,
                    position,
                    measured,
                    limit,
                    blocker_entity,
                    detail: detail.into(),
                };
            let start = [pos[0], pos[1] + lift, pos[2]];
            let Some((floor, d)) = ray(start, -depth)? else {
                report.gaps.push(issue(
                    pos,
                    q.ground_probe_depth,
                    q.ground_probe_depth,
                    None,
                    "No ground within probe depth",
                ));
                previous = None;
                continue;
            };
            pos[1] = start[1] - d;
            if let Some(y) = previous.replace(pos[1]) {
                let delta = pos[1] - y;
                report.worst_step_delta = report.worst_step_delta.max(delta.abs());
                let limit = if delta < 0. {
                    q.max_drop
                } else {
                    q.step_height
                };
                if delta.abs() > limit + 1e-5 {
                    report.step_violations.push(issue(
                        pos,
                        delta,
                        limit,
                        Some(floor.clone()),
                        "Ground transition exceeds limit",
                    ));
                }
            }
            let mut ceiling = None;
            let epsilon = 0.001;
            if let Some((id, d)) = ray(
                [pos[0], pos[1] + epsilon, pos[2]],
                q.ground_probe_depth.max(q.agent_height),
            )? {
                let h = d + epsilon;
                report.min_headroom = Some(report.min_headroom.map_or(h, |m| m.min(h)));
                if h < q.agent_height - 1e-5 {
                    ceiling = Some(id.clone());
                    report.headroom_intrusions.push(issue(
                        pos,
                        h,
                        q.agent_height,
                        Some(id),
                        "Insufficient headroom",
                    ));
                }
            }
            for (id, penetration) in overlap(pos)? {
                if id != floor && ceiling.as_ref() != Some(&id) && penetration > epsilon {
                    if report.body_collisions.len() >= 8192 {
                        return Err(invalid("route exceeds 8192 contacts"));
                    }
                    report.body_collisions.push(issue(
                        pos,
                        penetration,
                        0.,
                        Some(id),
                        "Body intersects solid geometry",
                    ));
                }
            }
        }
    }
    report.pass = report.gaps.is_empty()
        && report.step_violations.is_empty()
        && report.headroom_intrusions.is_empty()
        && report.body_collisions.is_empty();
    Ok(report)
}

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
        let mut sample =
            |label: &str, world_pos: Point, id: &str| -> Result<SightlinePointSample, E> {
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
                let hit = trace(origin, world_pos, id)?;
                Ok(SightlinePointSample {
                    label: label.into(),
                    world_pos,
                    screen_pos,
                    in_frustum,
                    clear: in_frustum && hit.is_none(),
                    blocker_entity: hit.as_ref().map(|h| h.0.clone()),
                    blocker_distance: hit.map(|h| h.1),
                })
            };
        let feet = position(&q.target_entity)?;
        let mut body_points = Vec::new();
        for (label, t) in [("feet", 0.), ("waist", 0.5), ("head", 1.)] {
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
        let screen_rect = body_points[0]
            .screen_pos
            .zip(body_points[2].screen_pos)
            .map(|([a, b], [c, d])| [a.min(c), b.min(d), a.max(c), b.max(d)]);
        let hero_px_actual = screen_rect.map_or(0., |r| r[3] - r[1]);
        Ok(SightlineReport {
            camera_name: self.name.clone(),
            target_entity: q.target_entity.clone(),
            target_in_frustum: body_points.iter().any(|p| p.in_frustum),
            viewport_height_px: height,
            hero_px_actual,
            hero_px_720p: hero_px_actual * 720. / height,
            screen_rect,
            all_clear: body_points.iter().all(|p| p.clear),
            any_clear: body_points.iter().any(|p| p.clear),
            body_points,
            landmarks,
        })
    }
}
