use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_asset::Handle;
use nara_core::{Color, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{Component, Resource, World};
use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    RenderFramePacket, RenderImage2d, RenderTarget,
    gpu::{GpuContext, GpuWorkStatus, WgpuImageOutput, WgpuRenderError},
    shader::builtin::WATER_3D,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Transform3d;

use crate::gpu::{
    SurfaceExtraction, SurfacePipeline, UniformBytes, ViewUniform, buffer_layout, finite,
    grid_cell, immutable_buffer, padded_mat3, rgb, uniform_entry,
};

/// A finite local XZ water surface. Size is measured before wave displacement.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(Transform3d)]
pub struct Water3d {
    pub size: Vec2,
    pub subdivisions: u32,
    pub shallow_color: Color,
    pub deep_color: Color,
    /// Per-channel Beer-Lambert extinction in inverse world units.
    pub absorption: Vec3,
    pub foam_color: Color,
    /// Maximum perpendicular distance from the water surface that receives contact foam.
    pub foam_depth: f32,
    pub wave_amplitude: f32,
    /// Base wave number in radians per local unit.
    pub wave_frequency: f32,
    /// Base phase velocity in radians per virtual second.
    pub wave_speed: f32,
    /// Maximum distortion scale relative to the viewport dimensions.
    pub refraction_strength: f32,
    pub fresnel_f0: f32,
    pub roughness: f32,
    /// A mirrored camera's submitted output, published via [`WaterPlanarReflections`].
    /// Use a dedicated target that fills its texture with the reflected view.
    pub planar_reflection: Option<Handle<RenderImage2d>>,
    /// Mirrors the reflection UV horizontally (`1 - u`), matching standard right-handed
    /// mirrored reflection cameras. Set `false` if the reflection target is pre-flipped.
    pub planar_reflection_flip_x: bool,
    pub render_layers: RenderLayers,
}

impl Default for Water3d {
    fn default() -> Self {
        Self {
            size: Vec2::splat(20.0),
            subdivisions: 32,
            shallow_color: Color::rgb(0.06, 0.45, 0.38),
            deep_color: Color::rgb(0.008, 0.055, 0.10),
            absorption: Vec3::new(0.8, 0.30, 0.14),
            foam_color: Color::rgb(0.82, 0.95, 0.94),
            foam_depth: 0.35,
            wave_amplitude: 0.10,
            wave_frequency: 1.2,
            wave_speed: 1.0,
            refraction_strength: 0.025,
            fresnel_f0: 0.02,
            roughness: 0.16,
            planar_reflection: None,
            planar_reflection_flip_x: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

#[derive(Clone)]
struct PlanarReflection {
    device: wgpu::Device,
    output: WgpuImageOutput,
}

/// Leases for planar reflection targets rendered by a mirrored camera on the same renderer.
/// Publish its submitted output before rendering the water destination. When a target is missing
/// or its device is retired, the feature uses procedural sky reflection.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(HashMap<Handle<RenderImage2d>, PlanarReflection>);

impl WaterPlanarReflections {
    pub fn publish(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        if output
            .producer()
            .is_none_or(|producer| producer.ticket().epoch != gpu.epoch())
            || !reflection_is_live(&output)
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection {
                device: gpu.device().clone(),
                output,
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, image: Handle<RenderImage2d>) -> Option<WgpuImageOutput> {
        self.0.remove(&image).map(|reflection| reflection.output)
    }
}

fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterUniform {
    view: ViewUniform,
    inv_view_proj: [[f32; 4]; 4],
    world_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    world_normal_to_view: [[f32; 4]; 3],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    attachment: [f32; 4],
    geometry: [f32; 4],
    phase: [f32; 4],
    shallow: [f32; 4],
    deep: [f32; 4],
    absorption: [f32; 4],
    foam: [f32; 4],
    optical: [f32; 4],
}

struct WaterGrid {
    indices: wgpu::Buffer,
    count: u32,
}

struct WaterGpu {
    pipeline: SurfacePipeline,
    sampler: wgpu::Sampler,
    grids: HashMap<u32, WaterGrid>,
}

impl WaterGpu {
    fn new(device: &wgpu::Device) -> Self {
        let texture = |binding, sample_type| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let pipeline = SurfacePipeline::new(
            device,
            "nara_water3d",
            WATER_3D,
            &[
                buffer_layout(0, wgpu::BufferBindingType::Uniform),
                texture(1, wgpu::TextureSampleType::Float { filterable: false }),
                texture(2, wgpu::TextureSampleType::Depth),
                texture(3, wgpu::TextureSampleType::Float { filterable: true }),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_water3d_reflection"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            sampler,
            grids: HashMap::new(),
        }
    }

    fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        resolution: u32,
    ) -> Result<&WaterGrid, WgpuRenderError> {
        use std::collections::hash_map::Entry;

        Ok(match self.grids.entry(resolution) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mesh: Vec<_> = (0..resolution)
                    .flat_map(|z| {
                        (0..resolution).flat_map(move |x| grid_cell(x, z, resolution + 1))
                    })
                    .collect();
                entry.insert(WaterGrid {
                    indices: immutable_buffer(
                        gpu,
                        "nara_water3d_indices",
                        wgpu::BufferUsages::INDEX,
                        bytemuck::cast_slice(&mesh),
                    )?,
                    count: mesh.len() as u32,
                })
            }
        })
    }
}

struct WaterDraw {
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    count: u32,
}

/// Composites water with the opaque scene's color and single-sample reverse-Z depth snapshots.
#[derive(Default)]
pub struct WaterFeature3d {
    extraction: SurfaceExtraction<Water3d>,
    reflections: HashMap<Handle<RenderImage2d>, PlanarReflection>,
    elapsed: f64,
    gpu: Option<WaterGpu>,
    pipeline: Option<wgpu::RenderPipeline>,
    bytes: UniformBytes,
    pending: Vec<(u32, u64, Option<wgpu::TextureView>)>,
    draws: Vec<WaterDraw>,
}

impl RenderFeature3d for WaterFeature3d {
    fn needs_scene_color(&self) -> bool {
        true
    }
    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.extraction.capture(world, frame);
        self.elapsed = frame
            .captured_time()
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .map_or(0.0, |time| time.elapsed_seconds());
        self.reflections.clear();
        if let Some(reflections) = world.get_resource::<WaterPlanarReflections>() {
            for surface in &self.extraction.surfaces {
                if let Some(handle) = surface.component.planar_reflection
                    && RenderTarget::Image(handle) != frame.logical_target()
                    && RenderTarget::Image(handle) != frame.target().logical_id()
                    && let Some(reflection) = reflections.0.get(&handle)
                    && reflection_is_live(&reflection.output)
                {
                    self.reflections
                        .entry(handle)
                        .or_insert_with(|| reflection.clone());
                }
            }
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.draws.clear();
        self.bytes.clear();
        self.pending.clear();
        let Some(&mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(view);
        let world_normal_to_view = padded_mat3(view_normal_matrix(view));
        let vp = view.viewport;
        let viewport = [
            vp.physical_x as f32,
            vp.physical_y as f32,
            vp.physical_width as f32,
            vp.physical_height as f32,
        ];
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        for surface in &self.extraction.surfaces {
            let water = surface.component;
            if !mask.intersects(water.render_layers)
                || !water.size.is_finite()
                || water.size.min_element() <= 0.0
            {
                continue;
            }
            let reflection = water
                .planar_reflection
                .and_then(|handle| self.reflections.get(&handle))
                .filter(|reflection| &reflection.device == gpu.device())
                .and_then(|reflection| reflection.output.native_view().cloned());
            let resolution = water.subdivisions.clamp(2, 256);
            let phase = f64::from(finite(water.wave_speed, 1.0)) * self.elapsed;
            let phase = [1.0, 1.37, 1.79, 0.0]
                .map(|octave| (phase * octave).rem_euclid(std::f64::consts::TAU) as f32);
            let max_freq = (1.0e5 / water.size.max_element().max(1.0)).min(1024.0);
            let wave_amplitude = finite(water.wave_amplitude, 0.1).clamp(0.0, 1024.0);
            let wave_frequency = finite(water.wave_frequency, 1.2).clamp(0.0, max_freq);
            let reflection_mode = if reflection.is_some() {
                if water.planar_reflection_flip_x {
                    -1.0
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let uniform = WaterUniform {
                view: view_uniform,
                inv_view_proj: view.inv_view_proj.to_cols_array_2d(),
                world_from_local: Mat4::from(surface.world_from_local).to_cols_array_2d(),
                normal_from_local: padded_mat3(
                    Mat3::from(surface.local_from_world.matrix3).transpose(),
                ),
                world_normal_to_view,
                viewport,
                scene_bounds: view.scene_color_bounds.to_array(),
                attachment: [width, height, width.recip(), height.recip()],
                geometry: [
                    water.size.x,
                    water.size.y,
                    resolution as f32,
                    wave_amplitude,
                ],
                phase: [phase[0], phase[1], phase[2], wave_frequency],
                shallow: rgb(water.shallow_color).extend(0.0).to_array(),
                deep: rgb(water.deep_color).extend(0.0).to_array(),
                absorption: water
                    .absorption
                    .map(|value| finite(value, 0.0).max(0.0))
                    .extend(0.0)
                    .to_array(),
                foam: rgb(water.foam_color)
                    .extend(finite(water.foam_depth, 0.35).max(0.0))
                    .to_array(),
                optical: [
                    finite(water.refraction_strength, 0.025).clamp(0.0, 1.0),
                    finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
                    finite(water.roughness, 0.16).clamp(0.045, 1.0),
                    reflection_mode,
                ],
            };
            self.pending
                .push((resolution, self.bytes.push(&uniform, alignment), reflection));
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
            return Err(WgpuRenderError::InvalidTarget(
                "Water3d requires opaque color and depth snapshots",
            ));
        };
        let state = self.gpu.get_or_insert_with(|| WaterGpu::new(gpu.device()));
        let uniforms = self.bytes.upload(gpu, "nara_water3d_uniforms")?;
        self.pipeline = Some(
            state
                .pipeline
                .pipeline(gpu.device(), "nara_water3d", view.into()),
        );
        for (resolution, offset, reflection) in self.pending.drain(..) {
            let grid = state.grid(gpu, resolution)?;
            let index = grid.indices.clone();
            let count = grid.count;
            let entries = [
                uniform_entry::<WaterUniform>(&uniforms, offset),
                texture_entry(1, color),
                texture_entry(2, depth),
                texture_entry(3, reflection.as_ref().unwrap_or(color)),
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&state.sampler),
                },
            ];
            let bindings = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_water3d"),
                layout: &state.pipeline.bindings,
                entries: &entries,
            });
            self.draws.push(WaterDraw {
                bindings,
                index,
                count,
            });
        }
        Ok(())
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            pass.set_pipeline(pipeline);
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &[]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..draw.count, 0, 0..1);
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.draws.clear();
        self.pending.clear();
        self.reflections.clear();
        self.gpu = None;
    }
}

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn view_normal_matrix(view: &RenderFeature3dView<'_>) -> Mat3 {
    if let Some(matrix) = view
        .view
        .mapping_3d()
        .and_then(|mapping| mapping.world_to_view_normal_matrix())
    {
        return matrix;
    }
    let near = view.inv_view_proj.project_point3(Vec3::Z);
    let right = (view.inv_view_proj.project_point3(Vec3::X + Vec3::Z) - near).normalize_or(Vec3::X);
    let up = (view.inv_view_proj.project_point3(Vec3::Y + Vec3::Z) - near).normalize_or(Vec3::Y);
    Mat3::from_cols(right, up, right.cross(up)).transpose()
}
