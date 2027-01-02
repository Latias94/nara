use crate::gpu::{GpuResult, Required};
use nara_render_core::gpu::GpuAllocationId;
use std::{collections::HashMap, mem::size_of, num::NonZeroU64, ops::Range};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3, Vec4};
use nara_pbr_shader::{CLOUD_SHADOW_BINDING, WIND_NOISE_BINDING, WIND_SAMPLER_BINDING};
use nara_render_core::{
    RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{
        BindGroupKind, RenderPassContext, WgpuRenderError, binding, buffer_binding,
        sampler_binding, texture_binding,
    },
};
use nara_scene::spatial::Frustum;

use crate::render_feature::ShadowProjection;

use super::{
    batch::ViewDraws,
    clusters::{ClusterInput, ClusterLists, GpuClusterLists, RelativeGrid},
    fog::froxel_lut_entry,
    ibl::{IblBindings, IblRenderer, ProbeBinding},
    lighting::{LightData, ViewLights},
    lightmap::LightmapCache,
    local_shadows::{AtlasLayout, LocalShadows, MAX_TILES, TileData},
    material::{ImageBindings, SurfaceData},
    pipeline::{PbrViewLayoutKey, PbrViewPass, Pipelines},
    scene::{Background, Scene},
    shadows::CASCADE_COUNT,
};

pub(super) mod decals;
mod geometry;
mod instance_buffer;
pub(super) use geometry::GeometryBindings;
pub(super) use instance_buffer::InstanceStreams;

/// Keep CPU pose data intact for bounds and motion snapshots. Only the GPU
/// mirror skips deformation, including uploads initiated by reflection probes.
#[derive(Default)]
pub(super) struct InstanceBuffer {
    inner: instance_buffer::InstanceBuffer,
    baked: std::collections::BTreeSet<usize>,
    saved: Vec<super::instances::DrawData>,
    probe_rest: std::collections::HashSet<usize>,
}

impl InstanceBuffer {
    pub(super) fn set_baked(
        &mut self,
        table: &mut super::instances::InstanceTable,
        slots: std::collections::BTreeSet<usize>,
    ) {
        table.dirty.extend(
            self.baked
                .symmetric_difference(&slots)
                .copied()
                .filter(|&i| i < table.data.len()),
        );
        self.baked = slots;
    }

    pub(super) fn probe_uses_rest(&self, slot: usize) -> bool {
        self.probe_rest.contains(&slot)
    }

    // Probe faces have private instance remaps. A face can batch morph-only hosts
    // with different weights. Keep those hosts on vertex replay in the probe only.
    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        table: &mut super::instances::InstanceTable,
    ) -> GpuResult<InstanceStreams> {
        let mut streams = self.upload_camera(context, table)?.clone();
        self.probe_rest.clear();
        if self.baked.is_empty() {
            return Ok(streams);
        }
        let mut seen = std::collections::HashSet::new();
        let mut shared = std::collections::HashSet::new();
        for draw in &table.draws {
            if draw.mesh.0.attributes().skin.is_none()
                && !draw.mesh.0.morph_targets().is_empty()
                && !seen.insert(&draw.mesh)
            {
                shared.insert(&draw.mesh);
            }
        }
        self.probe_rest.extend(
            self.baked
                .iter()
                .copied()
                .filter(|&slot| shared.contains(&table.draws[slot].mesh)),
        );
        if !self.probe_rest.is_empty() {
            let mut probe = table.data.clone();
            for &slot in &self.baked {
                if !self.probe_uses_rest(slot) {
                    probe[slot].bake_deformation();
                }
            }
            let (draws, residency) = context.upload_buffer_with_allocation(
                "nara_probe_draws",
                wgpu::BufferUsages::STORAGE,
                bytemuck::cast_slice(&probe),
            )?;
            streams.draws = draws;
            streams.probe_residency = Some(residency);
        }
        Ok(streams)
    }

    pub(super) fn upload_camera(
        &mut self,
        context: &mut RenderPassContext<'_>,
        table: &mut super::instances::InstanceTable,
    ) -> GpuResult<&InstanceStreams> {
        for &slot in &self.baked {
            self.saved.push(table.data[slot]);
            table.data[slot].bake_deformation();
        }
        let result = self.inner.upload(context, table);
        for (&slot, data) in self.baked.iter().zip(self.saved.drain(..)) {
            table.data[slot] = data;
        }
        result
    }
    pub(super) fn appearances(&self) -> Option<&wgpu::Buffer> {
        self.inner.appearances()
    }
    pub(super) fn release_resident(&mut self) -> bool {
        self.inner.release_resident()
    }
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn resident_size(&self) -> u64 {
        self.inner.resident_size()
    }
}

#[path = "probe_capture.rs"]
pub(super) mod probe_capture;

pub(super) struct FrameData {
    pub(super) surface_upload_bytes: u64,
    #[cfg(all(test, not(target_family = "wasm")))]
    shared_source: (GpuAllocationId, bool, bool),
    buffer: wgpu::Buffer,
    pub(super) buffer_residency: GpuAllocationId,
    views: HashMap<RenderViewId, ViewBindings>,
    shadow_views: Vec<ShadowCamera>,
    pub(super) raster_origins: Vec<Vec3>,
    pub(super) irradiance_grids: Vec<(usize, RelativeGrid)>,
    pub(super) geometry: Option<wgpu::BindGroup>,
    pub(super) wind: WindBindings,
}

pub(super) struct PbrLightingBindings {
    pub(super) ibl: IblBindings,
    pub(super) probes: ProbeBinding,
    pub(super) shadows: [wgpu::TextureView; 2],
    pub(super) lightmaps: wgpu::TextureView,
    pub(super) screen_indirect_ao: wgpu::TextureView,
    pub(super) contact_shadows: wgpu::TextureView,
    pub(super) cloud_shadow: Option<wgpu::TextureView>,
    pub(super) residency: [Option<GpuAllocationId>; 6],
}

// Main, lit, IBL, AO/cloud, motion, shading and wind bindings, respectively.
struct ViewEntries<'a> {
    entries: [wgpu::BindGroupEntry<'a>; 1 + 9 + 4 + 2 + 3 + 2 + 2],
    len: usize,
}

impl<'a> ViewEntries<'a> {
    fn new(main: wgpu::BindGroupEntry<'a>) -> Self {
        Self {
            entries: std::array::from_fn(|_| main.clone()),
            len: 1,
        }
    }
    fn push(&mut self, entry: wgpu::BindGroupEntry<'a>) {
        self.entries[self.len] = entry;
        self.len += 1;
    }
    fn extend<const N: usize>(&mut self, entries: [wgpu::BindGroupEntry<'a>; N]) {
        for entry in entries {
            self.push(entry);
        }
    }
}

// Use the same dense key space as the pipeline layouts. Per-pass scratch stays on the stack.
pub(super) struct PbrViewGroups([Option<wgpu::BindGroup>; PbrViewLayoutKey::COUNT]);

impl Default for PbrViewGroups {
    fn default() -> Self {
        Self([const { None }; PbrViewLayoutKey::COUNT])
    }
}

impl PbrViewGroups {
    pub(super) fn prepare(
        &mut self,
        keys: impl IntoIterator<Item = PbrViewLayoutKey>,
        mut create: impl FnMut(PbrViewLayoutKey) -> GpuResult<wgpu::BindGroup>,
    ) -> GpuResult {
        for key in keys {
            let slot = &mut self.0[key.index()];
            if slot.is_none() {
                *slot = Some(create(key)?);
            }
        }
        Ok(())
    }

    pub(super) fn get(&self, key: PbrViewLayoutKey) -> GpuResult<&wgpu::BindGroup> {
        self.0[key.index()]
            .as_ref()
            .required("missing 3D view bind group")
    }
}

pub(super) struct WindBindings {
    texture: wgpu::TextureView,
    sampler: wgpu::Sampler,
    pub(super) residency: GpuAllocationId,
}

impl WindBindings {
    fn new(context: &mut RenderPassContext<'_>, wind: &crate::WindField3d) -> Self {
        let sampler = context.image_sampler(SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::Repeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        });
        Self {
            texture: wind.noise.clone(),
            sampler,
            residency: wind.noise_residency,
        }
    }

    pub(super) fn entries(&self) -> [wgpu::BindGroupEntry<'_>; 2] {
        [
            texture_binding(WIND_NOISE_BINDING, &self.texture),
            sampler_binding(WIND_SAMPLER_BINDING, &self.sampler),
        ]
    }
}

struct ViewBindings {
    main: Binding,
    surface: Binding,
    atmosphere: Option<Binding>,
    cluster_words: Binding,
    first_cascade: Option<usize>,
    lighting: LightBindings,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SurfaceView {
    world_to_view_normal: [[f32; 4]; 3],
    atmosphere: crate::AtmosphereLut,
    viewport: [f32; 4],
}

const _: () = {
    assert!(size_of::<SurfaceView>() == 128);
    assert!(std::mem::offset_of!(SurfaceView, atmosphere) == 48);
    assert!(std::mem::offset_of!(SurfaceView, viewport) == 112);
};

pub(super) const SURFACE_VIEW_BINDING: u32 = 22;

#[derive(Clone)]
struct LightBindings {
    gpu_clusters: Option<GpuClusterLists>,
    data: Binding,
    tiles: Binding,
    atlas: Option<(AtlasLayout, Range<usize>)>,
}

pub(super) const SHADOW_UNIFORM_SIZE: u64 = size_of::<[[f32; 4]; 6]>() as u64;

pub(super) struct ShadowCamera {
    pub(super) frustum: Frustum,
    pub(super) origin: Vec3,
    pub(super) relative_clip: Mat4,
    pub(super) offset: u32,
    pub(super) projection: ShadowProjection,
}

impl ShadowCamera {
    fn append(
        bytes: &mut Vec<u8>,
        projection: ShadowProjection,
        origin: Vec3,
        light_source: Vec4,
        alignment: usize,
        invalid_frustum: &'static str,
    ) -> GpuResult<Self> {
        let relative = projection.relative_to(origin);
        let frustum = Frustum::from_clip_matrix(relative).required(invalid_frustum)?;
        let [x, y, z, w] = relative.to_cols_array_2d();
        let uniform = [
            x,
            y,
            z,
            w,
            origin.extend(0.0).to_array(),
            light_source.to_array(),
        ];
        let binding = append(bytes, bytemuck::bytes_of(&uniform), alignment)?;
        let offset = u32::try_from(binding.offset)
            .map_err(|_| WgpuRenderError::Capacity("3D shadow camera offset"))?;
        Ok(Self {
            frustum,
            origin,
            relative_clip: relative,
            offset,
            projection,
        })
    }

    pub(super) fn intersects(&self, bounds: Aabb3d) -> bool {
        bounds
            .transformed(Affine3A::from_translation(-self.origin))
            .is_none_or(|relative| self.frustum.intersects_aabb(relative))
    }
}

impl decals::DecalScratch {
    // Upload can trim this list to the remaining frame budget. Planning is
    // a conservative bound even after packing drains the selected entries.
    pub(super) fn has_clustered_decals(&self) -> bool {
        !self.planned.is_empty()
    }
}

impl FrameData {
    pub(super) fn upload<'a>(
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        (scene, lightmaps, ibl, decals): (
            &Scene,
            &LightmapCache,
            &mut IblRenderer,
            &[nara_render_data_3d::LitDecalItem3d],
        ),
        view_draws: &ViewDraws,
        cluster_lists: &mut ClusterLists,
        bytes: &mut Vec<u8>,
        (draws, shared_upload, jitters, geometry, wind, extensions): (
            &InstanceStreams,
            &mut Option<SharedSceneUpload>,
            &crate::ViewJitters3d,
            &mut GeometryBindings,
            crate::WindField3d,
            impl Fn(&nara_render_core::ExtractedView) -> Option<&'a crate::ViewMetadata>,
        ),
    ) -> GpuResult<Self> {
        nara_app::profile_scope!("nara.render3d.frame_upload");
        let shared = SharedSceneUpload::ensure(shared_upload, context, scene, bytes)?;
        bytes.clear();
        let limits = context.device.limits();
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let environments = scene.environments(context.device, Some(ibl));
        let ready_probes = ibl.resolve_probes(context, environments)?;
        let empty_clusters = append(bytes, bytemuck::bytes_of(&0u32), storage_alignment)?;
        let empty_tiles = append_storage(bytes, bytemuck::bytes_of(&TileData::zeroed()), &limits)?;

        let shared_atlas = view_draws.shared_atlas_owner(scene);

        let mut gpu_clusters = Vec::new();
        let mut lighting_cache = HashMap::new();
        let mut shadow_views = Vec::new();
        let mut raster_origins = Vec::new();
        let mut irradiance_grids = Vec::new();

        let mut views = HashMap::new();
        let active = context
            .frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some());
        views
            .try_reserve(active.clone().count())
            .map_err(|_| WgpuRenderError::Capacity("3D view bindings"))?;
        for (view_index, view) in active.clone().enumerate() {
            let batches = view_draws.view(view.id)?;
            let camera = batches.camera;
            let lights = scene.lighting(batches.visibility.layers);
            let local_lights = &lights.data()[lights.directional_count()..];
            let local_shadows = batches.shadows.local.as_ref();
            let settings = scene.views.get(&view.id);
            let origin = batches.cull.origin;
            raster_origins.push(origin);
            let key = (
                origin.to_array().map(f32::to_bits),
                batches.visibility.layers,
                local_shadows.map(|_| shared_atlas.unwrap_or(view.id)),
            );
            let lighting = match lighting_cache.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(append_lighting(
                    bytes,
                    &limits,
                    (lights, origin, lightmaps),
                    local_shadows,
                    empty_tiles,
                    &mut shadow_views,
                )?),
            };
            let plan = context
                .view_plan(view.id)
                .required("missing 3D view resolution")?;
            let extent = plan.resolution.render_allocation;
            let viewport = plan.resolution.render_rect;
            let mut data = scene.view_data(view, camera);
            if super::scene::temporal_kernel(&plan) {
                data.environment[3] = plan.sampling.current.mip_lod_bias;
            }
            data.set_scene_color_viewport(viewport, extent);
            let surface = SurfaceView {
                world_to_view_normal: camera
                    .world_to_view_normal()
                    .to_cols_array_2d()
                    .map(|axis| Vec3::from_array(axis).extend(0.0).to_array()),
                atmosphere: extensions(view)
                    .and_then(|board| board.get::<crate::AtmosphereLut>())
                    .copied()
                    .unwrap_or_default(),
                viewport: [
                    viewport.physical_x as f32,
                    viewport.physical_y as f32,
                    viewport.physical_width as f32,
                    viewport.physical_height as f32,
                ],
            };
            let clip = batches.cull.clip;
            let temporal = context
                .view_frame_context_3d(view.id)
                .required("missing upload camera metadata")?
                .temporal;
            let jitter = jitters.get(view.id).unwrap_or_default();
            data.world_to_clip = jitter.raster_clip(clip).to_cols_array_2d();
            let inverse_clip = clip.inverse();
            data.clip_to_world = jitter.raster_clip_inverse(inverse_clip).to_cols_array_2d();
            // Preserve true world-space `data.eye` for custom materials reading `view.eye.xyz`;
            // stock PBR derives the relative eye from the inverse raster projection.
            data.set_relative_fog(origin);
            data.prev_world_to_clip = if temporal.reset_geometry {
                clip
            } else {
                super::scene::rebase_clip(
                    temporal.prev_relative_world_to_clip,
                    origin,
                    temporal.prev_origin,
                )
            }
            .to_cols_array_2d();
            data.temporal = [
                temporal.time_seconds as f32,
                temporal.delta_seconds,
                temporal.frame_index as f32,
                u32::from(temporal.reset_geometry) as f32,
            ];
            data.camera_world_origin = origin.extend(0.0).to_array();
            data.cutaway_floor = [0.0; 4];
            data.cutaway_sightline = [0.0; 4];
            if let Some(cutaway) = settings.and_then(|s| s.tactical_cutaway)
                && cutaway.is_active()
            {
                let world_origin = if settings.is_some_and(|s| s.camera_origin_exempt) {
                    [0.0; 3]
                } else {
                    scene.world_origin.accumulated_offset
                };
                let max_loss = (1.0 - cutaway.min_opacity).clamp(0.0, 1.0);
                if cutaway.floor_active()
                    && let Some(floor_y) = cutaway.floor_cutaway_y
                {
                    let rebased_y =
                        ((f64::from(floor_y) - world_origin[1]) - f64::from(origin.y)) as f32;
                    let inv_band = if cutaway.cutaway_transition_band <= 1.0e-4 {
                        1.0e5
                    } else {
                        1.0 / cutaway.cutaway_transition_band
                    };
                    data.cutaway_floor[0] = rebased_y;
                    data.cutaway_floor[1] = inv_band;
                }
                data.cutaway_floor[2] = max_loss;
                if cutaway.sightline_active()
                    && let Some(target_world) = cutaway.sightline_target_world
                {
                    let target_rel = Vec3::new(
                        ((f64::from(target_world.x) - world_origin[0]) - f64::from(origin.x))
                            as f32,
                        ((f64::from(target_world.y) - world_origin[1]) - f64::from(origin.y))
                            as f32,
                        ((f64::from(target_world.z) - world_origin[2]) - f64::from(origin.z))
                            as f32,
                    );
                    let projected = clip * target_rel.extend(1.0);
                    if projected.w > 1.0e-5 && projected.is_finite() {
                        let ndc = projected.truncate() / projected.w;
                        let px_x = viewport.physical_x as f32
                            + (ndc.x * 0.5 + 0.5) * viewport.physical_width as f32;
                        let px_y = viewport.physical_y as f32
                            + (0.5 - ndc.y * 0.5) * viewport.physical_height as f32;
                        let target_depth = target_rel.dot(camera.forward);
                        data.cutaway_floor[3] = target_depth - cutaway.sightline_depth_margin;
                        data.cutaway_sightline = [
                            px_x,
                            px_y,
                            cutaway.sightline_radius_px,
                            cutaway.sightline_softness_px,
                        ];
                    }
                }
            }
            data.reflection_view[0] = view_index as u32;
            let view_mask = 1 << view_index;
            let probes = ready_probes
                .clone()
                .enumerate()
                .filter(|(_, probe)| probe.views() & view_mask != 0);
            let has_lights = !local_lights.is_empty();
            let has_probes = probes.clone().next().is_some();
            let has_irradiance = scene
                .irradiance_probes
                .iter()
                .any(|probe| probe.views() & view_mask != 0);
            data.decal_view = [0; 4];
            let mut scratch = batches.decals.borrow_mut();
            let cluster_words = if (batches.needs_lighting()
                && (has_lights || has_probes || has_irradiance))
                || !scratch.planned.is_empty()
            {
                let grid = RelativeGrid::new(camera, origin, viewport, jitter);
                data.cluster = grid.relative_view(origin);
                data.fog.set_near_center(grid.near_center(origin));
                let use_gpu = cluster_lists.plan_gpu(
                    context.gpu_context(),
                    local_lights.len(),
                    || probes.clone().count(),
                    scratch.planned.len(),
                );
                let mut prefix = 0;
                if use_gpu {
                    let input = ClusterInput::new(
                        camera,
                        jitter,
                        &grid,
                        lights.directional_count(),
                        local_lights.iter().map(LightData::sphere),
                    )?;
                    prefix = input.prefix;
                    gpu_clusters.push((view.id, input));
                }
                let (words, probe_offset) = cluster_lists.pack_view(
                    (has_lights && !use_gpu).then(|| {
                        grid.assign(
                            lights.directional_count(),
                            local_lights.iter().map(LightData::sphere),
                        )
                    }),
                    has_probes.then(|| {
                        probes.filter_map(|(index, probe)| {
                            let (center, radius) = probe.bounds();
                            Some((index as u32, grid.sphere(center, radius)?))
                        })
                    }),
                    limits.max_storage_buffer_binding_size,
                )?;
                data.reflection_view[1] = if has_probes {
                    prefix + probe_offset + 1
                } else {
                    0
                };
                scratch.prepare(decals, &grid, origin, words);
                if has_irradiance {
                    irradiance_grids.push((view_index, grid));
                }
                if !scratch.selected.is_empty() || words.is_empty() {
                    empty_clusters
                } else {
                    append(bytes, bytemuck::cast_slice(words), storage_alignment)?
                }
            } else {
                // Even without clustered lighting, derive the fog plane before adding
                // any large translation to the camera-relative inverse projection.
                let near = inverse_clip.project_point3(Vec3::Z);
                if near.is_finite() {
                    data.fog.set_near_center(near);
                }
                empty_clusters
            };
            let first_cascade = if let Some(cascades) = &batches.shadows.cascades {
                cascades.write_view(&mut data, camera);
                shadow_views
                    .try_reserve(CASCADE_COUNT)
                    .map_err(|_| WgpuRenderError::Capacity("3D shadow cascade cameras"))?;
                let first = shadow_views.len();
                for matrix in cascades.matrices {
                    let shadow_origin = if scene.shadow_config.static_cascade_cache {
                        matrix.origin
                    } else {
                        origin
                    };
                    shadow_views.push(ShadowCamera::append(
                        bytes,
                        matrix,
                        shadow_origin,
                        cascades.toward_light().extend(0.0),
                        uniform_alignment,
                        "3D shadow cascade requires a valid light frustum",
                    )?);
                }
                Some(first)
            } else {
                None
            };
            data.globals = wind.globals(crate::wind::wind_origin(
                &temporal,
                origin,
                settings.is_some_and(|s| s.camera_origin_exempt),
            ));
            if let Some(projection) = extensions(view)
                .and_then(|board| board.get::<crate::ProjectedLightMask>())
                .copied()
            {
                let projection = projection.with_default_direction(-lights.sun_direction());
                data.cloud_shadow_bounds = projection.relative_to(origin).uniform();
                data.cloud_shadow_direction = projection.light_direction.extend(0.0).to_array();
            }
            let main = append(bytes, bytemuck::bytes_of(&data), uniform_alignment)?;
            let atmosphere = match scene
                .views
                .get(&view.id)
                .and_then(|settings| settings.background.as_ref())
            {
                Some(Background::Atmosphere(sky)) => Some(append(
                    bytes,
                    bytemuck::bytes_of(sky.params()),
                    uniform_alignment,
                )?),
                _ => None,
            };
            views.insert(
                view.id,
                ViewBindings {
                    main,
                    surface: append(bytes, bytemuck::bytes_of(&surface), uniform_alignment)?,
                    atmosphere,
                    cluster_words,
                    first_cascade,
                    lighting: lighting.clone(),
                },
            );
        }

        let instances = append_storage(bytes, nonempty(&view_draws.instances, &0), &limits)?;
        let morph = &scene.instances.morph;
        let target_morph = (morph.words.len() > shared.current_morph_words)
            .then(|| append_storage(bytes, bytemuck::cast_slice(&morph.words), &limits))
            .transpose()?;

        // Reserve every view's light/probe prefix and all other frame streams first.
        let mut budget = decals::target_budget(
            bytes.len(),
            storage_alignment,
            limits.max_buffer_size,
            context.frame.views().iter().filter_map(|view| {
                let scratch = view_draws.view(view.id).ok()?.decals.borrow();
                (!scratch.selected.is_empty()).then_some(scratch.prefix.len())
            }),
        )?;
        for view in active {
            let id = view.id;
            let mut scratch = view_draws.view(id)?.decals.borrow_mut();
            if scratch.selected.is_empty() {
                continue;
            }
            let bindings = views.get_mut(&id).expect("planned decal view");
            let mut decal_view = decals::append_table(
                cluster_lists,
                &mut scratch,
                decals,
                lightmaps,
                limits.max_storage_buffer_binding_size,
                &mut budget,
            )?;
            if decal_view[1] != 0
                && let Some((_, input)) = gpu_clusters.iter().find(|(view, _)| *view == id)
            {
                decal_view[0] += input.prefix;
                decal_view[2] += input.prefix;
            }
            let prefix = &scratch.prefix;
            if !prefix.is_empty() {
                bindings.cluster_words =
                    append(bytes, bytemuck::cast_slice(prefix), storage_alignment)?;
            }
            let offset = bindings.main.offset as usize
                + std::mem::offset_of!(super::scene::ViewData, decal_view);
            bytes[offset..offset + 16].copy_from_slice(bytemuck::bytes_of(&decal_view));
        }
        let (buffer, residency) = context.upload_buffer_with_allocation(
            "nara_3d_frame",
            wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::UNIFORM
                | wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::VERTEX,
            bytes,
        )?;
        for (slot, (id, input)) in gpu_clusters.iter().enumerate() {
            let bindings = views.get_mut(id).expect("planned cluster view");
            let tail = bindings.cluster_words;
            let suffix =
                (tail != empty_clusters).then_some((&buffer, tail.offset, tail.size.get()));
            bindings.lighting.gpu_clusters =
                Some(cluster_lists.dispatch(context, slot, input, suffix)?);
        }
        let geometry = (!scene.instances.draws.is_empty())
            .then(|| {
                geometry.get(
                    context,
                    pipelines.geometry()?,
                    draws,
                    (&buffer, residency),
                    shared,
                    (instances, target_morph, morph),
                )
            })
            .transpose()?;
        Ok(Self {
            buffer,
            raster_origins,
            irradiance_grids,
            #[cfg(all(test, not(target_family = "wasm")))]
            shared_source: (shared.residency, target_morph.is_some(), shared.probe_first),
            surface_upload_bytes: std::mem::take(&mut shared.unattributed_surface_bytes),
            buffer_residency: residency,
            views,
            shadow_views,
            geometry,
            wind: WindBindings::new(context, &wind),
        })
    }

    pub(super) fn feature_light_cookies<'a>(
        &'a self,
        id: RenderViewId,
        (atlas, atlas_residency): (&'a wgpu::TextureView, GpuAllocationId),
    ) -> GpuResult<crate::RenderFeature3dLightCookies<'a>> {
        let view = self.view_bindings(id)?;
        Ok(crate::RenderFeature3dLightCookies {
            atlas,
            atlas_residency,
            view: view.main.buffer(&self.buffer),
            lights: view.lighting.data.buffer(&self.buffer),
            buffer_residency: self.buffer_residency,
        })
    }

    pub(super) fn material_view(
        &self,
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        id: RenderViewId,
        key: PbrViewLayoutKey,
        fog: (Option<&wgpu::TextureView>, Option<GpuAllocationId>),
        (lighting, motion): (
            Option<&PbrLightingBindings>,
            Option<&super::motion::MotionGeometry>,
        ),
    ) -> GpuResult<wgpu::BindGroup> {
        let view = self.view_bindings(id)?;
        let mut entries = ViewEntries::new(view.main.entry(0, &self.buffer));
        let mut residency = [None; 13];
        let mut cloud_fallback = None;
        if key.lit() {
            let light = lighting.required("missing 3D view lighting")?;
            residency[9] = view
                .lighting
                .gpu_clusters
                .as_ref()
                .map(|out| out.allocation.id());
            residency[3..9].copy_from_slice(&light.residency);
            entries.extend([
                view.lighting.data.entry(1, &self.buffer),
                texture_binding(4, &light.shadows[0]),
                sampler_binding(5, &pipelines.shadow_sampler),
                texture_binding(7, &light.shadows[1]),
                view.lighting.tiles.entry(8, &self.buffer),
                match &view.lighting.gpu_clusters {
                    Some(out) => buffer_binding(13, &out.buffer, 0, NonZeroU64::new(out.bytes)),
                    None => view.cluster_words.entry(13, &self.buffer),
                },
                texture_binding(15, &light.lightmaps),
                binding(16, light.probes.resource()),
                texture_binding(25, &light.contact_shadows),
            ]);
            entries.extend(light.ibl.entries());
            if key.screen_ao() {
                entries.push(texture_binding(14, &light.screen_indirect_ao));
            }
            if key.cloud_shadow {
                let cloud = if let Some(cloud) = &light.cloud_shadow {
                    cloud
                } else {
                    cloud_fallback.insert(context.white_image()?)
                };
                entries.push(texture_binding(CLOUD_SHADOW_BINDING, cloud));
            }
        }
        if key.mrt_velocity() {
            let geometry = motion.required("missing opaque motion history")?;
            entries.extend(geometry.entries());
            residency[10..13].copy_from_slice(&geometry.residencies());
        }
        if key.shading() {
            residency[2] = fog.1;
            entries.extend([
                froxel_lut_entry(21, fog.0.required("unsupported froxel storage binding")?),
                view.surface.entry(SURFACE_VIEW_BINDING, &self.buffer),
            ]);
        }
        Ok(self.bind_view(context.device, pipelines, key, entries, residency))
    }

    pub(super) fn camera_view(
        &self,
        device: &wgpu::Device,
        pipelines: &Pipelines,
        id: RenderViewId,
        key: PbrViewLayoutKey,
    ) -> GpuResult<wgpu::BindGroup> {
        let mut entries = ViewEntries::new(self.view_uniform_entry(id)?);
        if key.pass == PbrViewPass::Shadow {
            entries.push(buffer_binding(
                6,
                &self.buffer,
                0,
                wgpu::BufferSize::new(SHADOW_UNIFORM_SIZE),
            ));
        }
        Ok(self.bind_view(device, pipelines, key, entries, [None; 13]))
    }

    fn bind_view<'a>(
        &'a self,
        device: &wgpu::Device,
        pipelines: &Pipelines,
        key: PbrViewLayoutKey,
        mut entries: ViewEntries<'a>,
        mut residency: [Option<GpuAllocationId>; 13],
    ) -> wgpu::BindGroup {
        residency[0] = Some(self.buffer_residency);
        if key.wind_field {
            entries.extend(self.wind.entries());
            residency[1] = Some(self.wind.residency);
        }
        pipelines.view_groups.borrow_mut().group(
            device,
            pipelines.view_layout(key),
            (
                BindGroupKind::Other,
                "nara_3d_pbr_view",
                &entries.entries[..entries.len],
            ),
            residency,
        )
    }

    pub(super) fn sky_view(
        &self,
        cache: &mut super::bindings::PassBindings,
        context: &mut RenderPassContext<'_>,
        pipeline: &Pipelines,
        images: &mut ImageBindings,
        (id, sky): (RenderViewId, Option<&nara_asset::image::ImageAsset>),
        (ibl, probes): (&IblBindings, &ProbeBinding),
    ) -> GpuResult<wgpu::BindGroup> {
        let main = self.view_bindings(id)?.main;
        let (sky, sky_id) = images.sky_view(context, sky)?;
        let sampler = context.image_sampler(SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        });
        let [_, specular, _, ibl_sampler] = ibl.entries();
        Ok(cache.group(
            context.device,
            pipeline.sky_layout(false),
            (
                nara_render_core::gpu::BindGroupKind::Other,
                "nara_3d_sky_view",
                &[
                    main.entry(0, &self.buffer),
                    texture_binding(2, &sky),
                    sampler_binding(3, &sampler),
                    specular,
                    ibl_sampler,
                    binding(16, probes.resource()),
                ],
            ),
            [Some(self.buffer_residency), sky_id],
        ))
    }

    pub(super) fn atmospheric_sky_view(
        &self,
        cache: &mut super::bindings::PassBindings,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        id: RenderViewId,
    ) -> GpuResult<wgpu::BindGroup> {
        let view = self.view_bindings(id)?;
        let sky = view.atmosphere.required("missing camera atmosphere")?;
        Ok(cache.group(
            device,
            layout,
            (
                nara_render_core::gpu::BindGroupKind::Other,
                "nara_3d_atmospheric_sky_view",
                &[view.main.entry(0, &self.buffer), sky.entry(1, &self.buffer)],
            ),
            [Some(self.buffer_residency)],
        ))
    }

    pub(super) fn view_uniform_entry(
        &self,
        id: RenderViewId,
    ) -> GpuResult<wgpu::BindGroupEntry<'_>> {
        Ok(self.view_bindings(id)?.main.entry(0, &self.buffer))
    }

    fn view_bindings(&self, id: RenderViewId) -> GpuResult<&ViewBindings> {
        self.views
            .get(&id)
            .required("3D view is missing from the frame packet")
    }

    pub(super) fn cascades(&self, id: RenderViewId) -> &[ShadowCamera] {
        self.views
            .get(&id)
            .and_then(|view| view.first_cascade)
            .map_or(&[], |first| {
                &self.shadow_views[first..first + CASCADE_COUNT]
            })
    }

    pub(super) fn local_atlas(&self, id: RenderViewId) -> Option<(AtlasLayout, &[ShadowCamera])> {
        let (layout, cameras) = self.views.get(&id)?.lighting.atlas.as_ref()?;
        Some((*layout, &self.shadow_views[cameras.clone()]))
    }
}

/// Owned by the first encoder that records the copy, including probe-only work.
pub(super) struct SharedSceneUpload {
    pub(super) owner: (RenderTarget, RenderPresentationStamp),
    buffer: wgpu::Buffer,
    residency: GpuAllocationId,
    joints: Binding,
    surfaces: Binding,
    current_morph: Binding,
    current_morph_words: usize,
    unattributed_surface_bytes: u64,
    #[cfg(all(test, not(target_family = "wasm")))]
    probe_first: bool,
}

impl SharedSceneUpload {
    fn ensure<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        scene: &Scene,
        bytes: &mut Vec<u8>,
    ) -> GpuResult<&'a mut Self> {
        if let Some(upload) = slot {
            return Ok(upload);
        }
        let table = scene.instances;
        if table.morph.capacity_exceeded {
            return Err(WgpuRenderError::Capacity("3D morph streams"));
        }
        let limits = context.device.limits();
        if std::mem::size_of_val(table.joints.as_slice()) as u64
            > limits.max_storage_buffer_binding_size
        {
            return Err(WgpuRenderError::Capacity("3D skin palette"));
        }
        bytes.clear();
        let mut storage = |data: &[u8]| append_storage(bytes, data, &limits);
        let joints = storage(nonempty(&table.joints, &[[0.0f32; 4]; 4]))?;
        let surfaces = storage(nonempty(&table.materials.surfaces, &SurfaceData::zeroed()))?;
        let current_morph_words = table.morph.current_words;
        let current_morph = storage(nonempty(&table.morph.words[..current_morph_words], &0))?;
        let (buffer, residency) = context.upload_buffer_with_allocation(
            "nara_3d_scene_shared",
            wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        Ok(slot.insert(Self {
            owner: (
                context.frame.target().logical_id(),
                context.frame.presentation_stamp(),
            ),
            buffer,
            residency,
            joints,
            surfaces,
            current_morph,
            current_morph_words,
            unattributed_surface_bytes: surfaces.size.get(),
            #[cfg(all(test, not(target_family = "wasm")))]
            probe_first: false,
        }))
    }
}

fn append_lighting(
    bytes: &mut Vec<u8>,
    limits: &wgpu::Limits,
    (lights, origin, lightmaps): (&ViewLights, Vec3, &LightmapCache),
    plan: Option<&LocalShadows>,
    empty_tiles: Binding,
    shadow_views: &mut Vec<ShadowCamera>,
) -> GpuResult<LightBindings> {
    let mut data = Vec::new();
    data.try_reserve_exact(lights.data().len())
        .map_err(|_| WgpuRenderError::Capacity("3D light data"))?;
    data.extend(lights.data().iter().map(|light| light.relative_to(origin)));
    lights.apply_cookies(&mut data, |hash| lightmaps.cookie_region(hash));
    let Some(plan) = plan else {
        return Ok(LightBindings {
            gpu_clusters: None,
            data: append_storage(bytes, nonempty(&data, &LightData::zeroed()), limits)?,
            tiles: empty_tiles,
            atlas: None,
        });
    };
    for &(index, base) in &plan.light_tiles {
        data[index].shadow_base = base;
    }
    let data = append_storage(bytes, bytemuck::cast_slice(&data), limits)?;
    let first = shadow_views.len();
    shadow_views
        .try_reserve(plan.matrices.len())
        .map_err(|_| WgpuRenderError::Capacity("3D local shadow cameras"))?;
    let mut tiles = [TileData::zeroed(); MAX_TILES as usize];
    for (index, &matrix) in plan.matrices.iter().enumerate() {
        tiles[index] = TileData::new(matrix.relative_to(origin), plan.layout.tile(index as u32));
        let light_position = (matrix.origin.as_dvec3() - origin.as_dvec3()).as_vec3();
        shadow_views.push(ShadowCamera::append(
            bytes,
            matrix,
            origin,
            light_position.extend(1.0),
            limits.min_uniform_buffer_offset_alignment as usize,
            "3D local shadow requires a valid light frustum",
        )?);
    }
    Ok(LightBindings {
        gpu_clusters: None,
        data,
        tiles: append_storage(
            bytes,
            bytemuck::cast_slice(&tiles[..plan.matrices.len()]),
            limits,
        )?,
        atlas: Some((plan.layout, first..shadow_views.len())),
    })
}

pub(super) fn append_storage(
    bytes: &mut Vec<u8>,
    data: &[u8],
    limits: &wgpu::Limits,
) -> GpuResult<Binding> {
    if data.len() as u64 > limits.max_storage_buffer_binding_size {
        return Err(WgpuRenderError::Capacity("3D storage buffer binding"));
    }
    append(
        bytes,
        data,
        limits.min_storage_buffer_offset_alignment as usize,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Binding {
    pub(super) offset: u64,
    pub(super) size: NonZeroU64,
}

impl<T> From<nara_render_core::gpu::FrameUploadSlice<T>> for Binding {
    fn from(slice: nara_render_core::gpu::FrameUploadSlice<T>) -> Self {
        Self {
            offset: slice.offset,
            size: slice.size,
        }
    }
}

impl Binding {
    pub(super) fn entry(self, binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
        buffer_binding(binding, buffer, self.offset, Some(self.size))
    }

    fn buffer(self, buffer: &wgpu::Buffer) -> wgpu::BufferBinding<'_> {
        wgpu::BufferBinding {
            buffer,
            offset: self.offset,
            size: Some(self.size),
        }
    }
}

pub(super) fn nonempty<'a, T: Pod>(values: &'a [T], fallback: &'a T) -> &'a [u8] {
    if values.is_empty() {
        bytemuck::bytes_of(fallback)
    } else {
        bytemuck::cast_slice(values)
    }
}

pub(super) fn append(bytes: &mut Vec<u8>, data: &[u8], alignment: usize) -> GpuResult<Binding> {
    const LABEL: &str = "3D frame upload";
    let offset = bytes
        .len()
        .checked_next_multiple_of(alignment)
        .ok_or(WgpuRenderError::Capacity(LABEL))?;
    let end = offset
        .checked_add(data.len())
        .ok_or(WgpuRenderError::Capacity(LABEL))?;
    let size = NonZeroU64::new(data.len() as u64).ok_or(WgpuRenderError::Capacity(LABEL))?;
    bytes
        .try_reserve(end - bytes.len())
        .map_err(|_| WgpuRenderError::Capacity(LABEL))?;
    bytes.resize(offset, 0);
    bytes.extend_from_slice(data);
    Ok(Binding {
        offset: offset as u64,
        size,
    })
}
