use super::{view::*, *};
pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(ObserveView::Physics, Arc::new(physics));
    #[cfg(feature = "physics-3d")]
    p.register_observe_view(
        ObserveView::RouteClearance,
        Arc::new(|w, q, s| {
            let query = q
                .filter
                .route_clearance
                .as_ref()
                .ok_or("route_clearance required")?;
            let report = route(w, query)?;
            Ok(response(q, s, report.sample_count, json!(report)))
        }),
    );
}
#[cfg(feature = "physics-3d")]
fn route(w: &World, q: &RouteClearanceQuery) -> Result<RouteClearanceReport, String> {
    use nara_core::{Quat, Vec3};
    use nara_physics3d::{Collider3d, PhysicsPose3d, PhysicsWorld3d};
    q.validate()?;
    let physics = w
        .get_resource::<PhysicsWorld3d>()
        .ok_or("missing 3D physics world")?;
    let excluded = q
        .exclude_entities
        .iter()
        .map(|id| find(w, id))
        .collect::<Result<Vec<_>, _>>()?;
    let include = |e| !excluded.contains(&e);
    let mut r = RouteClearanceReport {
        pass: false,
        sample_count: 0,
        worst_step_delta: 0.,
        min_headroom: None,
        gaps: vec![],
        step_violations: vec![],
        headroom_intrusions: vec![],
        body_collisions: vec![],
    };
    let mut previous = None::<f32>;
    let mut remaining = 8192;
    for (segment_index, segment) in q.waypoints.windows(2).enumerate() {
        let a = Vec3::from_array(segment[0]);
        let b = Vec3::from_array(segment[1]);
        let length = a.distance(b);
        let steps = (length / q.sample_step).ceil().max(1.) as usize;
        if steps > remaining {
            return Err("route exceeds 8192 sample intervals".into());
        }
        remaining -= steps;
        for i in usize::from(segment_index != 0)..=steps {
            let point = if i == steps {
                b
            } else {
                a.lerp(b, i as f32 * q.sample_step / length.max(f32::EPSILON))
            };
            let sample_index = r.sample_count;
            r.sample_count += 1;
            let issue = |measured, limit, blocker: Option<nara_ecs::Entity>, detail: &str| {
                RouteClearanceIssue {
                    segment_index,
                    sample_index,
                    position: point.to_array(),
                    measured,
                    limit,
                    blocker_entity: blocker.map(|e| label(w, e)),
                    detail: detail.into(),
                }
            };
            let lift = q.step_height + 0.1;
            let Some(hit) = physics
                .cast_ray_with_predicate(
                    point + Vec3::Y * lift,
                    -Vec3::Y,
                    lift + q.ground_probe_depth,
                    Default::default(),
                    include,
                )
                .map_err(|e| e.to_string())?
            else {
                r.gaps.push(issue(
                    q.ground_probe_depth,
                    q.ground_probe_depth,
                    None,
                    "no ground",
                ));
                previous = None;
                continue;
            };
            let ground = hit.point;
            if let Some(last) = previous {
                let delta = ground.y - last;
                r.worst_step_delta = r.worst_step_delta.max(delta.abs());
                let limit = if delta >= 0. {
                    q.step_height
                } else {
                    q.max_drop
                };
                if delta.abs() > limit + 1e-5 {
                    r.step_violations.push(issue(
                        delta,
                        limit,
                        Some(hit.entity),
                        "step or drop exceeds limit",
                    ))
                }
            }
            previous = Some(ground.y);
            if q.agent_height > 0.1
                && let Some(ceiling) = physics
                    .cast_ray_with_predicate(
                        ground + Vec3::Y * 0.1,
                        Vec3::Y,
                        q.agent_height - 0.1,
                        Default::default(),
                        include,
                    )
                    .map_err(|e| e.to_string())?
            {
                let height = ceiling.distance + 0.1;
                r.min_headroom = Some(r.min_headroom.map_or(height, |h| h.min(height)));
                if height < q.agent_height {
                    r.headroom_intrusions.push(issue(
                        height,
                        q.agent_height,
                        Some(ceiling.entity),
                        "insufficient headroom",
                    ))
                }
            }
            let radius = q.foot_radius;
            let low = q.step_height + radius;
            let high = q.agent_height - radius;
            let pose =
                PhysicsPose3d::new(ground + Vec3::Y * low.min(high.max(radius)), Quat::IDENTITY);
            if let Some(body) = physics
                .cast_shape_with_predicate(
                    &Collider3d::Sphere { radius },
                    pose,
                    Vec3::Y * (high - low).max(0.0001),
                    Default::default(),
                    include,
                )
                .map_err(|e| e.to_string())?
            {
                r.body_collisions.push(issue(
                    (body.point.x - ground.x).hypot(body.point.z - ground.z),
                    radius,
                    Some(body.entity),
                    "torso sweep blocked",
                ));
            }
        }
    }
    r.pass = r.gaps.is_empty()
        && r.step_violations.is_empty()
        && r.headroom_intrusions.is_empty()
        && r.body_collisions.is_empty();
    Ok(r)
}

fn physics(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let mut data = json!({});
    let mut total = 0;
    let fixed_dt = w
        .get_resource::<nara_app::FixedTime>()
        .map(|t| t.timestep().as_secs_f64());
    #[cfg(feature = "physics-2d")]
    {
        use nara_physics2d::*;
        let physics = w.get_resource::<PhysicsWorld2d>();
        let bodies = entities(w)
            .filter(|&e| w.get::<RigidBody2d>(e).is_some())
            .count();
        let colliders = entities(w)
            .filter(|&e| {
                w.get::<Collider2d>(e).is_some() || w.get::<CompoundCollider2d>(e).is_some()
            })
            .count();
        total += bodies;
        data["2d"] = json!({
            "bodies":bodies,"colliders":colliders,
            "contacts":physics.map(|p|p.committed_contacts().len()),
            "events":w.get_resource::<nara_ecs::Messages<CollisionEvent2d>>().map(|m|m.len()),
            "gravity":physics.map(|p|p.gravity().to_array()),
            "config":{"fixed_dt":fixed_dt,"pixels_per_meter":physics.map(|p|p.pixels_per_meter())}
        });
    }
    #[cfg(feature = "physics-3d")]
    {
        use nara_physics3d::*;
        let physics = w.get_resource::<PhysicsWorld3d>();
        let bodies = entities(w)
            .filter(|&e| w.get::<RigidBody3d>(e).is_some())
            .count();
        let colliders = entities(w)
            .filter(|&e| {
                w.get::<Collider3d>(e).is_some() || w.get::<CompoundCollider3d>(e).is_some()
            })
            .count();
        total += bodies;
        data["3d"] = json!({
            "bodies":bodies,"colliders":colliders,
            "contacts":physics.map(|p|p.committed_contacts().len()),
            "events":w.get_resource::<nara_ecs::Messages<CollisionEvent3d>>().map(|m|m.len()),
            "gravity":physics.map(|p|p.gravity().to_array()),
            "config":{"fixed_dt":fixed_dt}
        });
    }
    Ok(response(q, s, total, data))
}
