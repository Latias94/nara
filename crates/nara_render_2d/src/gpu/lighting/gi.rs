//! Per-capture GI working sets. Only immutable pipelines are shared between views.
use super::super::{LightPass2d, PreparedLighting, resources::ViewBuffer};
use super::{
    COMPUTE, ComputeKernel, FLOAT, GI_ARRAY, LayoutEntries, LightingTier, READ_STORAGE,
    RenderPassContext, ShadowGrid, UNIFORM, WgpuRenderError, shader, texture,
};
use crate::shader::builtin::{
    GI_2D_CASCADES, GI_2D_CASCADES_CASCADE_WORKGROUP_SIZE as CASCADE,
    GI_2D_CASCADES_RESOLVE_WORKGROUP_SIZE as RESOLVE, GI_2D_RADIANCE,
    GI_2D_RADIANCE_RADIANCE_WORKGROUP_SIZE as RASTER, dispatch::dispatch_workgroups_3d,
};
use crate::{
    Gi2dFallbackReason as Reason, Gi2dResolutionScale, Gi2dSolver, Gi2dViewDiagnostics,
    Gi2dViewStatus,
    lighting::{GiCapture, GiEmitter, LightingSnapshot2d},
};
use nara_core::Vec2;
use nara_render_core::{
    ExtractedView, RenderTarget,
    gpu::{GpuAllocation, GpuContext},
};
use wgpu::{TextureFormat, TextureUsages, TextureViewDimension as Dimension};

const FORMAT: TextureFormat = TextureFormat::Rgba16Float;
const USAGE: TextureUsages = TextureUsages::TEXTURE_BINDING.union(TextureUsages::STORAGE_BINDING);
const BASE_RAYS: u32 = 16;
const RADIANCE: &str = "nara.2d.gi.radiance";
const CASCADES: &str = "nara.2d.gi.cascades";

fn probes(base: [u32; 2], level: u8) -> [u32; 2] {
    base.map(|axis| axis.div_ceil(1 << level))
}
fn area([x, y]: [u32; 2]) -> u64 {
    u64::from(x) * u64::from(y)
}
fn groups([x, y]: [u32; 2], z: u32, workgroup: [u32; 3]) -> [u32; 3] {
    dispatch_workgroups_3d([x, y, z], workgroup)
}

fn fits(limits: &wgpu::Limits, field: [u32; 2], base: [u32; 2], gi: &GiCapture) -> bool {
    let dispatch = |extent, z, group| {
        groups(extent, z, group)
            .iter()
            .all(|&n| n <= limits.max_compute_workgroups_per_dimension)
    };
    let max = limits
        .max_storage_buffer_binding_size
        .min(limits.max_buffer_size);
    // At most one branch per pair of leaves, plus the minimum dummy binding.
    let count = gi.emitters.len() as u64;
    let emitters = (count + count / 2).max(1) * size_of::<EmitterNode>() as u64;
    if limits.max_texture_array_layers < 3
        || limits.max_sampled_textures_per_shader_stage < 15
        || emitters > max
        || area(field) * 16 > max
        || field
            .into_iter()
            .any(|n| n > limits.max_texture_dimension_2d)
        || !dispatch(field, 1, RASTER)
        || !dispatch(base, 1, RESOLVE)
    {
        return false;
    }
    // Seed buffer + both JFA scratch textures + SDF + radiance + emitter
    // clearance. Include the three RGB moments, upper levels and constants.
    let mut bytes = area(field) * (16 + 32 + 4 + 8 + 4) + area(base) * 24 + emitters + 4096;
    for level in 1..gi.settings.cascade_count {
        let extent = probes(base, level);
        let layers = BASE_RAYS << (level - 1);
        if layers > limits.max_texture_array_layers || !dispatch(extent, layers, CASCADE) {
            return false;
        }
        bytes += area(extent) * u64::from(layers) * 8;
    }
    bytes <= gi.budget.bytes_per_view
}

fn admit(
    caps: &nara_render_core::gpu::DeviceCapabilityLimits,
    formats: impl Fn(TextureFormat) -> wgpu::TextureFormatFeatures,
) -> Result<(), Reason> {
    use crate::gpu::admission::{compute, storage};
    use crate::shader::builtin::{
        GI_2D_CASCADES_CASCADE_REFLECTION, GI_2D_CASCADES_RESOLVE_REFLECTION,
        GI_2D_RADIANCE_RADIANCE_REFLECTION,
    };
    for (entries, entry) in [
        (
            radiance_entries().as_slice(),
            GI_2D_RADIANCE_RADIANCE_REFLECTION,
        ),
        (&cascade_entries(5), GI_2D_CASCADES_CASCADE_REFLECTION),
        (&cascade_entries(6), GI_2D_CASCADES_RESOLVE_REFLECTION),
    ] {
        compute(entries, &entry)
            .check(caps)
            .map_err(|_| Reason::NoCompute)?;
        if !storage(entries, &formats) {
            return Err(Reason::FormatUnsupported);
        }
    }
    Ok(())
}

impl LightPass2d {
    pub(in crate::gpu) fn configure_gi(
        gpu: &GpuContext,
        view: &ExtractedView,
        lighting: &mut LightingSnapshot2d,
        tier: LightingTier,
    ) {
        let gi = lighting.gi();
        if !gi.settings.enabled {
            return;
        }
        let limits = gpu.device().limits();
        let grid = ShadowGrid::for_view_with_limits(view, lighting, Some(&limits));
        let mut result = Gi2dViewDiagnostics::default();
        let reason = if gi.settings.solver != Gi2dSolver::RadianceCascades {
            // Holographic is reserved in the authoring schema.
            Some(Reason::Disabled)
        } else if LightingTier::for_gpu(gpu) != LightingTier::Tiled {
            Some(Reason::NoCompute)
        } else if let Err(reason) = admit(&crate::gpu::admission::limits(gpu), |f| {
            crate::gpu::admission::formats(gpu, f)
        }) {
            Some(reason)
        } else if let Some(grid) = grid {
            let field = [grid.extent.width, grid.extent.height];
            let base = match gi.settings.resolution_scale {
                Gi2dResolutionScale::Half => probes(field, 1),
                Gi2dResolutionScale::Full => field,
            };
            if tier == LightingTier::Tiled && fits(&limits, field, base, gi) {
                result.probe_extent = base;
                result.cascade_count = gi.settings.cascade_count;
                None
            } else {
                Some(Reason::BudgetExceeded)
            }
        } else {
            Some(Reason::BudgetExceeded)
        };
        result.status = Gi2dViewStatus {
            solver: gi.settings.solver,
            fallback: reason,
        };
        lighting.set_gi_outcome(result);
    }

    /// Alias the device's permanent 1x1 flat normal instead of pinning a
    /// material image in the cache. Zero intensity prevents any array reads.
    pub(in crate::gpu) fn gi_fallback(
        &mut self,
        prepared: &PreparedLighting,
        flat: &wgpu::TextureView,
    ) {
        if prepared.tier == LightingTier::Tiled
            && let Some(pipeline) = self.pipelines.get_mut(&prepared.tier)
        {
            pipeline.gi_fallback.get_or_insert_with(|| {
                flat.texture().create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(Dimension::D2Array),
                    ..Default::default()
                })
            });
        }
    }

    pub(in crate::gpu) fn discard_gi(&mut self, target: Option<RenderTarget>) {
        for ((id, _), views) in &mut self.views {
            if target.is_none_or(|target| target == *id) {
                for view in views.iter_mut().filter(|v| v.last_used == self.frame) {
                    view.gi = None;
                }
            }
        }
    }

    pub(in crate::gpu) fn solve_gi(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        prepared: &PreparedLighting,
    ) -> Result<(), WgpuRenderError> {
        let gi = lighting.gi();
        if !gi.active() || prepared.tier != LightingTier::Tiled {
            return Ok(());
        }
        let Some(grid) =
            ShadowGrid::for_view_with_limits(view, lighting, Some(&ctx.device.limits()))
        else {
            return Ok(());
        };
        let capture = self
            .views
            .get_mut(&prepared.key)
            .and_then(|v| v.get_mut(prepared.slot))
            .ok_or(WgpuRenderError::InvalidTarget("missing GI view"))?;
        let field = [grid.extent.width, grid.extent.height];
        let shape = (field, gi.outcome);
        if capture.gi.as_ref().is_none_or(|cache| cache.shape != shape) {
            capture.gi = Some(Box::new(Cache::new(ctx, shape)?));
        }
        let cache = capture
            .gi
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("missing GI working set"))?;
        if cache.valid {
            return Ok(());
        }
        let kernels = self
            .pipelines
            .get_mut(&prepared.tier)
            .ok_or(WgpuRenderError::InvalidTarget("missing GI pipelines"))?
            .gi
            .get_or_insert_with(|| Kernels::new(ctx));
        let sdf = prepared
            .distance
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget("missing GI distance field"))?;
        if !cache.emission_valid {
            ctx.record_scope(RADIANCE, |ctx| cache.raster(ctx, kernels, grid, gi))?;
            cache.emission_valid = true;
        }
        ctx.record_scope(CASCADES, |ctx| cache.solve(ctx, kernels, grid, sdf))?;
        cache.valid = true;
        Ok(())
    }
}

/// Depth-first nodes use absolute escape indices so the GPU walk needs no
/// stack. Groups of up to four sources are cheaper to evaluate directly.
#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct EmitterNode {
    center: [f32; 2],
    half_extent: [f32; 2],
    inverse: [f32; 4],
    shape: [f32; 2],
    escape: u32,
    padding: u32,
    color: [f32; 4],
    corners: [f32; 4],
}

fn pack_emitters(out: &mut Vec<EmitterNode>, emitters: &mut [GiEmitter], origin: Vec2) {
    if emitters.len() <= 4 {
        out.extend(emitters.iter().map(|e| {
            let det = e.x.perp_dot(e.y);
            EmitterNode {
                center: (e.origin - origin).to_array(),
                half_extent: (e.x.abs() + e.y.abs()).to_array(),
                inverse: [e.y.y / det, -e.y.x / det, -e.x.y / det, e.x.x / det],
                shape: e.shape,
                color: e.color,
                corners: e.corners,
                ..Default::default()
            }
        }));
        return;
    }
    let (min, max) = emitters.iter().fold(
        (Vec2::splat(f32::INFINITY), Vec2::splat(f32::NEG_INFINITY)),
        |(min, max), e| {
            let half = e.x.abs() + e.y.abs();
            let center = e.origin - origin;
            (min.min(center - half), max.max(center + half))
        },
    );
    let half = (max - min) * 0.5;
    let axis = usize::from(half.y > half.x);
    let mid = emitters.len() / 2;
    emitters.select_nth_unstable_by(mid, |a, b| a.origin[axis].total_cmp(&b.origin[axis]));
    let branch = out.len();
    out.push(EmitterNode {
        center: (min + half).to_array(),
        half_extent: half.to_array(),
        ..Default::default()
    });
    let (left, right) = emitters.split_at_mut(mid);
    pack_emitters(out, left, origin);
    pack_emitters(out, right, origin);
    out[branch].escape = out.len() as u32;
}

type Shape = ([u32; 2], Gi2dViewDiagnostics);
pub(in crate::gpu::lighting) struct Cache {
    shape: Shape,
    pub(in crate::gpu::lighting) valid: bool,
    pub(in crate::gpu::lighting) emission_valid: bool,
    pub(super) allocation: GpuAllocation,
    pub(super) output: wgpu::TextureView,
    emission: wgpu::TextureView,
    dummy_parent: wgpu::TextureView,
    levels: Vec<wgpu::TextureView>,
    params: Vec<ViewBuffer>,
    sources: ViewBuffer,
    raster_params: ViewBuffer,
    clearance: ViewBuffer,
}
impl Cache {
    fn new(ctx: &mut RenderPassContext<'_>, shape: Shape) -> Result<Self, WgpuRenderError> {
        let (field, info) = shape;
        let mut allocate = |[width, height]: [u32; 2], layers| {
            ctx.create_texture(&wgpu::TextureDescriptor {
                label: Some(CASCADES),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: layers,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: USAGE,
                view_formats: &[],
            })
            .create_view(&Default::default())
        };
        let output = allocate(info.probe_extent, 3);
        let emission = allocate(field, 1);
        let dummy_parent = emission
            .texture()
            .create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(Dimension::D2Array),
                ..Default::default()
            });
        let levels = (1..info.cascade_count)
            .map(|i| allocate(probes(info.probe_extent, i), BASE_RAYS << (i - 1)))
            .collect();
        let mut clearance = ViewBuffer::default();
        clearance.reserve(ctx, RADIANCE, wgpu::BufferUsages::STORAGE, area(field) * 4)?;
        Ok(Self {
            shape,
            valid: false,
            emission_valid: false,
            allocation: GpuAllocation::default(),
            output,
            emission,
            dummy_parent,
            levels,
            params: (0..info.cascade_count)
                .map(|_| ViewBuffer::default())
                .collect(),
            sources: ViewBuffer::default(),
            raster_params: ViewBuffer::default(),
            clearance,
        })
    }
    fn raster(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        kernels: &mut Kernels,
        grid: ShadowGrid,
        gi: &GiCapture,
    ) -> Result<(), WgpuRenderError> {
        let [x, y, dx, dy] = grid.coordinates;
        let mut data = Vec::with_capacity(gi.emitters.len().max(1));
        pack_emitters(&mut data, &mut gi.emitters.to_vec(), Vec2::new(x, y));
        let params = [
            data.len() as u32,
            gi.settings.max_radiance.to_bits(),
            dx.to_bits(),
            dy.to_bits(),
        ];
        if data.is_empty() {
            data.push(EmitterNode::default());
        }
        self.sources.upload(
            ctx,
            RADIANCE,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&data),
            None,
        )?;
        self.raster_params.upload(
            ctx,
            RADIANCE,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&params),
            None,
        )?;
        kernels.radiance.dispatch(
            ctx,
            [Some(self.allocation.id())],
            groups(self.shape.0, 1, RASTER),
            &[
                self.raster_params.binding(0)?,
                self.sources.binding(1)?,
                texture(2, &self.emission),
                self.clearance.binding(3)?,
            ],
        );
        Ok(())
    }
    fn solve(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        kernels: &mut Kernels,
        grid: ShadowGrid,
        sdf: &wgpu::TextureView,
    ) -> Result<(), WgpuRenderError> {
        let ([width, height], info) = self.shape;
        let [_, _, dx, dy] = grid.coordinates;
        let span = Vec2::new(width as f32 * dx, height as f32 * dy);
        let base = info.probe_extent;
        let first = 3. * (span.x / base[0] as f32).max(span.y / base[1] as f32);
        for i in (0..info.cascade_count).rev() {
            let size = probes(base, i);
            let upper = probes(base, i + 1);
            let last = i + 1 == info.cascade_count;
            let near = if i == 0 {
                0.
            } else {
                first * (1u32 << (2 * (i - 1))) as f32
            };
            let far = if last {
                span.length()
            } else {
                first * (1u32 << (2 * i)) as f32
            };
            let rays = BASE_RAYS << i;
            let params = [
                size[0],
                size[1],
                upper[0],
                upper[1],
                span.x.to_bits(),
                span.y.to_bits(),
                dx.to_bits(),
                dy.to_bits(),
                near.to_bits(),
                far.to_bits(),
                rays,
                u32::from(last),
            ];
            let index = usize::from(i);
            let uniform = &mut self.params[index];
            uniform.upload(
                ctx,
                CASCADES,
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&params),
                None,
            )?;
            let parent = self.levels.get(index).unwrap_or(&self.dummy_parent);
            let (kernel, output, dispatch) = if i == 0 {
                (
                    &mut kernels.resolve,
                    texture(6, &self.output),
                    groups(size, 1, RESOLVE),
                )
            } else {
                (
                    &mut kernels.cascade,
                    texture(5, &self.levels[index - 1]),
                    groups(size, rays / 2, CASCADE),
                )
            };
            kernel.dispatch(
                ctx,
                [Some(self.allocation.id())],
                dispatch,
                &[
                    uniform.binding(0)?,
                    texture(1, sdf),
                    texture(2, &self.emission),
                    self.clearance.binding(3)?,
                    texture(4, parent),
                    output,
                ],
            );
        }
        Ok(())
    }
}

fn radiance_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    COMPUTE.sequential([
        UNIFORM,
        READ_STORAGE,
        LayoutEntries::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            FORMAT,
            Dimension::D2,
        ),
        LayoutEntries::storage::<()>(false, false),
    ])
}
fn cascade_entries(output: u32) -> [wgpu::BindGroupLayoutEntry; 6] {
    [
        COMPUTE.at(0, UNIFORM),
        COMPUTE.at(1, FLOAT),
        COMPUTE.at(2, FLOAT),
        COMPUTE.at(3, READ_STORAGE),
        COMPUTE.at(4, GI_ARRAY),
        COMPUTE.at(
            output,
            LayoutEntries::storage_texture(
                wgpu::StorageTextureAccess::WriteOnly,
                FORMAT,
                Dimension::D2Array,
            ),
        ),
    ]
}
pub(super) struct Kernels {
    radiance: ComputeKernel,
    cascade: ComputeKernel,
    resolve: ComputeKernel,
}
impl Kernels {
    fn new(ctx: &RenderPassContext<'_>) -> Self {
        let device = ctx.device;
        let cache = ctx.pipeline_cache();
        let raster = shader(device, RADIANCE, GI_2D_RADIANCE());
        let rc = shader(device, CASCADES, GI_2D_CASCADES());
        Self {
            radiance: ComputeKernel::new(device, cache, &raster, "radiance", &radiance_entries()),
            cascade: ComputeKernel::new(device, cache, &rc, "cascade", &cascade_entries(5)),
            resolve: ComputeKernel::new(device, cache, &rc, "resolve", &cascade_entries(6)),
        }
    }
    pub(super) fn begin_frame(&mut self) {
        for kernel in [&mut self.radiance, &mut self.cascade, &mut self.resolve] {
            kernel.groups.begin_frame();
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/lighting/gi.rs"]
mod tests;
