//! Packet-local geometry streams. All views reference the same rebased triangles.
use super::super::{
    Draw, DrawGeometry, DrawPipelineKey, DrawSource, NativeScene, Projection, ViewLighting,
    geometry::normal_encoding,
};
use crate::{material::SamplerDescriptor, mesh2d::dynamic::DynamicResources};
use bytemuck::{Pod, Zeroable};
use nara_core::Affine2;
use nara_render_core::{
    ViewMapping2d,
    gpu::{RenderMemoryBudget, RenderPassContext, WgpuRenderError},
};
use nara_render_data::{
    AlphaEncoding2d, AlphaMode, DynamicBlend2d, DynamicGeometry2d, DynamicVertex2d,
};
use std::ops::Range;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Instance {
    x: [f32; 2],
    y: [f32; 2],
    origin: [f32; 2],
    world_axes: [f32; 4],
    bounds: [f32; 4],
    flags: [u32; 2],
    mask_bounds: [f32; 4],
}
pub(in super::super) const LAYOUTS: [Option<wgpu::VertexBufferLayout<'static>>; 2] = [
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<DynamicVertex2d>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![0=>Float32x2,1=>Float32x2,2=>Float32x4,3=>Float32x4],
    }),
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<Instance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![4=>Float32x2,5=>Float32x2,6=>Float32x2,7=>Float32x4,8=>Float32x4,9=>Uint32x2],
    }),
];
pub(in super::super) const MASKED_LAYOUTS: [Option<wgpu::VertexBufferLayout<'static>>; 2] = [
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<DynamicVertex2d>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![0=>Float32x2,1=>Float32x2,2=>Float32x4,3=>Float32x4],
    }),
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<Instance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![4=>Float32x2,5=>Float32x2,6=>Float32x2,7=>Float32x4,8=>Float32x4,9=>Uint32x2,10=>Float32x4],
    }),
];

#[derive(Clone)]
pub(in super::super) struct DynamicBuffers {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    instances: wgpu::Buffer,
    vertex_bytes: u64,
    index_bytes: u64,
}
impl DynamicBuffers {
    pub(in super::super) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        instance: u32,
        indices: Range<u32>,
    ) {
        let stride = size_of::<Instance>() as u64;
        let start = u64::from(instance) * stride;
        pass.set_vertex_buffer(0, self.vertices.slice(0..self.vertex_bytes));
        pass.set_vertex_buffer(1, self.instances.slice(start..start + stride));
        pass.set_index_buffer(
            self.indices.slice(0..self.index_bytes),
            wgpu::IndexFormat::Uint32,
        );
        pass.draw_indexed(indices, 0, 0..1);
    }
}

pub(super) struct Source {
    pub resources: DynamicResources,
    range: Range<u32>,
    encoding: AlphaEncoding2d,
}
#[derive(Default)]
pub(super) struct DynamicBatch {
    vertices: Vec<DynamicVertex2d>,
    indices: Vec<u32>,
    instances: Vec<Instance>,
    bases: Vec<Option<u32>>,
    pub sources: Vec<Source>,
}
const LIMIT: WgpuRenderError =
    WgpuRenderError::Capacity("dynamic 2D geometry exceeds packet capacity");
impl DynamicBatch {
    pub fn clear(&mut self) {
        self.vertices.clear();
        self.indices.clear();
        self.instances.clear();
        self.bases.clear();
        self.sources.clear();
    }
    pub fn stage(
        &mut self,
        id: usize,
        geometry: &DynamicGeometry2d,
        draws: usize,
        _budget: &RenderMemoryBudget,
    ) -> Result<u32, WgpuRenderError> {
        let existing = self.bases.get(id).copied().flatten();
        let mut vertices = self.vertices.len();
        let mut indices = self.indices.len();
        if existing.is_none() {
            vertices = vertices.checked_add(geometry.vertices.len()).ok_or(LIMIT)?;
            indices = indices.checked_add(geometry.indices.len()).ok_or(LIMIT)?;
        }
        let instances = self.instances.len().checked_add(draws).ok_or(LIMIT)?;
        if [vertices, indices, instances]
            .into_iter()
            .any(|n| u32::try_from(n).is_err())
        {
            return Err(LIMIT);
        }
        self.instances.try_reserve(draws).map_err(|_| LIMIT)?;
        self.sources.try_reserve(draws).map_err(|_| LIMIT)?;
        if let Some(base) = existing {
            return Ok(base);
        }
        let base = self.indices.len() as u32;
        let vertex = self.vertices.len() as u32;
        self.vertices
            .try_reserve(geometry.vertices.len())
            .map_err(|_| LIMIT)?;
        self.indices
            .try_reserve(geometry.indices.len())
            .map_err(|_| LIMIT)?;
        self.vertices.extend_from_slice(&geometry.vertices);
        self.indices
            .extend(geometry.indices.iter().map(|i| vertex + i));
        if self.bases.len() <= id {
            let len = id.checked_add(1).ok_or(LIMIT)?;
            self.bases
                .try_reserve(len - self.bases.len())
                .map_err(|_| LIMIT)?;
            self.bases.resize(len, None);
        }
        self.bases[id] = Some(base);
        Ok(base)
    }
    pub fn push(
        &mut self,
        base: u32,
        geometry: &DynamicGeometry2d,
        resources: &DynamicResources,
        mapping: ViewMapping2d,
        affine: Affine2,
    ) -> usize {
        let source = self.sources.len();
        let draw = &geometry.draws[resources.ordinal];
        let start = base + draw.first_index;
        self.sources.push(Source {
            resources: resources.clone(),
            range: start..start + draw.index_count,
            encoding: draw.alpha_encoding,
        });
        let mask_enabled = u32::from(draw.mask_texture.is_some());
        let mask_invert = u32::from(draw.mask_invert);
        let mask_local = u32::from(draw.mask_uv_bounds.is_some());
        let draw_flags = u32::from(draw.two_color)
            | (mask_enabled << 1)
            | (mask_invert << 2)
            | (mask_local << 3);
        self.instances.push(Instance {
            x: mapping
                .world_vector_to_clip(affine.matrix2.x_axis)
                .to_array(),
            y: mapping
                .world_vector_to_clip(affine.matrix2.y_axis)
                .to_array(),
            origin: mapping.world_to_clip(affine.translation).to_array(),
            world_axes: affine.matrix2.to_cols_array(),
            bounds: draw.normal_uv_bounds,
            flags: [draw_flags, normal_encoding(&resources.normal)],
            mask_bounds: draw.mask_uv_bounds.unwrap_or([0.0, 0.0, 1.0, 1.0]),
        });
        source
    }
    pub fn upload(
        &self,
        ctx: &mut RenderPassContext<'_>,
    ) -> Result<Option<DynamicBuffers>, WgpuRenderError> {
        if self.instances.is_empty() {
            return Ok(None);
        }
        let vertices = bytemuck::cast_slice(&self.vertices);
        let indices = bytemuck::cast_slice(&self.indices);
        let instances = bytemuck::cast_slice(&self.instances);
        let [vertex_buffer, index_buffer, instance_buffer] = ctx.upload_pooled_batch([
            (
                "nara_dynamic_mesh2d_vertices",
                wgpu::BufferUsages::VERTEX,
                vertices,
            ),
            (
                "nara_dynamic_mesh2d_indices",
                wgpu::BufferUsages::INDEX,
                indices,
            ),
            (
                "nara_dynamic_mesh2d_instances",
                wgpu::BufferUsages::VERTEX,
                instances,
            ),
        ])?;
        Ok(Some(DynamicBuffers {
            vertex_bytes: vertices.len() as u64,
            index_bytes: indices.len() as u64,
            vertices: vertex_buffer,
            indices: index_buffer,
            instances: instance_buffer,
        }))
    }
    pub fn prepare(
        &self,
        native: &mut NativeScene,
        ctx: &mut RenderPassContext<'_>,
        buffers: Option<&DynamicBuffers>,
        (source, blend): (usize, DynamicBlend2d),
        (index, queued): (usize, &super::QueuedGeometry),
        lighting: &ViewLighting,
    ) -> Result<Draw, WgpuRenderError> {
        let item = &self.sources[source];
        let resources = &item.resources;
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(ctx.target.format),
            queued.alpha_mode,
            Projection::Dynamic(blend),
            queued.unlit,
        );
        key.premultiplied_texture = item.encoding == AlphaEncoding2d::Premultiplied;
        key.clip_masked = resources.mask.is_some();
        key.normal_mapped = lighting.forward() && queued.normal_candidate;
        key.flat_lit = lighting.forward() && !key.normal_mapped;
        key.use_view_lighting(lighting);
        key.stencil = lighting.stencil;
        let pipelines = native.pipelines.stock(
            ctx.gpu_context(),
            &native.textures.layout,
            key,
            native.frame,
        )?;
        let texture = native.textures.bind_texture(
            ctx,
            Some(&resources.texture),
            SamplerDescriptor::LINEAR_CLAMP,
            native.frame,
        )?;
        let mask = if key.clip_masked {
            let mask_layout = native.pipelines.dynamic_mask_layout(ctx.device).clone();
            Some(native.textures.bind_dynamic_mask(
                ctx,
                &mask_layout,
                resources.mask.as_ref(),
                native.frame,
            )?)
        } else {
            None
        };
        let surface = native.prepare_surface(
            ctx,
            key,
            &resources.normal,
            &resources.surface,
            queued.lighting_offset,
        )?;
        let instance = u32::try_from(source).map_err(|_| LIMIT)?;
        Ok(Draw {
            source: DrawSource::Aux(index),
            pipeline: pipelines.color,
            coverage_pipeline: pipelines.coverage,
            unlit: queued.unlit,
            projection: key.projection,
            geometry: DrawGeometry::Dynamic {
                buffers: buffers.ok_or(LIMIT)?.clone(),
                indices: item.range.clone(),
            },
            instances: instance..instance.checked_add(1).ok_or(LIMIT)?,
            cutoff_offset: 0,
            texture: Some(texture),
            material: mask,
            lighting: surface,
            view_binding: None,
            view_uniform_offset: None,
            immediates: None,
        })
    }
}

pub(super) fn alpha(blend: DynamicBlend2d) -> AlphaMode {
    AlphaMode::Blend(if blend == DynamicBlend2d::Additive {
        nara_asset::BlendMode::Additive
    } else {
        nara_asset::BlendMode::Premultiplied
    })
}

#[test]
fn dynamic_mesh2d_staging_checks_overflow_and_reuses_across_views() {
    let mut batch = DynamicBatch::default();
    let geometry = DynamicGeometry2d {
        vertices: vec![DynamicVertex2d::default(); 3],
        indices: vec![2, 1, 0],
        ..Default::default()
    };
    let budget = RenderMemoryBudget {
        frame_ring_max_slots: Some(0),
        ..Default::default()
    };
    assert!(matches!(
        batch.stage(0, &geometry, usize::MAX, &budget),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert!(batch.vertices.is_empty());
    // Pool policy is evaluated only at upload, after staging all views.
    assert_eq!(batch.stage(0, &geometry, 1, &budget).unwrap(), 0);
    assert_eq!(batch.stage(0, &geometry, 1, &budget).unwrap(), 0);
    assert_eq!(batch.stage(1, &geometry, 1, &budget).unwrap(), 3);
    assert_eq!(batch.indices, [2, 1, 0, 5, 4, 3]);
    batch.clear();
    assert!(batch.indices.is_empty());
    assert_eq!(batch.stage(1, &geometry, 1, &budget).unwrap(), 0);
}
