use super::{view::*, *};
use nara_core::{Mat4, Vec3, ViewportRect};
use nara_ecs::Entity;
use nara_render_data::{
    Camera, CameraPresentationPoses, CameraShotOverrides, RenderLayers, RenderQualityTier,
    ShotOverride,
};

pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(ObserveView::Camera, Arc::new(camera));
    p.register_observe_view(ObserveView::Materials, Arc::new(materials));
    p.register_observe_view(ObserveView::Perf, Arc::new(perf));
    p.register_observe_view(ObserveView::Why, Arc::new(why));
}
fn camera(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    let cameras = cameras_in(w, q.filter.camera_name.as_deref());
    let items = cameras
        .iter()
        .take(q.filter.limit.unwrap_or(64))
        .map(|&(e, c)| {
            let (c,v,pose,source) = resolve_camera(w,e,c);
            json!({
                "entity":label(w,e),"name":name(w,e),"order":c.order,
                "pose_source":source,"projection":format!("{:?}",c.projection),"pipeline":format!("{:?}",c.kind()),
                "viewport":[v.physical_x,v.physical_y,v.physical_width,v.physical_height],
                "position":pose.map(|m|m.w_axis.truncate().to_array()),
                "forward":pose.map(|m|(-m.z_axis.truncate()).normalize_or_zero().to_array()),
                "clear":format!("{:?}",c.clear_color),"exposure":c.pbr().map(|p|p.exposure),
                "layers":c.render_layers.iter().collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    Ok(response(
        q,
        s,
        cameras.len(),
        items.len(),
        json!({"cameras":items}),
    ))
}
fn perf(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    let fixed = w.get_resource::<nara_app::FixedTime>();
    let real = w.get_resource::<nara_app::RealTime>();
    let data = json!({
        "entity_count":w.entities().len(),"fixed_tick":s.fixed_tick,
        "fixed_dt":fixed.map(|f|f.timestep().as_secs_f64()),
        "frame":real.map(|t|t.frame),"real_dt":real.map(|t|t.delta_seconds())
    });
    #[cfg(feature = "asset")]
    let data = {
        use nara_asset::{
            Assets,
            image::ImageAsset,
            model::{Material3dAsset, MeshAsset},
        };
        let mut data = data;
        data["residency"] = json!({
            "meshes":w.get_resource::<Assets<MeshAsset>>().map(|a|a.len()),
            "materials":w.get_resource::<Assets<Material3dAsset>>().map(|a|a.len()),
            "images":w.get_resource::<Assets<ImageAsset>>().map(|a|a.len())
        });
        data
    };
    Ok(response(q, s, 1, 1, data))
}
fn materials(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    #[cfg(any(feature = "scene", feature = "render-data-3d"))]
    let (items, n) = {
        #[cfg(all(not(feature = "scene"), feature = "render-data-3d"))]
        use nara_render_data_3d::StandardMaterial;
        #[cfg(feature = "scene")]
        use nara_scene::render_assets::StandardMaterial;
        let mut items = vec![];
        let mut n = 0;
        for e in entities(w) {
            let Some(m) = w.get::<StandardMaterial>(e) else {
                continue;
            };
            n += 1;
            if items.len() >= q.filter.limit.unwrap_or(64) {
                continue;
            }
            #[cfg(feature = "asset")]
            let material = nara_asset::AssetResolver::resolve(w, Some(&m.0)).value;
            #[cfg(not(feature = "asset"))]
            let material = m.0.inline_asset().map(AsRef::as_ref);
            let descriptor = material.map(|m| {
                let d = m.descriptor();
                json!({
                    "roughness": d.roughness,
                    "metallic": d.metallic,
                    "alpha_mode": format!("{:?}", d.alpha_mode),
                    "base_color": format!("{:?}", d.base_color)
                })
            });
            items.push(
                json!({"entity": label(w, e), "descriptor": descriptor, "loaded": material.is_some()}),
            );
        }
        (items, n)
    };
    #[cfg(not(any(feature = "scene", feature = "render-data-3d")))]
    let (items, n) = (Vec::<serde_json::Value>::new(), 0usize);
    Ok(response(
        q,
        s,
        n,
        items.len(),
        json!({
            "materials": items,
            "material_count": n,
            "quality_tier": w.get_resource::<RenderQualityTier>().map(|t| format!("{t:?}"))
        }),
    ))
}
pub(super) fn name(w: &World, e: Entity) -> String {
    #[cfg(feature = "scene")]
    if let Some(n) = w.get::<nara_scene::Name>(e) {
        return n.0.clone();
    }
    label(w, e)
}
pub(super) fn pose(w: &World, e: Entity) -> Option<Mat4> {
    if let Some(p) = w
        .get_resource::<CameraPresentationPoses>()
        .and_then(|p| p.get(e))
    {
        return Some(Mat4::from(p));
    }
    #[cfg(feature = "scene")]
    {
        use nara_scene::spatial::{GlobalTransform, Transform};
        // Before the first spatial pass a required GlobalTransform is still identity.
        if let Some(t) = w.get::<GlobalTransform>(e)
            && (t.matrix() != Mat4::IDENTITY
                || w.get::<nara_ecs::bevy_ecs::hierarchy::ChildOf>(e).is_some())
        {
            return Some(t.matrix());
        }
        if let Some(t) = w.get::<Transform>(e) {
            return Some(t.matrix());
        }
    }
    None
}
pub(super) fn cameras_in<'a>(w: &'a World, filter: Option<&str>) -> Vec<(Entity, &'a Camera)> {
    let mut list = entities(w)
        .filter_map(|e| {
            let c = w.get::<Camera>(e)?;
            (c.enabled && filter.is_none_or(|n| name(w, e) == n || label(w, e) == n))
                .then_some((e, c))
        })
        .collect::<Vec<_>>();
    list.sort_by_key(|(e, c)| (c.order, *e));
    list
}
pub(super) fn extracted_view(w: &World, e: Entity) -> Option<crate::providers::DevCameraView<'_>> {
    w.get_resource::<DevRuntimeProviders>()?
        .output
        .as_ref()?
        .camera_view(w, e)
}
pub(super) fn resolve_camera(
    w: &World,
    e: Entity,
    c: &Camera,
) -> (Camera, ViewportRect, Option<Mat4>, &'static str) {
    let viewport = extracted_view(w, e).map_or_else(|| viewport(w, c), |view| view.viewport);
    let fallback = pose(w, e);
    let source = if w
        .get_resource::<CameraPresentationPoses>()
        .is_some_and(|poses| poses.contains_pose(e))
    {
        "extracted"
    } else {
        "transform_fallback"
    };
    match w
        .get_resource::<CameraShotOverrides>()
        .and_then(|shots| shots.get(e))
        .copied()
    {
        Some(ShotOverride::Pbr {
            world_from_camera,
            projection,
            local_offset,
        }) if c.pbr().is_some() => {
            let directed = Camera { projection, ..*c };
            for (camera, base, source) in [
                (directed, Some(world_from_camera), "extracted"),
                (*c, fallback, source),
            ] {
                let Some(base) = base else { continue };
                for m in local_offset
                    .map(|offset| base * offset)
                    .into_iter()
                    .chain([base])
                {
                    if camera.mapping_3d(m, viewport).is_some() {
                        return (camera, viewport, Some(m), source);
                    }
                }
            }
        }
        Some(ShotOverride::Flat(mapping)) if c.flat().is_some() => {
            let (basis, height, zoom) = mapping.camera();
            let mut directed = *c;
            if let nara_render_data::CameraProjection::Orthographic {
                height: h, zoom: z, ..
            } = &mut directed.projection
            {
                *h = height * zoom;
                *z = zoom;
            }
            let m = Mat4::from_cols(
                basis.x_axis.truncate().extend(0.).extend(0.),
                basis.y_axis.truncate().extend(0.).extend(0.),
                nara_core::Vec4::Z,
                basis.z_axis.truncate().extend(0.).extend(1.),
            );
            return (directed, viewport, Some(m), "extracted");
        }
        _ => {}
    }
    (*c, viewport, fallback, source)
}
fn viewport(w: &World, c: &Camera) -> ViewportRect {
    let primary = w
        .get_resource::<nara_window::PrimaryWindowId>()
        .map(|p| p.0);
    let window = c
        .target
        .window_id(primary)
        .and_then(|id| {
            entities(w)
                .filter_map(|e| w.get::<nara_window::Window>(e))
                .find(|window| window.id == id)
        })
        .map(|window| {
            (
                window.resolution.physical_width,
                window.resolution.physical_height,
            )
        });
    #[cfg(feature = "asset")]
    let window = window.or_else(|| {
        let nara_render_data::RenderTarget::Image(handle) = c.target else {
            return None;
        };
        let image = w
            .get_resource::<nara_asset::Assets<nara_render_data::RenderImage2d>>()?
            .get(handle)?;
        Some((image.width, image.height))
    });
    let (width, height) = window
        .or_else(|| {
            w.get_resource::<crate::DevLaunchConfig>()
                .map(|a| (a.physical_width, a.physical_height))
        })
        .unwrap_or((1280, 720));
    c.viewport
        .or_else(|| {
            c.normalized_viewport
                .and_then(|n| n.resolve(nara_core::Extent2d { width, height }))
        })
        .unwrap_or(ViewportRect {
            physical_x: 0,
            physical_y: 0,
            physical_width: width,
            physical_height: height,
        })
}
pub(super) fn project(c: &Camera, m: Mat4, v: ViewportRect, p: Vec3) -> Option<([f32; 2], bool)> {
    #[cfg(feature = "scene")]
    if c.flat().is_some() {
        let xy = c.world_to_screen(
            p.truncate(),
            &nara_scene::spatial::GlobalTransform::from_affine(nara_core::Affine3A::from_mat4(m)),
            v,
        )?;
        return Some((
            xy.to_array(),
            xy.x >= v.physical_x as f32
                && xy.x < (v.physical_x + v.physical_width) as f32
                && xy.y >= v.physical_y as f32
                && xy.y < (v.physical_y + v.physical_height) as f32,
        ));
    }
    let ndc = c.mapping_3d(m, v)?.project(p)?;
    let screen = [
        v.physical_x as f32 + (ndc.x + 1.) * 0.5 * v.physical_width as f32,
        v.physical_y as f32 + (1. - ndc.y) * 0.5 * v.physical_height as f32,
    ];
    Some((
        screen,
        ndc.x.abs() <= 1. && ndc.y.abs() <= 1. && (0.0..=1.0).contains(&ndc.z),
    ))
}
#[cfg(any(feature = "scene", feature = "render-data-3d"))]
fn mesh_bounds(w: &World, e: Entity) -> Option<nara_core::Aabb3d> {
    #[cfg(all(not(feature = "scene"), feature = "render-data-3d"))]
    use nara_render_data_3d::Mesh3d;
    #[cfg(feature = "scene")]
    use nara_scene::render_assets::Mesh3d;
    let slot = w.get::<Mesh3d>(e)?;
    #[cfg(feature = "asset")]
    let mesh = nara_asset::AssetResolver::resolve(w, Some(&slot.0)).value?;
    #[cfg(not(feature = "asset"))]
    let mesh = slot.0.inline_asset()?;
    Some(mesh.bounds())
}
#[cfg(not(any(feature = "scene", feature = "render-data-3d")))]
fn mesh_bounds(_w: &World, _e: Entity) -> Option<nara_core::Aabb3d> {
    None
}
fn why(w: &World, q: &ObserveRequest, s: SessionSampleStamp) -> Result<ObserveResponse, String> {
    let (camera, c) = cameras_in(w, q.filter.camera_name.as_deref())
        .into_iter()
        .next()
        .ok_or("no active camera")?;
    let (c, v, m, source) = resolve_camera(w, camera, c);
    let m = m.ok_or("camera pose unavailable")?;
    let view = m.inverse();
    let mut items = vec![];
    for id in q
        .filter
        .why_targets
        .iter()
        .take(q.filter.limit.unwrap_or(128))
    {
        let e = find(w, id)?;
        let transform = pose(w, e).ok_or("target pose unavailable")?;
        let point = transform.w_axis.truncate();
        let mut reasons = vec![];
        #[cfg(feature = "scene")]
        if w.get::<nara_scene::Visibility>(e) == Some(&nara_scene::Visibility::Hidden)
            || w.get::<nara_scene::spatial::InheritedVisibility>(e)
                .is_some_and(|v| !v.get())
        {
            reasons.push("hidden")
        }
        if !c
            .render_layers
            .intersects(w.get::<RenderLayers>(e).copied().unwrap_or_default())
        {
            reasons.push("layer_mask")
        }
        let depth = -view.transform_point3(point).z;
        let (lo, hi, source) = match mesh_bounds(w, e) {
            Some(b) => (b.min(), b.max(), "mesh"),
            None => (
                Vec3::new(-0.5, -0.5, 0.),
                Vec3::new(0.5, 0.5, 0.),
                "unit_quad_estimate",
            ),
        };
        let mut min = nara_core::Vec2::splat(f32::INFINITY);
        let mut max = -min;
        let mut near = f32::INFINITY;
        let mut far = f32::NEG_INFINITY;
        for x in [lo.x, hi.x] {
            for y in [lo.y, hi.y] {
                for z in [lo.z, hi.z] {
                    let corner = transform.transform_point3(Vec3::new(x, y, z));
                    let d = -view.transform_point3(corner).z;
                    near = near.min(d);
                    far = far.max(d);
                    if let Some((xy, _)) = project(&c, m, v, corner) {
                        min = min.min(xy.into());
                        max = max.max(xy.into());
                    }
                }
            }
        }
        let rect = min
            .is_finite()
            .then_some([min.x, min.y, max.x - min.x, max.y - min.y]);
        if c.pbr().is_some() && far <= 0. {
            reasons.push("behind_camera")
        } else if c.pbr().is_some()
            && (far < c.projection.near() || c.projection.far().is_some_and(|end| near > end))
        {
            reasons.push("near_far_clip")
        } else if rect.is_none()
            || max.x < v.physical_x as f32
            || max.y < v.physical_y as f32
            || min.x >= (v.physical_x + v.physical_width) as f32
            || min.y >= (v.physical_y + v.physical_height) as f32
        {
            reasons.push("outside_frustum")
        }
        if rect.is_some_and(|r| r[2] * r[3] < 1.) {
            reasons.push("subpixel")
        }
        items.push(json!({"entity":id,"visible":reasons.is_empty(),"reasons":reasons,"screen_rect":rect,"bounds_source":source,"depth":depth}));
    }
    Ok(response(
        q,
        s,
        q.filter.why_targets.len(),
        items.len(),
        json!({"camera":name(w,camera),"pose_source":source,"items":items}),
    ))
}

#[cfg(all(test, feature = "render-data-3d"))]
mod tests {
    use super::*;
    use nara_core::Affine3A;
    use nara_render_data_3d::{Mesh3d, StandardMaterial};

    #[test]
    fn render_data_3d_without_scene_observes_inline_materials_and_mesh_bounds() {
        let mut world = World::new();
        let cam = world.spawn(Camera::pbr_3d()).id();
        let mesh = Mesh3d::from_mesh(
            nara_asset::model::MeshAsset::new(
                vec![
                    Vec3::new(-1.0, -1.0, 0.0),
                    Vec3::new(1.0, -1.0, 0.0),
                    Vec3::new(0.0, 1.0, 0.0),
                ],
                vec![0, 1, 2],
                Default::default(),
            )
            .unwrap(),
        );
        let material = StandardMaterial::matte(nara_core::Color::WHITE, 0.8);
        let target = world.spawn((mesh, material)).id();
        let mut poses = CameraPresentationPoses::default();
        poses.insert_pose(cam, Affine3A::from_translation(Vec3::new(0.0, 0.0, 5.0)));
        poses.insert_pose(target, Affine3A::IDENTITY);
        world.insert_resource(poses);

        let stamp = SessionSampleStamp::default();
        let mat_resp = materials(
            &world,
            &ObserveRequest {
                view: ObserveView::Materials,
                filter: Default::default(),
                fence: None,
                max_bytes: None,
            },
            stamp,
        )
        .unwrap();
        assert_eq!(mat_resp.data["material_count"], 1);
        assert_eq!(mat_resp.data["materials"][0]["loaded"], true);

        let why_resp = why(
            &world,
            &ObserveRequest {
                view: ObserveView::Why,
                filter: ObserveFilter {
                    why_targets: vec![label(&world, target)],
                    ..Default::default()
                },
                fence: None,
                max_bytes: None,
            },
            stamp,
        )
        .unwrap();
        assert_eq!(why_resp.data["items"][0]["bounds_source"], "mesh");
        assert_eq!(why_resp.data["items"][0]["visible"], true);
    }
}
