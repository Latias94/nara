use super::*;
#[derive(Clone, Copy, Debug)]
pub struct PlanarReflectionView3d {
    pub view: ExtractedView,
    pub target: RenderImagePacket,
    pub dependency: RenderTargetDependency,
    pub layers: RenderLayers,
    pub world_from_camera: Mat4,
    pub projection: Mat4,
    pub exposure_ev: f32,
}

#[derive(Debug, Error)]
pub enum PlanarReflectionError {
    #[error("planar reflection cameras cannot produce another planar reflection")]
    Recursion,
    #[error("planar reflection requires a dedicated camera and image target")]
    Feedback,
    #[error("the persistent planar reflection camera is missing")]
    MissingCamera,
    #[error("planar reflection requires a 3D view with separate camera and projection matrices")]
    InvalidView,
    #[error("the water plane or its intersection with the reflected frustum is degenerate")]
    InvalidPlane,
    #[error("failed to allocate planar reflection image or view identity")]
    TargetAllocation,
}

/// Mirrors a captured camera and clips the reflection to the water plane in reverse-Z.
/// The center ray must cross the plane in front of the reflected eye. An oblique far
/// plane can shorten the reflection frustum near its edges.
pub fn plan_planar_reflection_view(
    world: &World,
    main: &ExtractedView,
    rig: &WaterPlanarReflectionRig3d,
) -> Result<PlanarReflectionView3d, PlanarReflectionError> {
    if world
        .get::<PlanarReflectionGuard>(main.camera_entity)
        .is_some()
    {
        return Err(PlanarReflectionError::Recursion);
    }
    let target = RenderTarget::Image(rig.target.image());
    if main.camera_entity == rig.camera_entity || main.target == target || main.id == rig.view_id {
        return Err(PlanarReflectionError::Feedback);
    }
    let mapping = main
        .mapping_3d()
        .ok_or(PlanarReflectionError::InvalidView)?;
    let eye = mapping
        .camera_world_position()
        .ok_or(PlanarReflectionError::InvalidView)?;
    let basis = mapping
        .world_to_view_normal_matrix()
        .ok_or(PlanarReflectionError::InvalidView)?
        .transpose();
    let main_projection = mapping
        .view_to_clip_matrix()
        .ok_or(PlanarReflectionError::InvalidView)?;
    let normal = rig
        .plane_normal
        .as_dvec3()
        .try_normalize()
        .ok_or(PlanarReflectionError::InvalidPlane)?;
    let height = (eye.as_dvec3() - rig.plane_origin.as_dvec3()).dot(normal);
    if !height.is_finite() || height <= 1e-5 {
        return Err(PlanarReflectionError::InvalidPlane);
    }
    let reflect = |axis: Vec3| {
        let axis = axis.as_dvec3();
        (axis - 2.0 * axis.dot(normal) * normal)
            .as_vec3()
            .extend(0.0)
    };
    // Flipping local X restores the camera's handedness and preserves mesh winding.
    // WaterPlanarReflection samples this producer with the inverse X flip.
    let world_from_camera = Mat4::from_cols(
        reflect(-basis.x_axis),
        reflect(basis.y_axis),
        reflect(basis.z_axis),
        (eye.as_dvec3() - 2.0 * height * normal)
            .as_vec3()
            .extend(1.0),
    );
    let x_flip = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let projection = x_flip * main_projection * x_flip;
    let normal = normal.as_vec3().extend(0.0);
    let plane = (world_from_camera.transpose() * normal)
        .truncate()
        .extend(-height as f32);
    // A far corner can cross the plane even if the original orthographic center ray
    // points away from it. Validate the ray before replacing the depth row.
    if projection.row(3).truncate() == Vec3::ZERO {
        let inverse = projection.inverse();
        let near = inverse.project_point3(Vec3::Z);
        let far = inverse.project_point3(Vec3::ZERO);
        let direction = (far - near).normalize_or_zero();
        let denominator = plane.truncate().dot(direction);
        let distance = -plane.dot(near.extend(1.0)) / denominator;
        let hit = near.dot(direction) + distance;
        if !(denominator > 1e-6
            && hit.is_finite()
            && hit > 1e-5
            && distance >= 0.0
            && distance < (far - near).length())
        {
            return Err(PlanarReflectionError::InvalidPlane);
        }
    }
    let clip_plane = projection.inverse().transpose() * plane;
    let intersection = clip_plane.dot(Vec4::new(
        clip_plane.x.signum(),
        clip_plane.y.signum(),
        0.0,
        1.0,
    ));
    if !intersection.is_finite() || intersection <= 1e-6 {
        return Err(PlanarReflectionError::InvalidPlane);
    }
    // Reverse-Z's near inequality is w - z >= 0. Scale it so the opposite
    // far corner (z = 0) stays on the modified far plane, even at infinity.
    let clipped = |scale: f32| {
        let row = projection.row(3) - plane / scale;
        let mut projection = projection;
        projection.x_axis.z = row.x;
        projection.y_axis.z = row.y;
        projection.z_axis.z = row.z;
        projection.w_axis.z = row.w;
        let mapping = ViewMapping3d::from_camera(world_from_camera, projection)?;
        mapping.ray(nara_core::Vec2::ZERO)?;
        Some((projection, mapping))
    };
    // The stock camera requires a forward center-ray interval. For grazing frusta the
    // opposite corner can send that ray's far endpoint behind the eye. In that case
    // anchor the oblique far plane at the original far center (just inside when infinite).
    let (projection, mapping) = clipped(intersection)
        .or_else(|| {
            if clip_plane.w > 1e-6 {
                clipped(0.9999 * clip_plane.w)
            } else {
                None
            }
        })
        .ok_or(PlanarReflectionError::InvalidPlane)?;
    let viewport =
        ViewportRect::from_extent(rig.target.extent()).ok_or(PlanarReflectionError::InvalidView)?;
    let layers = RenderLayers::from_mask(main.view_layers);
    let layers = RenderLayers::from_bits(layers.bits() & !rig.reflection_layer_exclude.bits());
    let exposure_ev = world
        .get::<Camera>(main.camera_entity)
        .and_then(Camera::pbr)
        .map_or(0.0, |camera| camera.exposure);
    Ok(PlanarReflectionView3d {
        view: ExtractedView::from_camera(
            rig.view_id,
            rig.camera_entity,
            layers.mask(),
            target,
            viewport,
            mapping,
            0,
            Some(Color::TRANSPARENT),
        ),
        target: rig.target.with_hdr().with_post_process_mode(
            if world
                .get::<nara_render_3d::TemporalUpscaler>(rig.camera_entity)
                .is_some()
            {
                PostProcessMode::ReconstructOnly
            } else {
                PostProcessMode::Disabled
            },
        ),
        dependency: RenderTargetDependency {
            producer: rig.target.image(),
            consumer: main.target,
        },
        layers,
        world_from_camera,
        projection,
        exposure_ev: if exposure_ev.is_finite() {
            exposure_ev.clamp(-32.0, 32.0)
        } else {
            0.0
        },
    })
}
