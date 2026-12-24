use super::{view::*, *};
pub(super) fn install(p: &mut DevRuntimeProviders) {
    #[cfg(any(feature = "picking-2d", feature = "picking-3d"))]
    p.register_observe_view(ObserveView::Pick, Arc::new(pick));
    #[cfg(any(
        feature = "picking-3d",
        all(feature = "render-data", feature = "physics-3d")
    ))]
    p.register_observe_view(
        ObserveView::Sightline,
        Arc::new(|w, q, s| {
            let query = q.filter.sightline.as_ref().ok_or("sightline required")?;
            query.validate()?;
            #[cfg(feature = "render-data")]
            {
                let report = sightline(w, query)?;
                Ok(response(
                    q,
                    s,
                    report.body_points.len() + report.landmarks.len(),
                    json!(report),
                ))
            }
            #[cfg(not(feature = "render-data"))]
            {
                let _ = (w, s);
                Err("camera access requires render-data".into())
            }
        }),
    );
}
#[cfg(all(
    feature = "render-data",
    any(feature = "physics-3d", feature = "picking-3d")
))]
fn sightline(w: &World, q: &SightlineQuery) -> Result<SightlineReport, String> {
    use super::camera_why::{cameras_in, name, pose, project, viewport};
    use nara_core::Vec3;
    let (camera, c) = cameras_in(w, q.camera_name.as_deref())
        .into_iter()
        .find(|(_, c)| c.pbr().is_some())
        .ok_or("no active 3D camera")?;
    let m = pose(w, camera).ok_or("camera pose unavailable")?;
    let viewport = viewport(w, c);
    let height = viewport.physical_height as f32;
    if c.mapping_3d(m, viewport).is_none() {
        return Err("invalid camera projection".into());
    }
    let target = find(w, &q.target_entity)?;
    let base = pose(w, target)
        .ok_or("missing target pose")?
        .w_axis
        .truncate();
    let axis = Vec3::Y * q.target_height;
    let eye = m.w_axis.truncate();
    let sample = |entity, point: Vec3, tag: &str| -> Result<SightlinePointSample, String> {
        let projected = project(c, m, viewport, point);
        let delta = point - eye;
        let distance = delta.length();
        let blocker = if distance > 0.05 {
            raycast(w, eye, delta / distance, distance - 0.05, entity)?
        } else {
            None
        };
        Ok(SightlinePointSample {
            label: tag.into(),
            world_pos: point.to_array(),
            screen_pos: projected.map(|p| p.0),
            in_frustum: projected.is_some_and(|p| p.1),
            clear: blocker.is_none(),
            blocker_entity: blocker.map(|(e, _)| label(w, e)),
            blocker_distance: blocker.map(|(_, d)| d),
        })
    };
    let body_points = [("feet", 0.15), ("waist", 0.5), ("head", 0.9)]
        .into_iter()
        .map(|(tag, y)| sample(target, base + axis * y, tag))
        .collect::<Result<Vec<_>, _>>()?;
    let landmarks = q
        .landmark_entities
        .iter()
        .map(|id| {
            let e = find(w, id)?;
            let p = sample(
                e,
                pose(w, e).ok_or("missing landmark pose")?.w_axis.truncate(),
                id,
            )?;
            Ok(LandmarkSightline {
                entity: id.clone(),
                in_frustum: p.in_frustum,
                clear: p.clear,
                screen_pos: p.screen_pos,
                blocker_entity: p.blocker_entity,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let bounds = project(c, m, viewport, base).zip(project(c, m, viewport, base + axis));
    let hero_px_actual = bounds.map_or(0., |((a, _), (b, _))| (a[1] - b[1]).abs());
    let screen_rect = bounds.map(|((a, _), (b, _))| {
        let radius = hero_px_actual * 0.15;
        [
            a[0].min(b[0]) - radius,
            a[1].min(b[1]),
            (a[0] - b[0]).abs() + radius * 2.,
            hero_px_actual,
        ]
    });
    let visible = |p: &SightlinePointSample| p.in_frustum && p.clear;
    Ok(SightlineReport {
        camera_name: name(w, camera),
        target_entity: q.target_entity.clone(),
        target_in_frustum: body_points.iter().any(|p| p.in_frustum),
        viewport_height_px: height,
        hero_px_actual,
        hero_px_720p: hero_px_actual * q.reference_height_px / height,
        screen_rect,
        all_clear: body_points.iter().all(visible),
        any_clear: body_points.iter().any(visible),
        body_points,
        landmarks,
    })
}
#[cfg(all(
    feature = "render-data",
    any(feature = "physics-3d", feature = "picking-3d")
))]
fn raycast(
    w: &World,
    eye: nara_core::Vec3,
    direction: nara_core::Vec3,
    max: f32,
    exclude: nara_ecs::Entity,
) -> Result<Option<(nara_ecs::Entity, f32)>, String> {
    let mut nearest = None;
    let mut available = false;
    #[cfg(feature = "physics-3d")]
    if let Some(physics) = w.get_resource::<nara_physics3d::PhysicsWorld3d>() {
        available = true;
        nearest = physics
            .cast_ray_with_predicate(eye, direction, max, Default::default(), |e| e != exclude)
            .map_err(|e| e.to_string())?
            .filter(|h| h.distance < max)
            .map(|h| (h.entity, h.distance));
    }
    #[cfg(feature = "picking-3d")]
    {
        let ray = nara_core::Ray3d::new(eye, direction).ok_or("invalid ray")?;
        if let Some(sprites) = w.get_resource::<nara_render_data::Sprite3dPickSnapshot>() {
            available = true;
            for sprite in sprites.quads_for_view(None) {
                if sprite.entity != exclude
                    && let Some(hit) = sprite.intersect_ray(ray, max)
                    && hit.distance < nearest.map_or(max, |(_, d)| d)
                {
                    nearest = Some((sprite.entity, hit.distance));
                }
            }
        }
        for e in entities(w).filter(|&e| e != exclude) {
            let Some(slot) = w.get::<nara_render_data::Mesh3d>(e) else {
                continue;
            };
            #[cfg(feature = "asset")]
            let mesh = nara_asset::AssetResolver::resolve(w, Some(&slot.0)).value;
            #[cfg(not(feature = "asset"))]
            let mesh = slot.0.inline_asset().map(AsRef::as_ref);
            let (Some(mesh), Some(pose)) = (mesh, super::camera_why::pose(w, e)) else {
                continue;
            };
            available = true;
            // Keep the transformed direction unnormalised to retain world-space distances.
            let inverse = pose.inverse();
            let origin = inverse.transform_point3(eye);
            let dir = inverse.transform_vector3(direction);
            if nara_core::Ray3d::new(origin, dir)
                .and_then(|local| mesh.bounds().intersect_ray(local))
                .is_none()
            {
                continue;
            }
            let vertices = mesh.positions();
            for triangle in mesh.draw_triangles() {
                let [a, b, c] = triangle.map(|i| vertices[i as usize]);
                let ab = b - a;
                let ac = c - a;
                let p = dir.cross(ac);
                let det = ab.dot(p);
                if det.abs() < 1e-8 {
                    continue;
                }
                let delta = origin - a;
                let u = delta.dot(p) / det;
                if !(0.0..=1.0).contains(&u) {
                    continue;
                }
                let q = delta.cross(ab);
                let v = dir.dot(q) / det;
                if v < 0. || u + v > 1. {
                    continue;
                }
                let distance = ac.dot(q) / det;
                if distance >= 0. && distance < nearest.map_or(max, |(_, d)| d) {
                    nearest = Some((e, distance));
                }
            }
        }
    }
    if !available {
        return Err("no occlusion geometry provider".into());
    }
    Ok(nearest)
}

#[cfg(any(feature = "picking-2d", feature = "picking-3d"))]
fn pick(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    let mut hits = vec![];
    #[cfg(all(
        feature = "render-data",
        any(feature = "picking-3d", all(feature = "picking-2d", feature = "scene"))
    ))]
    if let Some(pos) = q.filter.pick_screen_pos {
        use super::camera_why::{cameras_in, pose, viewport};
        for (camera, c) in cameras_in(w, q.filter.camera_name.as_deref())
            .into_iter()
            .rev()
        {
            let Some(m) = pose(w, camera) else { continue };
            let v = viewport(w, c);
            #[cfg(all(feature = "picking-2d", feature = "scene"))]
            if c.flat().is_some()
                && let Some(point) = c.screen_to_world(
                    pos.into(),
                    &nara_scene::spatial::GlobalTransform::from_affine(
                        nara_core::Affine3A::from_mat4(m),
                    ),
                    v,
                )
                && let Some(e) = nara_picking::pick_2d(w, point, c.render_layers)
            {
                hits.push(json!({"dimension":2,"entity":label(w,e),"camera":label(w,camera),"position":pos}));
            }
            #[cfg(feature = "picking-3d")]
            if c.pbr().is_some()
                && let Some(ray) = c.viewport_to_ray(m, v, pos.into())
                && let Ok(Some((e, distance))) = raycast(
                    w,
                    ray.origin(),
                    ray.direction(),
                    c.projection.far().unwrap_or(1e6),
                    camera,
                )
            {
                hits.push(json!({"dimension":3,"entity":label(w,e),"camera":label(w,camera),"distance":distance,"position":pos}));
            }
        }
        return Ok(response(q, s, hits.len(), json!({"hits":hits})));
    }
    #[cfg(feature = "picking-2d")]
    if let Some(messages) = w.get_resource::<nara_ecs::Messages<nara_picking::PointerPickEvent2d>>()
    {
        for event in messages.get_cursor().read(messages) {
            let pick = event.pick();
            let pos = pick.logical_position.to_array();
            if q.filter.pick_screen_pos.is_none_or(|p| p == pos) {
                hits.push(json!({"dimension":2,"entity":label(w,pick.hit.entity),"camera":label(w,pick.camera),
        "position":pos,"event":format!("{event:?}").split('(').next()}))
            }
        }
    }
    #[cfg(feature = "picking-3d")]
    if let Some(messages) = w.get_resource::<nara_ecs::Messages<nara_picking::PointerPickEvent3d>>()
    {
        for event in messages.get_cursor().read(messages) {
            let pick = event.pick();
            let pos = pick.logical_position.to_array();
            if q.filter.pick_screen_pos.is_none_or(|p| p == pos) {
                hits.push(json!({"dimension":3,"entity":label(w,pick.hit.entity),"camera":label(w,pick.camera),
        "position":pos,"event":format!("{event:?}").split('(').next()}))
            }
        }
    }
    let n = hits.len();
    hits.reverse();
    hits.truncate(q.filter.limit.unwrap_or(32));
    Ok(response(q, s, n, json!({"recent_pointer_events":hits})))
}
