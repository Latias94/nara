#[cfg(test)]
pub(crate) fn raster_target(vertex_buffers: u32) -> nara_render_core::gpu::PipelineTarget<'static> {
    nara_render_core::gpu::PipelineTarget::Raster {
        colors: &[wgpu::TextureFormat::Rgba16Float],
        depth: Some(wgpu::TextureFormat::Depth32Float),
        samples: 4,
        vertex_buffers,
    }
}

#[cfg(test)]
pub(crate) fn assert_visibility(shader: &str, group: u32, entries: &[wgpu::BindGroupLayoutEntry]) {
    let module = naga::front::wgsl::parse_str(shader).unwrap();
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .unwrap();
    for entry in entries {
        let mut actual = wgpu::ShaderStages::empty();
        for (index, ep) in module.entry_points.iter().enumerate() {
            let usage = info.get_entry_point(index);
            for (h, v) in module.global_variables.iter() {
                if v.binding
                    == Some(naga::ResourceBinding {
                        group,
                        binding: entry.binding,
                    })
                    && !usage[h].is_empty()
                {
                    actual |= match ep.stage {
                        naga::ShaderStage::Vertex => wgpu::ShaderStages::VERTEX,
                        naga::ShaderStage::Fragment => wgpu::ShaderStages::FRAGMENT,
                        naga::ShaderStage::Compute => wgpu::ShaderStages::COMPUTE,
                        _ => unreachable!(),
                    };
                }
            }
        }
        assert_eq!(
            actual, entry.visibility,
            "group {group} binding {}",
            entry.binding
        );
    }
}

mod extraction;
mod lighting;
mod pipeline;
mod resources;
pub(crate) mod retention;
mod volume;
pub(crate) mod volume_noise;

use nara_core::Mat3;

#[cfg(test)]
pub(crate) use extraction::test_frame;
pub(crate) use extraction::{
    ComponentQuery, Surface, SurfaceExtraction, SurfaceFrustum, camera_position, is_debug_view,
    virtual_elapsed,
};
pub(crate) use lighting::{
    CascadeUniform, ViewUniform, WorldLighting, bounded_celestial_radiance, rgb, shadow_view,
};
pub(crate) use pipeline::{
    PipelineKey, SurfacePipeline, compute_pipeline, shader_module, single_group_compute,
};
pub(crate) use resources::{
    GpuInitialization, buffer_layout, copy_uniform, fallback_descriptors, fallback_views,
    immutable_buffer, repeat_linear_sampler, sampler_entry, sampler_layout, storage_image_layout,
    texture_entry, texture_layout, uniform_buffer, uniform_entry,
};
#[cfg(test)]
pub(crate) use volume::check_volume_layouts;
pub(crate) use volume::{
    CameraDepthRange, VolumeAtmospheres, VolumeInputs, VolumePass, VolumePipelines, VolumeStage,
    VolumeView, VolumeWind, compact_extent, rebase_previous_raster_clip, volume_descriptor,
    volume_extent, volume_texture, volume_wind,
};

// A camera outside the rebased domain already reports absolute coordinates.
pub(crate) fn effective_temporal(
    view: &nara_render_3d::RenderFeature3dView<'_>,
) -> nara_render_core::gpu::ViewTemporalContext {
    let mut temporal = view.temporal;
    temporal.world_origin_offset = crate::coordinates::WorldCoordResolver::new(
        temporal.world_origin_offset,
        view.camera_origin_exempt,
    )
    .offset;
    temporal
}

pub(crate) fn camera_origin(
    world: &nara_ecs::World,
    view: &nara_render_core::ExtractedView,
    mut origin: nara_scene::spatial::WorldOriginOffset3d,
) -> nara_scene::spatial::WorldOriginOffset3d {
    let camera = world
        .get::<nara_render_3d::PbrViewInheritance>(view.camera_entity)
        .map_or(view.camera_entity, |parent| parent.camera);
    origin.accumulated_offset = crate::coordinates::WorldCoordResolver::new(
        origin.accumulated_offset,
        nara_scene::spatial::is_origin_exempt(world, camera),
    )
    .offset;
    origin
}

pub(crate) use crate::sanitize::finite;

pub(crate) fn padded_mat3(matrix: Mat3) -> [[f32; 4]; 3] {
    [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|column| column.extend(0.0).to_array())
}

pub(crate) fn grid_cell(x: u32, z: u32, stride: u32) -> [u32; 6] {
    let a = z * stride + x;
    let c = a + stride;
    [a, c, a + 1, c, c + 1, a + 1]
}

#[cfg(test)]
mod celestial_radiance_tests {
    use nara_core::Vec3;

    use super::bounded_celestial_radiance;

    #[test]
    fn sunset_hue_survives_a_weaker_white_directional_light() {
        let sunset = Vec3::new(8.0, 3.0, 1.0);
        let bounded = bounded_celestial_radiance(sunset, Vec3::splat(2.0));
        assert_eq!(bounded, Vec3::new(2.0, 0.75, 0.25));
        assert_eq!(bounded / bounded.x, sunset / sunset.x);
        assert_eq!(
            bounded_celestial_radiance(sunset, Vec3::splat(10.0)),
            sunset
        );
        assert_eq!(bounded_celestial_radiance(sunset, Vec3::ZERO), Vec3::ZERO);
        assert_eq!(
            bounded_celestial_radiance(Vec3::ZERO, Vec3::ONE),
            Vec3::ZERO
        );
    }
}

#[cfg(test)]
mod volume_view_tests {
    use nara_core::{Mat4, Vec3};
    use nara_render_3d::CameraProjection;
    use nara_render_core::ViewportRect;

    use super::rebase_previous_raster_clip;

    #[test]
    fn previous_raster_clip_preserves_jitter_across_large_world_origins() {
        let viewport = ViewportRect::new(0, 0, 128, 128).unwrap();
        let current_origin = Vec3::new(67_108_864.0, 2_048.0, -67_108_864.0);
        let previous_origin = current_origin - Vec3::splat(8.0);
        let point = Vec3::new(2.0, -3.0, -32.0);
        let jitter = Vec3::new(0.003, -0.004, 0.0);
        for projection in [
            CameraProjection::default(),
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 64.0,
                near: 0.1,
                far: 100.0,
            },
        ] {
            let stable = projection.projection_matrix(viewport).unwrap();
            let previous_raster = Mat4::from_translation(jitter) * stable;
            let rebased =
                rebase_previous_raster_clip(previous_raster, current_origin, previous_origin);
            let previous_point =
                point.as_dvec3() + current_origin.as_dvec3() - previous_origin.as_dvec3();
            let expected = previous_raster.as_dmat4() * previous_point.extend(1.0);
            let actual = rebased * point.extend(1.0);
            assert!(
                actual.abs_diff_eq(expected.as_vec4(), 1.0e-5),
                "{projection:?}: {actual:?} != {expected:?}"
            );
            let stable_clip = stable * previous_point.as_vec3().extend(1.0);
            assert!(
                (actual.truncate() / actual.w - stable_clip.truncate() / stable_clip.w)
                    .abs_diff_eq(jitter, 1.0e-6)
            );
        }
    }
}

#[cfg(test)]
#[test]
fn scene_lighting_demand_is_available_before_world_feature_extraction() {
    use crate::{
        Heightfield3dAsset, Terrain3d, TerrainFeature3d, VolumetricFogFeature3d, Water3d,
        WaterFeature3d,
    };
    use nara_core::{Mat4, Vec2, Vec3};
    use nara_ecs::World;
    use nara_render_3d::{CameraProjection, FeatureFlags, RenderFeature3d};
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::VolumetricFog3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
    let mut world = World::new();
    let active = world.spawn(RenderLayers::DEFAULT).id();
    let excluded = world.spawn(RenderLayers::layer(5)).id();
    let mapping = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 24.,
        near: 0.1,
        far: 50.,
    }
    .view_mapping(
        Mat4::from_translation(Vec3::Y * 15.) * Mat4::from_rotation_x(-std::f32::consts::FRAC_PI_2),
        nara_render_core::ViewportRect::new(0, 0, 32, 32).unwrap(),
    )
    .unwrap();
    world.spawn((
        Water3d::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    world.spawn((
        Terrain3d::new(Heightfield3dAsset::flat(4, 4, Vec2::splat(8.), 0.25).unwrap()),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    world.spawn((
        VolumetricFog3d {
            enabled: true,
            base_density: 0.1,
            ..Default::default()
        },
        RenderLayers::DEFAULT,
    ));
    let mut features: [Box<dyn RenderFeature3d>; 3] = [
        Box::new(WaterFeature3d::default()),
        Box::new(TerrainFeature3d::default()),
        Box::new(VolumetricFogFeature3d::default()),
    ];
    for cameras in [[active, excluded], [excluded, active]] {
        let frame = test_frame(&world, cameras.map(|camera| (camera, mapping)));
        for (index, feature) in features.iter_mut().enumerate() {
            feature.inspect_demand(&world, &[&frame]);
            assert!(
                feature
                    .descriptor()
                    .flags
                    .contains(FeatureFlags::SCENE_LIGHTING)
            );
            for view in frame.views() {
                assert_eq!(
                    feature.is_active_for_view(view),
                    view.camera_entity == active,
                    "feature {index}, camera {:?}",
                    view.camera_entity
                );
            }
        }
    }
}

/// Caches are disposable. Never expose partially updated entries after unwinding.
pub(crate) fn cache_lock<T: Default>(cache: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    loop {
        match cache.lock() {
            Ok(guard) => return guard,
            Err(poison) => {
                let mut guard = poison.into_inner();
                let retired = std::mem::take(&mut *guard);
                cache.clear_poison();
                drop(guard);
                drop(retired);
            }
        }
    }
}
pub(crate) fn cache_mut<T: Default>(cache: &mut std::sync::Mutex<T>) -> &mut T {
    if cache.is_poisoned() {
        cache.clear_poison();
        *cache = std::sync::Mutex::default();
    }
    cache
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The renderer calls producers serially. Transfer their state for the duration of a
/// callback so uploads, retirement callbacks and GPU destructors never run under a lock.
/// A newer checkout (including a reentrant clear) supersedes the outstanding writer.
#[derive(Default)]
pub(crate) struct CacheSlot<T>(std::sync::Mutex<(u64, T)>);
pub(crate) struct Checkout<'a, T: Default> {
    owner: &'a CacheSlot<T>,
    version: u64,
    value: T,
}
impl<T: Default> CacheSlot<T> {
    pub(crate) fn checkout(&self) -> Checkout<'_, T> {
        let mut slot = cache_lock(&self.0);
        slot.0 = slot.0.wrapping_add(1);
        Checkout {
            owner: self,
            version: slot.0,
            value: std::mem::take(&mut slot.1),
        }
    }
    pub(crate) fn clear(&self) {
        let mut old = self.checkout();
        drop(std::mem::take(&mut old.value));
    }
}
impl<T: Default> std::ops::Deref for Checkout<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T: Default> std::ops::DerefMut for Checkout<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}
impl<T: Default> Drop for Checkout<'_, T> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let mut slot = cache_lock(&self.owner.0);
            if self.version == slot.0 {
                std::mem::swap(&mut slot.1, &mut self.value);
            }
        }
    }
}
#[test]
fn clear_invalidates_outstanding_checkout() {
    let cache = CacheSlot::<Vec<u8>>::default();
    let mut state = cache.checkout();
    state.push(1);
    cache.clear();
    drop(state);
    assert!(cache.checkout().is_empty());
}

pub(crate) fn required_wind(
    field: Option<&nara_render_3d::WindField3d>,
) -> Result<&nara_render_3d::WindField3d, nara_render_core::gpu::WgpuRenderError> {
    field.ok_or(nara_render_core::gpu::WgpuRenderError::InvalidTarget(
        "missing view wind field",
    ))
}

#[test]
fn missing_wind_is_a_typed_error() {
    assert!(matches!(
        required_wind(None),
        Err(nara_render_core::gpu::WgpuRenderError::InvalidTarget(
            "missing view wind field"
        ))
    ));
}
