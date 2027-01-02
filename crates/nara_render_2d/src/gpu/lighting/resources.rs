use nara_render_core::gpu::{GpuAllocation, GpuAllocationId};
use std::borrow::Cow;

use bytemuck::{Pod, Zeroable};
use nara_core::Vec2;
use nara_render_core::{Extent2d, ExtractedView, ViewportRect, gpu::PooledTextureDescriptor};

use crate::shader::builtin::{
    SHADOW_FIELD_2D_EVALUATE_WORKGROUP_SIZE, SHADOW_FIELD_2D_FLOOD_WORKGROUP_SIZE,
    SHADOW_FIELD_2D_SEED_WORKGROUP_SIZE, TILED_LIGHTS_2D_BIN_LIGHTS_WORKGROUP_SIZE,
    dispatch::dispatch_workgroups_3d,
};

pub(crate) use crate::lighting::ShadowGrid;
use crate::lighting::{
    ExtractedLightOccluder2d, ExtractedPointLight2d, LightingSnapshot2d, MAX_DIRECTIONAL_LIGHTS_2D,
    MAX_FIELD_AXIS, MAX_LIGHTS_2D, MAX_RASTER_DIRECTIONAL_LIGHTS_2D, MAX_RASTER_LIGHTS_2D,
};

use super::{
    LightingTier,
    cookies::{CookieAtlas, CookiePackScratch, CookiePipelines, CookiePlan},
    shadow_geometry::ShadowGeometry,
};
use super::{RenderPassContext, WgpuRenderError};

pub(super) const TILE_WIDTH: u32 = 16;
pub(super) const TILE_WORDS: u32 = MAX_LIGHTS_2D.div_ceil(32) as u32;
pub(super) const JUMP_COUNT: u32 = MAX_FIELD_AXIS.ilog2();
pub(super) const SEED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
pub(super) const DISTANCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;
pub(super) const GEOMETRY_RECORD_WIDTH: u32 = 256;
const JFA_WORKGROUPS: [[u32; 3]; 3] = [
    SHADOW_FIELD_2D_SEED_WORKGROUP_SIZE,
    SHADOW_FIELD_2D_FLOOD_WORKGROUP_SIZE,
    SHADOW_FIELD_2D_EVALUATE_WORKGROUP_SIZE,
];

pub(super) fn tile_grid(viewport: ViewportRect) -> [u32; 2] {
    [viewport.physical_width, viewport.physical_height]
        .map(|dimension| dimension.div_ceil(TILE_WIDTH))
}

fn tile_mask_bytes(viewport: ViewportRect, has_locals: bool) -> u64 {
    if !has_locals {
        return 4;
    }
    let [columns, rows] = tile_grid(viewport);
    u64::from(columns) * u64::from(rows) * u64::from(TILE_WORDS) * 4
}

pub(super) fn tiled_view_fits(
    limits: &wgpu::Limits,
    viewport: ViewportRect,
    grid: Option<ShadowGrid>,
    local_count: usize,
    directional_count: usize,
    casters: &[ExtractedLightOccluder2d],
) -> bool {
    let storage = limits
        .max_storage_buffer_binding_size
        .min(limits.max_buffer_size);
    let dispatch_fits = |size, group| {
        dispatch_workgroups_3d(size, group)
            .into_iter()
            .all(|count| count <= limits.max_compute_workgroups_per_dimension)
    };
    let has_locals = local_count != 0;
    let [columns, rows] = tile_grid(viewport);
    let light_bytes = (local_count + directional_count).max(1) as u64 * LIGHT_BYTES;
    if [
        light_bytes,
        tile_mask_bytes(viewport, has_locals),
        ShadowGeometry::byte_count(casters),
    ]
    .into_iter()
    .any(|bytes| bytes > storage)
        || (has_locals
            && !dispatch_fits(
                [columns, rows, TILE_WORDS],
                TILED_LIGHTS_2D_BIN_LIGHTS_WORKGROUP_SIZE,
            ))
    {
        return false;
    }
    grid.is_none_or(|grid| {
        let Extent2d { width, height } = grid.extent;
        let seed_bytes = u64::from(width) * u64::from(height) * 16;
        let jump_bytes =
            u64::from(limits.min_uniform_buffer_offset_alignment).max(4) * u64::from(JUMP_COUNT);
        width.max(height) <= limits.max_texture_dimension_2d
            && seed_bytes <= storage
            && jump_bytes <= limits.max_buffer_size
            && JFA_WORKGROUPS
                .into_iter()
                .all(|group| dispatch_fits([width, height, 1], group))
    })
}

pub(super) fn raster_view_fits(
    limits: &wgpu::Limits,
    casters: &[ExtractedLightOccluder2d],
) -> bool {
    ShadowGeometry::byte_count(casters)
        <= u64::from(GEOMETRY_RECORD_WIDTH) * 16 * u64::from(limits.max_texture_dimension_2d)
}

impl ShadowGrid {
    #[cfg(test)]
    pub(in crate::gpu) fn for_view(
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
    ) -> Option<Self> {
        Self::for_view_with_limits(view, lighting, None)
    }

    pub(in crate::gpu) fn for_view_with_limits(
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        limits: Option<&wgpu::Limits>,
    ) -> Option<Self> {
        if !lighting.uses_shadow_field() {
            return None;
        }
        let max_axis =
            crate::lighting::default_max_field_axis(limits.map(|l| l.max_texture_dimension_2d));
        let mapping = view.mapping_2d()?;
        let grid = Self::new_with_max_axis(mapping, view.viewport.extent(), max_axis)?;
        Some(if lighting.gi().requests_field() {
            grid.align_gi(mapping, lighting.gi().settings, max_axis)
        } else {
            grid
        })
    }

    pub(in crate::gpu) fn descriptors(extent: Extent2d) -> [PooledTextureDescriptor; 3] {
        [DISTANCE_FORMAT, SEED_FORMAT, SEED_FORMAT].map(|format| PooledTextureDescriptor {
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(extent, format)
        })
    }

    pub(super) fn jumps(self) -> impl Iterator<Item = u32> {
        let max_axis = self.extent.width.max(self.extent.height);
        (0..max_axis.next_power_of_two().ilog2())
            .rev()
            .map(|exponent| 1 << exponent)
    }
}

#[derive(Clone)]
pub(in crate::gpu) struct ShadowViews {
    pub(in crate::gpu) distance: wgpu::TextureView,
    pub(super) residency: [Option<super::GpuAllocationId>; 2],
    pub(in crate::gpu) seeds: [wgpu::TextureView; 2],
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct LightingUniform {
    clip_to_world: [[f32; 4]; 3],
    world_to_clip: [[f32; 4]; 3],
    viewport: [f32; 4],
    field: [f32; 4],
    ambient: [f32; 3],
    light_count: u32,
    field_extent: [u32; 2],
    directional_count: u32,
    gi_intensity: f32,
    snap: [f32; 4],
}

impl Default for LightingUniform {
    fn default() -> Self {
        Self::zeroed()
    }
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct GpuLight {
    position: [f32; 2],
    radius: f32,
    source_radius: f32,
    radiance: [f32; 3],
    height: f32,
    cone: [f32; 4],
    influence: [u32; 4],
    falloff: [f32; 4],
    cookie_rect: [u32; 4],
    cookie_uv: [f32; 4],
    cookie_basis: [f32; 4],
}

pub(super) const LIGHTING_UNIFORM_BYTES: u64 = size_of::<LightingUniform>() as u64;
pub(super) const LIGHT_BYTES: u64 = size_of::<GpuLight>() as u64;
const _: () = assert!(LIGHT_BYTES == 8 * 16);

impl GpuLight {
    fn apply_influence(&mut self, influence: nara_render_data::LightInfluence2d, use_field: bool) {
        self.influence = [
            influence.light_mask,
            influence.shadow_cull_mask,
            0,
            influence.blend_mode as u32
                | ((influence.mask_channel as u32) << 2)
                | (u32::from(use_field) << 5),
        ];
        if let Some(range) = influence.z_range {
            self.falloff[0] = range.min;
            self.falloff[1] = range.max;
        }
        self.falloff[3] = influence.mix_weight;
    }

    fn new(light: ExtractedPointLight2d, cone: [f32; 4], has_blocker: bool) -> Self {
        Self {
            position: light.position.to_array(),
            radius: light.radius,
            source_radius: if light.shadow.casts_shadows && has_blocker {
                light.shadow.source_radius
            } else {
                -1.0
            },
            radiance: light.radiance.to_array(),
            height: light.radius * 0.2,
            cone,
            influence: [u32::MAX, u32::MAX, 0, 0],
            falloff: [-f32::MAX, f32::MAX, 2.0, 1.0],
            cookie_rect: [0; 4],
            cookie_uv: [1.0, 1.0, 0.0, 0.0],
            cookie_basis: [1.0, 0.0, 0.0, -1.0],
        }
    }
}

/// Flat contour storage for JFA seed rasterization.
/// `offsets.len() == N_contours + 1` whenever non-empty, with contour `i` occupying
/// `&vertices[offsets[i]..offsets[i + 1]]`.
#[derive(Debug, Default, PartialEq)]
pub(super) struct ContourArena {
    vertices: Vec<Vec2>,
    offsets: Vec<u32>,
}

impl ContourArena {
    pub(super) fn clear(&mut self) {
        self.vertices.clear();
        self.offsets.clear();
    }

    pub(super) fn fill_from_occluders(&mut self, occluders: &[ExtractedLightOccluder2d]) {
        self.clear();
        if occluders.is_empty() {
            return;
        }
        self.offsets.push(0);
        for blocker in occluders {
            self.vertices.extend(blocker.vertices());
            self.offsets.push(
                u32::try_from(self.vertices.len())
                    .expect("2D shadow contour arena exceeded u32::MAX"),
            );
        }
    }

    #[cfg(test)]
    pub(super) fn push(&mut self, vertices: impl IntoIterator<Item = Vec2>) {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        self.vertices.extend(vertices);
        self.offsets.push(
            u32::try_from(self.vertices.len()).expect("2D shadow contour arena exceeded u32::MAX"),
        );
    }

    #[cfg(test)]
    pub(super) fn from_contours(contours: &[&[Vec2]]) -> Self {
        let mut arena = Self::default();
        for &contour in contours {
            arena.push(contour.iter().copied());
        }
        arena
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &[Vec2]> {
        self.offsets.windows(2).map(|range| {
            let start = range[0] as usize;
            let end = range[1] as usize;
            &self.vertices[start..end]
        })
    }

    #[cfg(test)]
    pub(super) fn capacities(&self) -> (usize, usize) {
        (self.vertices.capacity(), self.offsets.capacity())
    }
}

#[derive(Default)]
pub(super) struct ViewCaptureScratch {
    ordered: Vec<((i32, u64, u8), GpuLight, bool)>,
    directionals: Vec<GpuLight>,
    cookies: CookiePackScratch,
}

#[derive(Default, PartialEq)]
pub(super) struct ViewData {
    gi: Option<(
        crate::Gi2dSettings,
        std::sync::Arc<[crate::lighting::GiEmitter]>,
    )>,
    uniform: LightingUniform,
    lights: Vec<GpuLight>,
    contours: ContourArena,
    tile_bytes: u64,
    pub(super) tier: LightingTier,
    casters: Vec<ExtractedLightOccluder2d>,
    pub(super) cookies: CookiePlan,
}

impl ViewData {
    pub(super) fn clear_retained_handles(&mut self) {
        self.gi = None;
        self.casters.clear();
        self.cookies.clear_tiles();
    }

    fn ready_lights(&self, atlas: &CookieAtlas) -> Cow<'_, [GpuLight]> {
        if atlas.complete(&self.cookies) {
            return Cow::Borrowed(&self.lights);
        }
        let mut lights = self.lights.clone();
        for light in &mut lights {
            light.cookie_rect = atlas.ready_region(light.cookie_rect);
        }
        Cow::Owned(lights)
    }

    pub(super) fn same_field(&self, other: &Self) -> bool {
        self.uniform.field == other.uniform.field
            && self.uniform.field_extent == other.uniform.field_extent
            && self.contours == other.contours
    }

    #[cfg(test)]
    pub(super) fn capture(
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        grid: Option<ShadowGrid>,
        tier: LightingTier,
        max_atlas_axis: u32,
    ) -> Result<Self, WgpuRenderError> {
        let mut data = Self::default();
        let mut scratch = ViewCaptureScratch::default();
        Self::capture_into(
            &mut data,
            &mut scratch,
            view,
            lighting,
            grid,
            tier,
            max_atlas_axis,
        )?;
        Ok(data)
    }

    pub(super) fn capture_into(
        out: &mut Self,
        scratch: &mut ViewCaptureScratch,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        grid: Option<ShadowGrid>,
        tier: LightingTier,
        max_atlas_axis: u32,
    ) -> Result<(), WgpuRenderError> {
        let mapping = view.mapping_2d().ok_or(WgpuRenderError::InvalidTarget(
            "2D lighting requires a 2D view",
        ))?;
        let rect = view.viewport;
        let matrix = |m: nara_core::Mat3| m.to_cols_array_2d().map(|[x, y, z]| [x, y, z, 0.0]);
        let raster = tier == LightingTier::Raster;
        let (max_lights, max_directional) = if raster {
            (MAX_RASTER_LIGHTS_2D, MAX_RASTER_DIRECTIONAL_LIGHTS_2D)
        } else {
            (MAX_LIGHTS_2D, MAX_DIRECTIONAL_LIGHTS_2D)
        };
        let selected = lighting.selected_lights(max_lights, max_directional);
        let casters = lighting.selected_occluders(raster);
        out.cookies.pack_into(
            &mut scratch.cookies,
            selected.locals.len(),
            |index| selected.locals[index].cookie.as_ref(),
            max_atlas_axis,
        );
        scratch.ordered.clear();
        let total_lights = selected.locals.len() + selected.directionals.len();
        if scratch.ordered.capacity() < total_lights {
            scratch.ordered.reserve(total_lights);
        }
        for source in selected.locals {
            let point = source.light.influence();
            let (cone, kind) = match source.light {
                crate::lighting::LocalLight::Point(_) => ([0.0; 4], 0),
                crate::lighting::LocalLight::Spot(spot) => (
                    [
                        spot.direction.x,
                        spot.direction.y,
                        spot.inner_cos,
                        spot.outer_cos,
                    ],
                    1,
                ),
            };
            let mask = source.metadata.influence.shadow_cull_mask;
            let use_field = grid.is_some() && source.uses_shadow_field;
            let has_blocker = point.shadow.casts_shadows
                && (use_field
                    || casters.iter().any(|blocker| {
                        (blocker.metadata.options.occluder_mask & mask) != 0
                            && blocker.overlaps_light(point)
                    }));
            let mut gpu = GpuLight::new(point, cone, has_blocker);
            gpu.height = source.optics.height.unwrap_or(point.radius * 0.2);
            gpu.falloff[2] = source.optics.falloff_exponent;
            gpu.cookie_rect = out.cookies.region(source.cookie.as_ref());
            gpu.cookie_uv = [
                source.optics.cookie_uv_scale.x,
                source.optics.cookie_uv_scale.y,
                source.optics.cookie_uv_offset.x,
                source.optics.cookie_uv_offset.y,
            ];
            gpu.cookie_basis = source.cookie_basis;
            gpu.apply_influence(source.metadata.influence, use_field);
            scratch.ordered.push((
                (
                    source.metadata.influence.order,
                    source.metadata.entity.to_bits(),
                    kind,
                ),
                gpu,
                false,
            ));
        }
        for source in selected.directionals {
            let light = source.light;
            let ray = -light.direction;
            let (height, horizontal) = light.elevation.sin_cos();
            let xy = ray * horizontal.max(0.0);
            let mut gpu = GpuLight {
                position: ray.to_array(),
                radius: light.shadow_distance,
                source_radius: if light.casts_shadows && !casters.is_empty() {
                    light.angular_radius.tan()
                } else {
                    -1.0
                },
                radiance: light.radiance.to_array(),
                height: height / horizontal.max(1e-7),
                cone: [xy.x, xy.y, height, 0.0],
                influence: [0; 4],
                falloff: [-f32::MAX, f32::MAX, 2.0, 1.0],
                cookie_rect: [0; 4],
                cookie_uv: [0.0; 4],
                cookie_basis: [0.0; 4],
            };
            gpu.apply_influence(
                source.metadata.influence,
                grid.is_some() && source.uses_shadow_field,
            );
            scratch.ordered.push((
                (
                    source.metadata.influence.order,
                    source.metadata.entity.to_bits(),
                    2,
                ),
                gpu,
                true,
            ));
        }
        scratch.ordered.sort_unstable_by_key(|&(order, _, _)| order);
        out.lights.clear();
        scratch.directionals.clear();
        for (index, (_, mut gpu, directional)) in scratch.ordered.drain(..).enumerate() {
            gpu.influence[2] = index as u32;
            if directional {
                scratch.directionals.push(gpu);
            } else {
                out.lights.push(gpu);
            }
        }
        let light_count = out.lights.len() as u32;
        let directional_count = scratch.directionals.len() as u32;
        out.lights.extend_from_slice(&scratch.directionals);
        if grid.is_some() {
            out.contours.fill_from_occluders(lighting.occluders());
        } else {
            out.contours.clear();
        }
        let mut uniform = LightingUniform {
            clip_to_world: matrix(mapping.clip_to_world_matrix()),
            world_to_clip: matrix(mapping.world_to_clip_matrix()),
            viewport: [
                rect.physical_x as f32,
                rect.physical_y as f32,
                rect.physical_width as f32,
                rect.physical_height as f32,
            ],
            field: grid.map_or([0.0; 4], |grid| grid.coordinates),
            ambient: lighting.ambient().to_array(),
            light_count,
            field_extent: grid.map_or([0; 2], |grid| [grid.extent.width, grid.extent.height]),
            directional_count,
            gi_intensity: if lighting.gi().active() && !raster {
                lighting.gi().settings.intensity
            } else {
                0.
            },
            snap: match lighting.raster().snap {
                nara_render_data::LightingSnap2d::Continuous => [0.0; 4],
                nara_render_data::LightingSnap2d::WorldTexel { size, origin } => {
                    [origin.x, origin.y, size, 0.0]
                }
            },
        };
        if uniform.gi_intensity > 0. && lighting.gi().settings.use_normal_direction {
            uniform.snap[3] = 1.;
        }
        out.gi = (lighting.gi().active() && !raster)
            .then(|| (lighting.gi().settings, lighting.gi().emitters.clone()));
        out.uniform = uniform;
        out.tile_bytes = tile_mask_bytes(rect, light_count != 0);
        out.tier = tier;
        out.casters.clear();
        out.casters.extend_from_slice(casters);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct GpuView {
    pub(super) gi: Option<Box<super::pipelines::gi::Cache>>,
    pub(super) last_used: u64,
    pub(super) data: Option<ViewData>,
    uploaded_lights: Vec<GpuLight>,
    pub(super) uniform: ViewBuffer,
    pub(super) lights: ViewBuffer,
    pub(super) tiles: ViewBuffer,
    pub(super) geometry: ViewBuffer,
    pub(super) light_records: RecordTexture,
    pub(super) geometry_records: RecordTexture,
    pub(super) cookies: CookieAtlas,
    pub(super) seeds: ViewBuffer,
    geometry_scratch: ShadowGeometry,
    scratch: super::seed_raster::SeedRasterScratch,
    standalone_seeds: Option<[wgpu::TextureView; 2]>,
    distance: Option<(Extent2d, wgpu::TextureView, GpuAllocation)>,
    pub(super) shadow_valid: bool,
}

impl GpuView {
    pub(super) fn texture_residency(&self) -> [Option<GpuAllocationId>; 4] {
        [
            self.distance_id(),
            self.light_records
                .allocation
                .as_ref()
                .map(GpuAllocation::id),
            self.geometry_records
                .allocation
                .as_ref()
                .map(GpuAllocation::id),
            self.cookies.allocation_id(),
        ]
    }

    pub(super) fn distance_id(&self) -> Option<GpuAllocationId> {
        self.distance
            .as_ref()
            .map(|(_, _, allocation)| allocation.id())
    }

    pub(super) fn light_count(&self) -> usize {
        self.data
            .as_ref()
            .map_or(0, |capture| capture.uniform.light_count as usize)
    }

    pub(super) fn update(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        frame: u64,
        data: &mut ViewData,
        cookie_pipelines: &mut Option<CookiePipelines>,
    ) -> Result<(), WgpuRenderError> {
        let reusable = self.data.as_ref() == Some(&*data)
            && (self.last_used == frame || self.cookies.complete(&data.cookies));
        self.last_used = frame;
        if reusable {
            return Ok(());
        }
        let old = self.data.take();
        // Compare the full geometry key to avoid hash collisions. Light radiance,
        // cone and position changes do not invalidate an unchanged world grid.
        let same_field = old.as_ref().is_some_and(|old| old.same_field(data));
        self.shadow_valid &= same_field;
        if data.gi.is_none() {
            self.gi = None;
            if data.uniform.field_extent == [0; 2] {
                self.distance = None;
                self.standalone_seeds = None;
                self.seeds = ViewBuffer::default();
            }
        } else if let Some(cache) = &mut self.gi {
            // A broken wall invalidates visibility alone. Intensity and normal
            // response are receiver uniforms and never invalidate radiance.
            cache.emission_valid &= old.as_ref().is_some_and(|old| {
                old.uniform.field == data.uniform.field
                    && old.gi.as_ref().zip(data.gi.as_ref()).is_some_and(
                        |((a, sources), (b, next))| {
                            a.max_radiance == b.max_radiance && sources == next
                        },
                    )
            });
            cache.valid &= same_field && cache.emission_valid;
        }
        if old.as_ref().is_none_or(|old| old.cookies != data.cookies) {
            self.cookies.invalidate();
        }
        self.cookies
            .prepare(ctx, &data.cookies, cookie_pipelines, frame)?;
        self.uniform.upload(
            ctx,
            "nara_2d_light_view",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&data.uniform),
            old.as_ref().map(|old| bytemuck::bytes_of(&old.uniform)),
        )?;
        let storage = wgpu::BufferUsages::STORAGE;
        // The binding remains valid when the shader's loop is empty.
        let dummy_light = GpuLight::zeroed();
        let ready = data.ready_lights(&self.cookies);
        let lights = if ready.is_empty() {
            std::slice::from_ref(&dummy_light)
        } else {
            ready.as_ref()
        };
        let same_tier = old.as_ref().is_some_and(|old| old.tier == data.tier);
        if !same_tier {
            if data.tier == LightingTier::Raster {
                self.lights = ViewBuffer::default();
                self.tiles = ViewBuffer::default();
                self.geometry = ViewBuffer::default();
            } else {
                self.light_records = RecordTexture::default();
                self.geometry_records = RecordTexture::default();
            }
        }
        let previous_lights = same_tier.then(|| bytemuck::cast_slice(&self.uploaded_lights));
        let geometry_changed =
            !same_tier || old.as_ref().is_none_or(|old| old.casters != data.casters);
        if data.tier == LightingTier::Tiled {
            self.lights.upload(
                ctx,
                "nara_2d_local_lights",
                storage,
                bytemuck::cast_slice(lights),
                previous_lights,
            )?;
            self.tiles
                .reserve(ctx, "nara_2d_tile_masks", storage, data.tile_bytes)?;
            if geometry_changed {
                self.geometry_scratch.build_into(&data.casters);
                self.geometry.upload(
                    ctx,
                    "nara_2d_shadow_geometry",
                    storage,
                    bytemuck::cast_slice(self.geometry_scratch.words()),
                    None,
                )?;
            }
        } else {
            self.light_records.upload(
                ctx,
                "nara_2d_light_records",
                8,
                bytemuck::cast_slice(lights),
                previous_lights,
            )?;
            if geometry_changed {
                self.geometry_scratch.build_into(&data.casters);
                self.geometry_records.upload(
                    ctx,
                    "nara_2d_geometry_records",
                    GEOMETRY_RECORD_WIDTH,
                    bytemuck::cast_slice(self.geometry_scratch.words()),
                    None,
                )?;
            }
        }
        if self.uploaded_lights != lights {
            self.uploaded_lights.clear();
            self.uploaded_lights.extend_from_slice(lights);
        }
        if data.uniform.field_extent != [0; 2] && !same_field {
            let seeds = self.scratch.rasterize(
                data.uniform.field_extent,
                data.uniform.field,
                &data.contours,
            );
            self.seeds.upload(
                ctx,
                "nara_2d_shadow_seeds",
                storage,
                bytemuck::cast_slice(seeds),
                None,
            )?;
        }
        drop(ready);
        match old {
            Some(mut previous) => {
                // Recycle the evicted ViewData buffers back into the caller's staging slot.
                std::mem::swap(&mut previous, data);
                self.data = Some(previous);
            }
            None => {
                self.data = Some(std::mem::take(data));
            }
        }
        Ok(())
    }

    pub(super) fn shadow(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        grid: ShadowGrid,
        seeds: Option<[super::GraphTexture<'_>; 2]>,
    ) -> ShadowViews {
        let [distance, a, b] = ShadowGrid::descriptors(grid.extent);
        let mut allocate = |descriptor: PooledTextureDescriptor| {
            ctx.create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_2d_shadow_field"),
                size: descriptor.size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: descriptor.dimension,
                format: descriptor.format,
                usage: descriptor.usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&wgpu::TextureViewDescriptor {
                label: Some("nara_2d_shadow_field"),
                ..Default::default()
            })
        };
        if self
            .distance
            .as_ref()
            .is_none_or(|(extent, ..)| *extent != grid.extent)
        {
            self.distance = Some((grid.extent, allocate(distance), GpuAllocation::default()));
            self.standalone_seeds = None;
            self.shadow_valid = false;
        }
        ShadowViews {
            distance: self.distance.as_ref().unwrap().1.clone(),
            // Standalone seeds are replaced together with the distance field.
            residency: seeds.map_or([self.distance_id(); 2], |entries| {
                entries.map(|entry| entry.allocation_id)
            }),
            seeds: seeds
                .map(|entries| entries.map(|entry| entry.target.view.clone()))
                .unwrap_or_else(|| {
                    self.standalone_seeds
                        .get_or_insert_with(|| [a, b].map(allocate))
                        .clone()
                }),
        }
    }
}

#[derive(Default)]
pub(super) struct ViewBuffer(Option<wgpu::Buffer>);

#[derive(Default)]
pub(super) struct RecordTexture {
    allocation: Option<GpuAllocation>,
    texture: Option<wgpu::Texture>,
    view: Option<wgpu::TextureView>,
    padded: Vec<u8>,
}

impl RecordTexture {
    fn needs_growth(current: Option<wgpu::Extent3d>, write: wgpu::Extent3d) -> bool {
        current.is_none_or(|size| size.width != write.width || size.height < write.height)
    }

    fn upload(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        label: &'static str,
        width: u32,
        bytes: &[u8],
        previous: Option<&[u8]>,
    ) -> Result<(), WgpuRenderError> {
        let width = width.min(ctx.device.limits().max_texture_dimension_2d);
        let rows = (bytes.len() as u32).div_ceil(width * 16).max(1);
        if rows > ctx.device.limits().max_texture_dimension_2d {
            return Err(WgpuRenderError::Capacity(label));
        }
        let size = wgpu::Extent3d {
            width,
            height: rows,
            depth_or_array_layers: 1,
        };
        let replaced = Self::needs_growth(self.texture.as_ref().map(wgpu::Texture::size), size);
        if replaced {
            let texture = ctx.create_sampled_texture(label, size, wgpu::TextureFormat::Rgba32Uint);
            self.view = Some(texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some(label),
                ..Default::default()
            }));
            self.texture = Some(texture);
            self.allocation = Some(GpuAllocation::default());
        }
        if replaced || previous != Some(bytes) {
            let required = (width * rows * 16) as usize;
            let pixels = if bytes.len() == required {
                bytes
            } else {
                self.padded.clear();
                self.padded.extend_from_slice(bytes);
                self.padded.resize(required, 0);
                &self.padded
            };
            ctx.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: self.texture.as_ref().expect("allocated record texture"),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 16),
                    rows_per_image: Some(rows),
                },
                size,
            );
        }
        Ok(())
    }

    pub(super) fn binding(
        &self,
        binding: u32,
    ) -> Result<wgpu::BindGroupEntry<'_>, WgpuRenderError> {
        Ok(wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(
                self.view
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget("missing 2D record texture"))?,
            ),
        })
    }
}

impl ViewBuffer {
    pub(super) fn upload(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
        previous: Option<&[u8]>,
    ) -> Result<(), WgpuRenderError> {
        let replaced = self.reserve(
            ctx,
            label,
            usage | wgpu::BufferUsages::COPY_DST,
            bytes.len() as u64,
        )?;
        if replaced || previous != Some(bytes) {
            ctx.write_buffer(self.buffer()?, 0, bytes);
        }
        Ok(())
    }

    pub(super) fn reserve(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        label: &'static str,
        usage: wgpu::BufferUsages,
        size: u64,
    ) -> Result<bool, WgpuRenderError> {
        if self.0.as_ref().is_some_and(|buffer| buffer.size() >= size) {
            return Ok(false);
        }
        let limits = ctx.device.limits();
        let binding_limit = if usage.contains(wgpu::BufferUsages::STORAGE) {
            limits.max_storage_buffer_binding_size
        } else {
            limits.max_uniform_buffer_binding_size
        };
        let limit = limits.max_buffer_size.min(binding_limit);
        if size > limit {
            return Err(WgpuRenderError::Capacity(label));
        }
        self.0 = Some(
            ctx.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size
                    .next_power_of_two()
                    .min(size.next_multiple_of(4096))
                    .min(limit),
                usage,
                mapped_at_creation: false,
            }),
        );
        Ok(true)
    }

    fn buffer(&self) -> Result<&wgpu::Buffer, WgpuRenderError> {
        self.0
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D lighting buffer"))
    }

    pub(super) fn binding(
        &self,
        binding: u32,
    ) -> Result<wgpu::BindGroupEntry<'_>, WgpuRenderError> {
        Ok(wgpu::BindGroupEntry {
            binding,
            resource: self.buffer()?.as_entire_binding(),
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/lighting/resources/tests.rs"]
mod tests;
