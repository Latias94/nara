use super::*;

// Cloud coverage uses the same start plane and extinction as surface transport.
impl From<nara_render_3d::AtmosphereLut> for AerialMedium {
    fn from(medium: nara_render_3d::AtmosphereLut) -> Self {
        let [start, end, strength, _] = medium.horizon;
        Self {
            extinction: medium.extinction,
            horizon: [start, end, strength, medium.range[0]],
        }
    }
}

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
            // Reflected cameras use the same absolute texel grid and light selection.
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

// A planar view excludes the cloud march and its temporal history. The shared
// atmosphere feature schedules just the early projection for these views.
impl VolumetricCloudsFeature3d {
    pub(crate) fn reflection_projection(&self, view: &ExtractedView) -> Option<ProjectedLightMask> {
        self.config?;
        if !self.reflections.contains(&view.id) {
            return None;
        }
        self.shadows.views.get(&view.id).copied()
    }

    pub(crate) fn reflection_mask(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        self.reflection_projection(view)?;
        Some(PooledTextureDescriptor {
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(SHADOW_EXTENT, wgpu::TextureFormat::Rgba16Float)
        })
    }
}

#[test]
fn reflection_receives_one_projected_mask_without_a_cloud_march_or_fog_grid() {
    use nara_render_3d::{AtmosphereLut, ViewMetadata};
    let mut world = World::new();
    let main = world.spawn_empty().id();
    let mirror = world.spawn(crate::PlanarReflectionGuard).id();
    world.spawn(VolumetricClouds3d {
        shadow_strength: 0.8,
        ..Default::default()
    });
    world.spawn((DirectionalLight::default(), GlobalTransform::IDENTITY));
    let mapping = |height| {
        nara_render_3d::CameraProjection::default()
            .view_mapping(
                nara_core::Mat4::from_translation(Vec3::Y * height),
                nara_render_core::ViewportRect::new(0, 0, 64, 64).unwrap(),
            )
            .unwrap()
    };
    let frame = crate::gpu::test_frame(&world, [(main, mapping(2.)), (mirror, mapping(-2.))]);
    let noise = WorldVolumeNoise::default();
    let mut clouds = VolumetricCloudsFeature3d::with_noise(noise.clone());
    let mut atmosphere = crate::VolumetricFogFeature3d::with_noise(noise);
    clouds.extract(&world, &[&frame]);
    atmosphere.extract(&world, &[&frame]);
    let mut masks = Vec::new();
    for view in frame.views() {
        let mut metadata = ViewMetadata::default();
        let mut producers = 0;
        for feature in [&clouds as &dyn RenderFeature3d, &atmosphere] {
            if feature.is_active_for_view(view)
                && feature
                    .texture_descriptor(view, crate::CLOUD_LIGHT_MASK)
                    .is_some()
            {
                producers += 1;
                feature.publish_view_metadata(view, &mut metadata);
            }
        }
        assert_eq!(producers, 1);
        masks.push(*metadata.get::<ProjectedLightMask>().unwrap());
        if view.camera_entity == mirror {
            assert!(clouds.scratch_texture(view).is_none());
            assert!(atmosphere.scratch_texture(view).is_none());
            assert!(
                atmosphere
                    .texture_descriptor(view, AtmosphereLut::TEXTURE)
                    .is_none()
            );
        }
    }
    assert_eq!(masks[0].origin_xz, masks[1].origin_xz);
    assert_eq!(masks[0].light_direction, masks[1].light_direction);
    assert_eq!(masks[1].strength, 0.8);
    let target = EffectPsoView3d {
        color_format: wgpu::TextureFormat::Rgba16Float,
        depth_format: Some(wgpu::TextureFormat::Depth32Float),
        sample_count: 1,
    };
    let recipes = |feature: &crate::VolumetricFogFeature3d| {
        let mut keys = Vec::new();
        feature.collect_pso_recipes(&target, &mut keys);
        keys
    };
    let active = recipes(&atmosphere);
    assert_eq!(active.len(), 3); // Shared noise, weather and projection.
    assert!(
        active
            .iter()
            .all(|key| key.pass == EffectPsoPassKind::Compute)
    );
    assert_eq!(
        active
            .iter()
            .filter(|key| key.owner == REFLECTION_OWNER && key.variant == SHADOW)
            .count(),
        1
    );
    let skipped = crate::gpu::test_frame(&world, [(main, mapping(2.))]);
    atmosphere.extract(&world, &[&skipped]);
    assert!(recipes(&atmosphere).is_empty());
    assert!(
        frame
            .views()
            .iter()
            .all(|view| !atmosphere.is_active_for_view(view))
    );
    atmosphere.extract(&world, &[&frame]);
    assert_eq!(recipes(&atmosphere), active);
    world
        .entity_mut(mirror)
        .insert(nara_render_data_3d::RenderDebugView3d::ClusterDensity);
    atmosphere.extract(&world, &[&frame]);
    let reflected = &frame.views()[1];
    assert!(!atmosphere.is_active_for_view(reflected));
    assert!(
        atmosphere
            .texture_descriptor(reflected, crate::CLOUD_LIGHT_MASK)
            .is_none()
    );
}
