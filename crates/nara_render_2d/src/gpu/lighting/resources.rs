use bytemuck::{Pod, Zeroable};
use nara_core::Vec2;
use nara_render_core::{Extent2d, ExtractedView, ViewportRect, gpu::PooledTextureDescriptor};

use crate::lighting::{
    ExtractedPointLight2d, LightingSnapshot2d, MAX_DIRECTIONAL_LIGHTS_2D, MAX_LIGHTS_2D,
    SHADOW_OVERSCAN, view_world_bounds,
};

use super::{RenderPassContext, WgpuRenderError};

pub(super) const TILE_WIDTH: u32 = 16;
pub(super) const TILE_WORDS: u32 = MAX_LIGHTS_2D.div_ceil(32) as u32;
const MAX_FIELD_AXIS: u32 = 1024;
pub(super) const JUMP_COUNT: u32 = MAX_FIELD_AXIS.ilog2();
pub(super) const SEED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
pub(super) const DISTANCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;

pub(super) fn tile_grid(viewport: ViewportRect) -> [u32; 2] {
    [viewport.physical_width, viewport.physical_height]
        .map(|dimension| dimension.div_ceil(TILE_WIDTH))
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct ShadowGrid {
    pub(in crate::gpu) extent: Extent2d,
    pub(super) coordinates: [f32; 4],
}

impl ShadowGrid {
    pub(in crate::gpu) fn for_view(
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
    ) -> Option<Self> {
        if lighting.occluders().is_empty() {
            return None;
        }
        let mapping = view.mapping_2d()?;
        let (min, _) = view_world_bounds(mapping, SHADOW_OVERSCAN)?;
        let matrix = mapping.clip_to_world_matrix();
        // Derive scale independently of translation to keep the cache key bit-stable.
        let half = matrix.x_axis.truncate().abs() + matrix.y_axis.truncate().abs();
        let span = (half * (1.0 + 2.0 * SHADOW_OVERSCAN)).as_dvec2() * 2.0;
        let x = matrix.x_axis.truncate().as_dvec2().length();
        let y = matrix.y_axis.truncate().as_dvec2().length();
        let pixels = view.viewport.extent();
        let world_per_pixel =
            (2.0 * x / f64::from(pixels.width)).min(2.0 * y / f64::from(pixels.height));
        let texel = world_per_pixel.max(span.max_element() / f64::from(MAX_FIELD_AXIS));
        let size = (span / texel).ceil().clamp(
            Vec2::ONE.as_dvec2(),
            Vec2::splat(MAX_FIELD_AXIS as f32).as_dvec2(),
        );
        let texel = (span / size).as_vec2();
        // Anchor on the camera center so odd extents do not place a snap boundary at zero.
        let center = matrix.z_axis.truncate().as_dvec2();
        let snapped = (((center / texel.as_dvec2()).round() - (size * 0.5).floor())
            * texel.as_dvec2())
        .as_vec2();
        // Very small viewports may have less than half a texel of overscan.
        let (lo, hi) = view_world_bounds(mapping, 0.0)?;
        let covered = snapped.cmple(lo) & (snapped + texel * size.as_vec2()).cmpge(hi);
        let min = Vec2::select(covered, snapped, min);
        (texel.is_finite() && texel.cmpgt(Vec2::ZERO).all()).then_some(Self {
            extent: Extent2d {
                width: size.x as u32,
                height: size.y as u32,
            },
            coordinates: [min.x, min.y, texel.x, texel.y],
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
    _padding: u32,
    directional: [GpuDirectionalLight; MAX_DIRECTIONAL_LIGHTS_2D],
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct GpuDirectionalLight {
    to_source: [f32; 2],
    distance: f32,
    angular_slope: f32,
    radiance: [f32; 3],
    _padding: f32,
    normal_direction: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct GpuLight {
    position: [f32; 2],
    radius: f32,
    source_radius: f32,
    radiance: [f32; 3],
    _padding: f32,
    cone: [f32; 4],
}

impl GpuLight {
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
            _padding: 0.0,
            cone,
        }
    }
}

#[derive(PartialEq)]
pub(super) struct ViewData {
    uniform: LightingUniform,
    lights: Vec<GpuLight>,
    contours: Vec<Vec<Vec2>>,
    tile_bytes: u64,
}

impl ViewData {
    pub(super) fn same_field(&self, other: &Self) -> bool {
        self.uniform.field == other.uniform.field
            && self.uniform.field_extent == other.uniform.field_extent
            && self.contours == other.contours
    }
    pub(super) fn capture(
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        grid: Option<ShadowGrid>,
    ) -> Result<Self, WgpuRenderError> {
        let mapping = view.mapping_2d().ok_or(WgpuRenderError::InvalidTarget(
            "2D lighting requires a 2D view",
        ))?;
        let rect = view.viewport;
        let matrix = |m: nara_core::Mat3| m.to_cols_array_2d().map(|[x, y, z]| [x, y, z, 0.0]);
        let has_blocker = |light: ExtractedPointLight2d| {
            grid.is_some()
                && light.shadow.casts_shadows
                && lighting
                    .occluders()
                    .iter()
                    .any(|blocker| blocker.overlaps_light(light))
        };
        let mut lights: Vec<_> = lighting
            .point_lights()
            .iter()
            .map(|&light| GpuLight::new(light, [0.0; 4], has_blocker(light)))
            .collect();
        lights.extend(lighting.spot_lights().iter().map(|spot| {
            GpuLight::new(
                spot.light,
                [
                    spot.direction.x,
                    spot.direction.y,
                    spot.inner_cos,
                    spot.outer_cos,
                ],
                has_blocker(spot.light),
            )
        }));
        let contours = if grid.is_some() {
            lighting
                .occluders()
                .iter()
                .map(|blocker| blocker.vertices().collect())
                .collect()
        } else {
            Vec::new()
        };
        let mut directional = [GpuDirectionalLight::zeroed(); MAX_DIRECTIONAL_LIGHTS_2D];
        for (gpu, light) in directional.iter_mut().zip(lighting.directional_lights()) {
            let ray = -light.direction;
            let (height, horizontal) = light.elevation.sin_cos();
            let xy = ray * horizontal.max(0.0);
            *gpu = GpuDirectionalLight {
                to_source: ray.to_array(),
                distance: if grid.is_some() && light.casts_shadows {
                    light.shadow_distance
                } else {
                    0.0
                },
                angular_slope: light.angular_radius.tan(),
                radiance: light.radiance.to_array(),
                _padding: 0.0,
                normal_direction: [xy.x, xy.y, height, 0.0],
            };
        }
        let uniform = LightingUniform {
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
            light_count: lights.len() as u32,
            field_extent: grid.map_or([0; 2], |grid| [grid.extent.width, grid.extent.height]),
            directional_count: lighting.directional_lights().len() as u32,
            _padding: 0,
            directional,
        };
        let [columns, rows] = tile_grid(rect);
        let tile_bytes = if lights.is_empty() {
            4
        } else {
            u64::from(columns) * u64::from(rows) * u64::from(TILE_WORDS) * 4
        };
        Ok(Self {
            uniform,
            lights,
            contours,
            tile_bytes,
        })
    }
}

#[derive(Default)]
pub(super) struct GpuView {
    pub(super) last_used: u64,
    pub(super) data: Option<ViewData>,
    pub(super) uniform: ViewBuffer,
    pub(super) lights: ViewBuffer,
    pub(super) tiles: ViewBuffer,
    pub(super) seeds: ViewBuffer,
    scratch: super::seed_raster::SeedRasterScratch,
    standalone_seeds: Option<[wgpu::TextureView; 2]>,
    distance: Option<(Extent2d, wgpu::TextureView)>,
    pub(super) shadow_valid: bool,
}

impl GpuView {
    pub(super) fn light_count(&self) -> usize {
        self.data.as_ref().map_or(0, |capture| capture.lights.len())
    }

    pub(super) fn update(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        frame: u64,
        data: ViewData,
    ) -> Result<(), WgpuRenderError> {
        self.last_used = frame;
        if self.data.as_ref() == Some(&data) {
            return Ok(());
        }
        let old = self.data.take();
        let old = old.as_ref();
        // Compare the full geometry key to avoid hash collisions. Light radiance,
        // cone and position changes do not invalidate an unchanged world grid.
        let same_field = old.is_some_and(|old| old.same_field(&data));
        self.shadow_valid &= same_field;
        self.uniform.upload(
            ctx,
            "nara_2d_light_view",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&data.uniform),
            old.map(|old| bytemuck::bytes_of(&old.uniform)),
        )?;
        let storage = wgpu::BufferUsages::STORAGE;
        // The binding remains valid when the shader's loop is empty.
        let dummy_light = GpuLight::zeroed();
        let lights = if data.lights.is_empty() {
            std::slice::from_ref(&dummy_light)
        } else {
            &data.lights
        };
        self.lights.upload(
            ctx,
            "nara_2d_local_lights",
            storage,
            bytemuck::cast_slice(lights),
            old.map(|old| bytemuck::cast_slice(&old.lights)),
        )?;
        self.tiles
            .reserve(ctx, "nara_2d_tile_masks", storage, data.tile_bytes)?;
        if !data.contours.is_empty() && !same_field {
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
        self.data = Some(data);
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
            })
            .create_view(&Default::default())
        };
        if self
            .distance
            .as_ref()
            .is_none_or(|(extent, _)| *extent != grid.extent)
        {
            self.distance = Some((grid.extent, allocate(distance)));
            self.standalone_seeds = None;
            self.shadow_valid = false;
        }
        ShadowViews {
            distance: self.distance.as_ref().unwrap().1.clone(),
            residency: seeds.map_or([None; 2], |entries| {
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

impl ViewBuffer {
    fn upload(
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

    fn reserve(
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
        self.0 = Some(ctx.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: size.next_power_of_two().min(limit),
            usage,
            mapped_at_creation: false,
        }));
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
