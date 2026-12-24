//! Shared single-source spatial evaluation math for both live (`nara_dev_runtime`) and
//! offline (`nara_dev_session` / `nara_project`) Route Clearance and Sightline diagnostics.

use nara_core::Vec3;

use crate::session_rpc::{
    RouteClearanceIssue, RouteClearanceQuery, RouteClearanceReport, SightlinePointSample,
};

pub const MAX_ROUTE_CLEARANCE_SAMPLES: usize = 8_192;
pub const ROUTE_GROUND_PROBE_HEAD_OFFSET: f32 = 0.15;
pub const ROUTE_HEADROOM_START_EPSILON: f32 = 0.05;
pub const ROUTE_BODY_CLEARANCE_MARGIN: f32 = 0.05;
pub const ROUTE_STEP_EPSILON: f32 = 1e-4;
pub const SIGHTLINE_TARGET_EPSILON: f32 = 0.05;

/// Canonical 3-point character body sample heights as fractions of `target_height`.
pub const BODY_SAMPLE_FRACTIONS: [(&str, f32); 3] =
    [("feet", 0.15), ("waist", 0.50), ("head", 0.90)];

/// A concrete physics/collision hit retaining its specific collider/sub-shape identity
/// (distinct from owner entity UUID so multi-collider entities do not mask walls behind floors).
#[derive(Clone, Debug, PartialEq)]
pub struct RouteHit<Id: Eq> {
    pub hit_id: Id,
    pub entity_label: Option<String>,
    pub distance: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RouteBodyContact<Id: Eq> {
    pub hit_id: Id,
    pub entity_label: Option<String>,
    pub penetration: f32,
}

/// Abstract physics query provider shared by live `PhysicsWorld3d` and offline `SpatialScene`.
pub trait RoutePhysicsProbe {
    type HitId: Eq + Clone;

    /// Cast a downward vertical ray from `origin` along `-Y` up to `max_distance`.
    fn raycast_down(
        &self,
        origin: Vec3,
        max_distance: f32,
        exclude_entities: &[String],
    ) -> Option<RouteHit<Self::HitId>>;

    /// Cast an upward vertical ray from `origin` along `+Y` up to `max_distance`.
    fn raycast_up(
        &self,
        origin: Vec3,
        max_distance: f32,
        exclude_entities: &[String],
        exclude_hit: Option<&Self::HitId>,
    ) -> Option<RouteHit<Self::HitId>>;

    /// Check lateral body overlap for a vertical capsule/cylinder centered horizontally at `(x, z)`
    /// spanning `bottom_y..=top_y` with radius `radius`, returning contacts excluding `exclude_hit`.
    fn body_contacts(
        &self,
        center_xz: [f32; 2],
        bottom_y: f32,
        top_y: f32,
        radius: f32,
        exclude_entities: &[String],
        exclude_hits: &[Self::HitId],
    ) -> Vec<RouteBodyContact<Self::HitId>>;
}

/// Deterministically samples route segments (always including exact waypoint endpoints)
/// using fixed step spacing `sample_step`.
pub fn sample_route_waypoints(
    waypoints: &[[f32; 3]],
    sample_step: f32,
) -> Result<Vec<(usize, Vec3)>, String> {
    let mut samples = Vec::new();
    for (seg, pair) in waypoints.windows(2).enumerate() {
        let start = Vec3::from_array(pair[0]);
        let end = Vec3::from_array(pair[1]);
        let delta = end - start;
        let len = delta.length();
        let steps = if len <= 1e-5 {
            1usize
        } else {
            (len / sample_step).ceil().max(1.0) as usize
        };
        let first_i = usize::from(seg > 0);
        for i in first_i..=steps {
            let t = if i == steps {
                1.0
            } else {
                (i as f32 * sample_step / len).min(1.0)
            };
            samples.push((seg, start.lerp(end, t)));
            if samples.len() > MAX_ROUTE_CLEARANCE_SAMPLES {
                return Err(format!(
                    "route clearance sample count exceeds limit of {MAX_ROUTE_CLEARANCE_SAMPLES}"
                ));
            }
        }
    }
    Ok(samples)
}

/// Evaluates ground continuity, step/drop limits, ceiling headroom, and lateral body clearance
/// identically for live and offline scenes.
pub fn evaluate_route_clearance<P: RoutePhysicsProbe>(
    query: &RouteClearanceQuery,
    probe: &P,
) -> Result<RouteClearanceReport, String> {
    query.validate()?;
    let samples = sample_route_waypoints(&query.waypoints, query.sample_step)?;
    let mut gaps = Vec::new();
    let mut step_violations = Vec::new();
    let mut headroom_intrusions = Vec::new();
    let mut body_collisions = Vec::new();
    let mut worst_step_delta = 0.0f32;
    let mut min_headroom: Option<f32> = None;
    let mut prev_ground_y: Option<f32> = None;

    let probe_up_offset = query.step_height + ROUTE_GROUND_PROBE_HEAD_OFFSET;
    let down_max = probe_up_offset + query.ground_probe_depth;
    let headroom_probe_max = query.agent_height.max(query.ground_probe_depth);

    for (sample_index, &(segment_index, point)) in samples.iter().enumerate() {
        let down_origin = Vec3::new(point.x, point.y + probe_up_offset, point.z);
        let Some(floor_hit) = probe.raycast_down(down_origin, down_max, &query.exclude_entities)
        else {
            prev_ground_y = None;
            gaps.push(RouteClearanceIssue {
                segment_index,
                sample_index,
                position: point.to_array(),
                measured: down_max,
                limit: query.ground_probe_depth,
                blocker_entity: None,
                detail: "no ground surface within probe depth".into(),
            });
            continue;
        };
        let ground_y = down_origin.y - floor_hit.distance;
        if let Some(prev_y) = prev_ground_y {
            let rise = ground_y - prev_y;
            let abs_delta = rise.abs();
            worst_step_delta = worst_step_delta.max(abs_delta);
            if rise > query.step_height + ROUTE_STEP_EPSILON {
                step_violations.push(RouteClearanceIssue {
                    segment_index,
                    sample_index,
                    position: [point.x, ground_y, point.z],
                    measured: rise,
                    limit: query.step_height,
                    blocker_entity: floor_hit.entity_label.clone(),
                    detail: format!(
                        "step rise {rise:.3}m exceeds step_height {:.3}m",
                        query.step_height
                    ),
                });
            } else if -rise > query.max_drop + ROUTE_STEP_EPSILON {
                step_violations.push(RouteClearanceIssue {
                    segment_index,
                    sample_index,
                    position: [point.x, ground_y, point.z],
                    measured: -rise,
                    limit: query.max_drop,
                    blocker_entity: floor_hit.entity_label.clone(),
                    detail: format!(
                        "step drop {:.3}m exceeds max_drop {:.3}m",
                        -rise, query.max_drop
                    ),
                });
            }
        }
        prev_ground_y = Some(ground_y);

        let mut excluded_hits = vec![floor_hit.hit_id.clone()];
        let up_origin = Vec3::new(point.x, ground_y + ROUTE_HEADROOM_START_EPSILON, point.z);
        if let Some(ceil_hit) = probe.raycast_up(
            up_origin,
            (headroom_probe_max - ROUTE_HEADROOM_START_EPSILON).max(0.01),
            &query.exclude_entities,
            Some(&floor_hit.hit_id),
        ) {
            let headroom = ROUTE_HEADROOM_START_EPSILON + ceil_hit.distance;
            min_headroom = Some(min_headroom.map_or(headroom, |cur| cur.min(headroom)));
            if headroom + ROUTE_STEP_EPSILON < query.agent_height {
                excluded_hits.push(ceil_hit.hit_id.clone());
                headroom_intrusions.push(RouteClearanceIssue {
                    segment_index,
                    sample_index,
                    position: [point.x, ground_y + headroom, point.z],
                    measured: headroom,
                    limit: query.agent_height,
                    blocker_entity: ceil_hit.entity_label,
                    detail: format!(
                        "headroom {headroom:.3}m is below agent_height {:.3}m",
                        query.agent_height
                    ),
                });
            }
        }

        let body_bottom = ground_y
            + (query.step_height + ROUTE_BODY_CLEARANCE_MARGIN).min(query.agent_height * 0.45);
        let body_top =
            (ground_y + query.agent_height - ROUTE_BODY_CLEARANCE_MARGIN).max(body_bottom + 0.05);
        for contact in probe.body_contacts(
            [point.x, point.z],
            body_bottom,
            body_top,
            query.foot_radius,
            &query.exclude_entities,
            &excluded_hits,
        ) {
            body_collisions.push(RouteClearanceIssue {
                segment_index,
                sample_index,
                position: [point.x, 0.5 * (body_bottom + body_top), point.z],
                measured: contact.penetration,
                limit: query.foot_radius,
                blocker_entity: contact.entity_label,
                detail: "lateral obstacle intrudes into character body clearance".into(),
            });
        }
    }

    let pass = gaps.is_empty()
        && step_violations.is_empty()
        && headroom_intrusions.is_empty()
        && body_collisions.is_empty();
    Ok(RouteClearanceReport {
        pass,
        sample_count: samples.len(),
        worst_step_delta,
        min_headroom,
        gaps,
        step_violations,
        headroom_intrusions,
        body_collisions,
    })
}

/// Normalizes an actual viewport pixel height to a canonical 720p vertical reference.
pub fn normalize_hero_px_720p(hero_px_actual: f32, viewport_height_px: f32) -> f32 {
    if !hero_px_actual.is_finite() || !viewport_height_px.is_finite() || viewport_height_px <= 0.0 {
        0.0
    } else {
        hero_px_actual * (720.0 / viewport_height_px)
    }
}

/// Canonical `[min_x, min_y, width, height]` screen-space bounding rectangle over projected points.
pub fn sightline_screen_rect(points: &[[f32; 2]]) -> Option<[f32; 4]> {
    let first = *points.first()?;
    let mut min_x = first[0];
    let mut min_y = first[1];
    let mut max_x = first[0];
    let mut max_y = first[1];
    for &[x, y] in &points[1..] {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    Some([
        min_x,
        min_y,
        (max_x - min_x).max(0.0),
        (max_y - min_y).max(0.0),
    ])
}

/// Unified clear rule across live and offline sightlines: a point is clear iff it lies inside
/// the camera frustum AND has no intervening blocker before the target.
pub const fn sightline_is_clear(in_frustum: bool, has_blocker: bool) -> bool {
    in_frustum && !has_blocker
}

pub fn summarize_body_sightlines(points: &[SightlinePointSample]) -> (bool, bool) {
    let all_clear = !points.is_empty() && points.iter().all(|p| p.clear);
    let any_clear = points.iter().any(|p| p.clear);
    (all_clear, any_clear)
}
