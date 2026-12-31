use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Color, Vec2, Vec3};
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::gpu::WgpuRenderError;

use crate::{River3d, RiverControlPoint3d, Water3d, gpu::immutable_buffer};

const CROSS_SECTIONS: u32 = 12;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    position: [f32; 3],
    uv: [f32; 2],
    channel: [f32; 4],
    tint: [f32; 4],
}

pub(super) const VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: size_of::<Vertex>() as u64,
    step_mode: wgpu::VertexStepMode::Vertex,
    attributes: &wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x2, 2 => Float32x4, 3 => Float32x4],
};

pub(super) const GRID_VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: 0,
    ..VERTEX_LAYOUT
};

pub(super) struct RiverRibbon {
    pub authored: River3d,
    pub anchor: [f64; 3],
    pub bounds: Aabb3d,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
    gpu: Option<RiverBuffers>,
}

#[derive(Clone)]
pub(super) struct RiverBuffers {
    epoch: nara_render_core::gpu::GpuEpoch,
    pub vertices: wgpu::Buffer,
    pub indices: wgpu::Buffer,
    pub count: u32,
}

impl RiverRibbon {
    pub fn new(river: &River3d) -> Option<Self> {
        let (anchor, points) = river.local_stations()?;
        if points.len() > u32::MAX as usize / (CROSS_SECTIONS as usize * 6) {
            return None;
        }
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut distance = 0.0;
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        let across = |from: RiverControlPoint3d, to: RiverControlPoint3d| {
            let delta = to.position - from.position;
            Vec3::new(-delta.z, 0.0, delta.x).try_normalize()
        };
        for (i, &point) in points.iter().enumerate() {
            let previous = points[i.saturating_sub(1)];
            let next = points[(i + 1).min(points.len() - 1)];
            let a = across(previous, point);
            let b = across(point, next);
            let side = match (a, b) {
                (Some(a), Some(b)) => (a + b).normalize_or(b),
                (a, b) => a.or(b).unwrap_or(Vec3::X),
            };
            distance += point.position.distance(previous.position);
            for j in 0..=CROSS_SECTIONS {
                let cross = 2.0 * j as f32 / CROSS_SECTIONS as f32 - 1.0;
                let position = point.position + side * (point.half_width.max(0.01) * cross);
                min = min.min(position);
                max = max.max(position);
                vertices.push(Vertex {
                    position: position.to_array(),
                    uv: [distance, cross],
                    channel: [
                        point.bed_depth.max(0.0),
                        point.flow_speed,
                        point.rapids.clamp(0.0, 1.0),
                        point.shoreline_ice_bias.clamp(0.0, 1.0),
                    ],
                    tint: [
                        point.tint.r,
                        point.tint.g,
                        point.tint.b,
                        point.clarity.clamp(0.0, 1.0),
                    ],
                });
                if i > 0 && j < CROSS_SECTIONS {
                    let current = i as u32 * (CROSS_SECTIONS + 1) + j;
                    let before = current - (CROSS_SECTIONS + 1);
                    indices.extend([
                        before,
                        current,
                        before + 1,
                        before + 1,
                        current,
                        current + 1,
                    ]);
                }
            }
        }
        if distance <= 0.0 {
            return None;
        }
        let pad = Vec3::splat(0.25);
        Some(Self {
            authored: river.clone(),
            anchor,
            bounds: Aabb3d::new(min - pad, max + pad)?,
            vertices,
            indices,
            gpu: None,
        })
    }

    pub fn material(&self) -> Water3d {
        Water3d {
            size: Vec2::new(
                self.bounds.max().x - self.bounds.min().x,
                self.bounds.max().z - self.bounds.min().z,
            ),
            subdivisions: 1,
            wave_amplitude: 0.035,
            foam_depth: 0.12,
            deep_color: Color::rgb(0.015, 0.08, 0.12),
            render_layers: self.authored.render_layers,
            ..Default::default()
        }
    }

    pub(super) fn clear_gpu(&mut self) {
        self.gpu = None;
    }
    pub fn buffers(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<RiverBuffers, WgpuRenderError> {
        let epoch = gpu.gpu_context().epoch();
        if let Some(buffers) = &self.gpu
            && buffers.epoch == epoch
        {
            return Ok(buffers.clone());
        }
        self.clear_gpu();
        let buffers = RiverBuffers {
            epoch,
            vertices: immutable_buffer(
                gpu,
                "nara_river_vertices",
                wgpu::BufferUsages::VERTEX,
                bytemuck::cast_slice(&self.vertices),
            )?,
            indices: immutable_buffer(
                gpu,
                "nara_river_indices",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(&self.indices),
            )?,
            count: self.indices.len() as u32,
        };
        self.gpu = Some(buffers.clone());
        Ok(buffers)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/water_river.rs"]
mod tests;
