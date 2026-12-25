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
    use super::camera_why::{cameras_in, name, pose, project, resolve_camera};
    use nara_core::Vec3;
    use nara_dev_protocol::spatial_eval::*;
    let (camera, c) = cameras_in(w, q.camera_name.as_deref())
        .into_iter()
        .find(|(_, c)| c.pbr().is_some())
        .ok_or("no active 3D camera")?;
    let (c, viewport, m, _) = resolve_camera(w, camera, c);
    let m = m.ok_or("camera pose unavailable")?;
    let height = viewport.physical_height as f32;
    let mapping = c
        .mapping_3d(m, viewport)
        .ok_or("invalid camera projection")?;
    let target = find(w, &q.target_entity)?;
    let base = pose(w, target)
        .ok_or("missing target pose")?
        .w_axis
        .truncate();
    let axis = Vec3::Y * q.target_height;
    let sample = |entity, point: Vec3, tag: &str| -> Result<SightlinePointSample, String> {
        let projected = project(&c, m, viewport, point);
        let in_frustum = projected.is_some_and(|p| p.1);
        let blocker = if in_frustum {
            let ndc = mapping.project(point).ok_or("invalid target projection")?;
            let (ray, far) = mapping
                .ray_range(ndc.truncate())
                .ok_or("invalid sightline ray")?;
            let distance = (point - ray.origin()).dot(ray.direction()) - SIGHTLINE_TARGET_EPSILON;
            if distance > 0. {
                raycast(
                    w,
                    camera,
                    ray,
                    distance.min(far.unwrap_or(f32::MAX)),
                    Some(entity),
                )?
            } else {
                None
            }
        } else {
            None
        };
        Ok(SightlinePointSample {
            label: tag.into(),
            world_pos: point.to_array(),
            screen_pos: projected.map(|p| p.0),
            in_frustum,
            clear: sightline_is_clear(in_frustum, blocker.is_some()),
            blocker_entity: blocker.map(|(e, _, _)| label(w, e)),
            blocker_distance: blocker.map(|(_, d, _)| d),
        })
    };
    let body_points = BODY_SAMPLE_FRACTIONS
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
    let bounds = project(&c, m, viewport, base).zip(project(&c, m, viewport, base + axis));
    let hero_px_actual = bounds.map_or(0., |((a, _), (b, _))| (a[1] - b[1]).abs());
    let screen_rect = bounds.and_then(|((a, _), (b, _))| sightline_screen_rect(&[a, b]));
    let (all_clear, any_clear) = summarize_body_sightlines(&body_points);
    Ok(SightlineReport {
        camera_name: name(w, camera),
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
#[cfg(all(
    feature = "render-data",
    any(feature = "physics-3d", feature = "picking-3d")
))]
type RayHit = (nara_ecs::Entity, f32, Option<(usize, u64)>);
#[cfg(all(
    feature = "render-data",
    any(feature = "physics-3d", feature = "picking-3d")
))]
fn raycast(
    w: &World,
    camera: nara_ecs::Entity,
    ray: nara_core::Ray3d,
    max: f32,
    occlusion_target: Option<nara_ecs::Entity>,
) -> Result<Option<RayHit>, String> {
    let eye = ray.origin();
    let direction = ray.direction();
    let layers = w
        .get::<nara_render_data::Camera>(camera)
        .ok_or("missing camera")?
        .render_layers;
    let visible = |e| {
        #[cfg(feature = "scene")]
        if w.get::<nara_scene::Visibility>(e) == Some(&nara_scene::Visibility::Hidden)
            || w.get::<nara_scene::spatial::InheritedVisibility>(e)
                .is_some_and(|v| !v.get())
        {
            return false;
        }
        e != occlusion_target.unwrap_or(camera)
            && w.entities().contains_spawned(e)
            && w.get::<nara_render_data::RenderLayers>(e)
                .is_none_or(|l| layers.intersects(*l))
    };
    let mut nearest: Option<RayHit> = None;
    let mut available = false;
    #[cfg(feature = "physics-3d")]
    if let Some(physics) = w.get_resource::<nara_physics3d::PhysicsWorld3d>() {
        available = true;
        nearest = physics
            .cast_ray_with_predicate(eye, direction, max, Default::default(), visible)
            .map_err(|e| e.to_string())?
            .map(|h| (h.entity, h.distance, None));
    }
    #[cfg(feature = "picking-3d")]
    {
        if let Some(sprites) = w.get_resource::<nara_render_data_3d::Sprite3dPickSnapshot>() {
            available = true;
            let view = super::camera_why::extracted_view(w, camera)
                .map(|v| {
                    v.id.downcast_ref()
                        .copied()
                        .ok_or("invalid camera view identity")
                })
                .transpose()?;
            for sprite in sprites.quads_for_view(view) {
                if visible(sprite.entity)
                    && layers.intersects(sprite.render_layers)
                    && let Some(hit) = sprite.intersect_ray(ray, max)
                    && hit.distance <= nearest.map_or(max, |(_, d, _)| d)
                {
                    nearest = Some((sprite.entity, hit.distance, None));
                }
            }
        }
        let cast_multi = if occlusion_target.is_some() {
            nara_picking::picking3d::cast_multi_mesh_occluder_3d
        } else {
            nara_picking::picking3d::cast_multi_mesh_3d
        };
        for e in entities(w) {
            if let Some(multi) = w.get::<nara_render_data_3d::MultiMesh3d>(e) {
                available = true;
                if visible(e)
                    && layers.intersects(
                        w.get::<nara_render_data::RenderLayers>(e)
                            .copied()
                            .unwrap_or(multi.layers.into()),
                    )
                    && let Some(pose) = super::camera_why::pose(w, e)
                    && let Some(hit) = cast_multi(
                        w,
                        e,
                        nara_core::Affine3A::from_mat4(pose),
                        ray,
                        nearest.map_or(max, |h| h.1),
                    )
                {
                    nearest = Some((
                        e,
                        hit.distance,
                        hit.instance_index.zip(hit.instance_revision),
                    ));
                }
            }
            let Some(slot) = w.get::<nara_render_data_3d::Mesh3d>(e) else {
                continue;
            };
            available = true;
            if !visible(e)
                || !layers.intersects(
                    w.get::<nara_render_data::RenderLayers>(e)
                        .copied()
                        .unwrap_or_default(),
                )
            {
                continue;
            }
            #[cfg(feature = "asset")]
            let mesh = nara_asset::AssetResolver::resolve(w, Some(&slot.0)).value;
            #[cfg(not(feature = "asset"))]
            let mesh = slot.0.inline_asset().map(AsRef::as_ref);
            let (Some(mesh), Some(pose)) = (mesh, super::camera_why::pose(w, e)) else {
                continue;
            };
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
                if distance >= 0. && distance <= nearest.map_or(max, |(_, d, _)| d) {
                    nearest = Some((e, distance, None));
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
        use super::camera_why::{cameras_in, resolve_camera};
        for (camera, c) in cameras_in(w, q.filter.camera_name.as_deref())
            .into_iter()
            .rev()
        {
            let (c, v, m, _) = resolve_camera(w, camera, c);
            let x = pos[0] - v.physical_x as f32;
            let y = pos[1] - v.physical_y as f32;
            if !(0.0..v.physical_width as f32).contains(&x)
                || !(0.0..v.physical_height as f32).contains(&y)
            {
                continue;
            }
            let m = m.ok_or("camera pose unavailable")?;
            #[cfg(all(feature = "picking-2d", feature = "scene"))]
            if c.flat().is_some() {
                let point = c
                    .screen_to_world(
                        pos.into(),
                        &nara_scene::spatial::GlobalTransform::from_affine(
                            nara_core::Affine3A::from_mat4(m),
                        ),
                        v,
                    )
                    .ok_or("invalid 2D camera mapping")?;
                let Some(e) = nara_picking::pick_2d(w, point, c.render_layers) else {
                    continue;
                };
                hits.push(json!({"dimension":2,"entity":label(w,e),"camera":label(w,camera),"position":pos}));
            }
            #[cfg(feature = "picking-3d")]
            if c.pbr().is_some() {
                let clip = nara_core::Vec2::new(
                    2. * x / v.physical_width as f32 - 1.,
                    1. - 2. * y / v.physical_height as f32,
                );
                let (ray, far) = c
                    .mapping_3d(m, v)
                    .and_then(|mapping| mapping.ray_range(clip))
                    .ok_or("invalid camera ray")?;
                let Some((e, distance, instance)) =
                    raycast(w, camera, ray, far.unwrap_or(f32::MAX), None)?
                else {
                    continue;
                };
                let hit = json!({"dimension":3,"entity":label(w,e),"camera":label(w,camera),"distance":distance,"position":pos});
                hits.push(addressed(w, s, e, instance, hit)?);
            }
        }
        let total = hits.len();
        hits.truncate(q.filter.limit.unwrap_or(32));
        return Ok(response(q, s, total, hits.len(), json!({"hits":hits})));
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
                let hit = json!({
                    "dimension": 3,
                    "entity": label(w, pick.hit.entity),
                    "camera": label(w, pick.camera),
                    "position": pos,
                    "event": format!("{event:?}").split('(').next(),
                });
                let instance = pick.hit.instance_index.zip(pick.hit.instance_revision);
                hits.push(addressed(w, s, pick.hit.entity, instance, hit)?);
            }
        }
    }
    let n = hits.len();
    hits.reverse();
    hits.truncate(q.filter.limit.unwrap_or(32));
    Ok(response(
        q,
        s,
        n,
        hits.len(),
        json!({"recent_pointer_events":hits}),
    ))
}

#[cfg(feature = "picking-3d")]
fn addressed(
    w: &World,
    s: SessionSampleStamp,
    e: nara_ecs::Entity,
    instance: Option<(usize, u64)>,
    hit: Value,
) -> Result<Value, String> {
    #[cfg(not(feature = "scene"))]
    let _ = (w, s, e, instance);
    #[cfg(feature = "scene")]
    if let Some((index, revision)) = instance
        && let Some(address) = w
            .get_resource::<nara_scene::SceneManager>()
            .and_then(|m| m.address_of(w, e))
    {
        let mut hit = hit;
        hit["instance_address"] = json!(MultiMeshInstanceAddress {
            session_epoch: s.session_epoch,
            scene_instance: address.instance.raw(),
            entity_uuid: address.entity.to_string(),
            instance_index: u32::try_from(index).map_err(|_| "instance index overflow")?,
            instance_revision: revision,
        });
        return Ok(hit);
    }
    Ok(hit)
}
