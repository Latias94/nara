use super::*;

type DirectionalQuery = (
    EntityRef<'static>,
    &'static DirectionalLight,
    &'static GlobalTransform,
);

/// Captures the cloud shadow producer before the graph plans its shared texture receivers.
#[derive(Default)]
pub(super) struct CloudShadowProjections {
    pub(super) query: Option<(WorldId, QueryState<DirectionalQuery>)>,
    pub(super) views: HashMap<RenderViewId, ProjectedLightMask>,
}

impl CloudShadowProjections {
    pub(super) fn capture(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        origin: WorldOriginOffset3d,
        clouds: Option<VolumetricClouds3d>,
    ) {
        self.views.clear();
        let Some(clouds) = clouds.filter(|clouds| clouds.shadow_strength > 0.0) else {
            return;
        };
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        for view in frames.iter().flat_map(|frame| frame.views()) {
            if world
                .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                continue;
            }
            let Some(eye) = camera_position(world, view) else {
                continue;
            };
            let mask = nara_render_3d::ViewVisibility::capture(world, view);
            let direction = self
                .query
                .as_ref()
                .into_iter()
                .flat_map(|(_, query)| query.iter_manual(world))
                .filter_map(|(entity, light, transform)| {
                    if entity
                        .get::<InheritedVisibility>()
                        .is_some_and(|visibility| !visibility.get())
                        || !mask.sees(
                            entity.id(),
                            entity.get::<RenderLayers>().copied().unwrap_or_default(),
                        )
                        || !light.intensity.is_finite()
                        || light.intensity <= 0.0
                    {
                        return None;
                    }
                    let radiance = Vec3::new(light.color.r, light.color.g, light.color.b)
                        .max(Vec3::ZERO)
                        * light.intensity;
                    if !radiance.is_finite() || radiance.max_element() <= 0.0 {
                        return None;
                    }
                    let direction = world
                        .get_resource::<nara_render_data::CameraPresentationPoses>()
                        .map_or_else(
                            || transform.affine(),
                            |poses| poses.resolve(entity.id(), transform),
                        )
                        .transform_vector3(Vec3::NEG_Z)
                        .try_normalize()?;
                    // Match CSM selection. If no light requests CSM, project the dominant light.
                    Some(((!light.shadows_enabled, entity.id().to_bits()), direction))
                })
                .min_by_key(|(key, _)| *key)
                .map_or(Vec3::ZERO, |(_, direction)| direction);
            let origin = crate::gpu::camera_origin(world, view, origin);
            let [x, _, z] = origin.local_to_world_f64(eye);
            let [offset_x, _, offset_z] = origin.accumulated_offset;
            let texel = f64::from(clouds.shadow_extent) / f64::from(SHADOW_SIZE);
            let corner = |coordinate: f64, offset| {
                ((coordinate / texel).round() * texel
                    - offset
                    - f64::from(clouds.shadow_extent) * 0.5) as f32
            };
            self.views.insert(
                view.id,
                ProjectedLightMask {
                    texture: crate::CLOUD_LIGHT_MASK,
                    origin_xz: Vec2::new(corner(x, offset_x), corner(z, offset_z)),
                    inv_extent: clouds.shadow_extent.recip(),
                    strength: clouds.shadow_strength,
                    // ProjectedLightMask and stock PBR lights both encode direction of travel.
                    light_direction: direction,
                },
            );
        }
    }
}
