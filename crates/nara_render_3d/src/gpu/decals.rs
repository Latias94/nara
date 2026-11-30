use std::ops::Range;

use bytemuck::{Pod, Zeroable};
use nara_core::{BoundingSphere, Mat3, Mat4};
use nara_ecs::{Entity, World};
use nara_render_core::{
    ExtractedView,
    gpu::{RenderPassContext, RenderPipelineCache, RenderTargetView, WgpuRenderError},
    shader::builtin::{DECALS, DECALS_MSAA},
};
use nara_scene::spatial::{Frustum, GlobalTransform3d, InheritedVisibility};

use crate::vfx::{Decal3d, DecalCoverage3d};

use super::{
    clusters::{ClusterGrid, ClusterLists, ClusterView},
    fog::{FogCamera, ViewFog},
    pipeline::DEPTH_FORMAT,
    scene::Camera,
    set_viewport, validate_viewport,
};

const LABEL: &str = "nara_3d_decals";
const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D decal upload");

#[derive(Default)]
pub(super) struct DecalScene {
    items: Vec<Decal>,
    frusta: Vec<Frustum>,
}

impl DecalScene {
    pub(super) fn capture(&mut self, world: &World, frusta: impl Iterator<Item = Frustum>) {
        self.items.clear();
        self.frusta.clear();
        self.frusta.extend(frusta);
        if self.frusta.is_empty() {
            return;
        }
        let Some(mut query) =
            world.try_query::<(Entity, &Decal3d, &GlobalTransform3d, &InheritedVisibility)>()
        else {
            return;
        };
        for (entity, decal, transform, visibility) in query.iter(world) {
            if visibility.get()
                && let Some(projector) = Decal::new(entity, *decal, transform.matrix())
                && self
                    .frusta
                    .iter()
                    .any(|frustum| frustum.intersects_sphere(projector.bounds))
            {
                self.items.push(projector);
            }
        }
        if self.items.len() > Decal3d::MAX_PER_FRAME {
            self.items
                .select_nth_unstable_by_key(Decal3d::MAX_PER_FRAME, |decal| decal.order);
            self.items.truncate(Decal3d::MAX_PER_FRAME);
        }
        self.items.sort_unstable_by_key(|decal| decal.order);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

struct Decal {
    data: DecalData,
    bounds: BoundingSphere,
    order: (i32, u64),
}

impl Decal {
    fn new(entity: Entity, decal: Decal3d, transform: Mat4) -> Option<Self> {
        let (elliptical, feather) = match decal.coverage {
            DecalCoverage3d::Box { feather } => (0, feather),
            DecalCoverage3d::Ellipse { feather } => (1, feather),
        };
        let color = [decal.color.r, decal.color.g, decal.color.b, decal.color.a];
        if !decal.half_extents.is_finite()
            || decal.half_extents.min_element() <= 0.0
            || !feather.is_finite()
            || !color.iter().all(|channel| channel.is_finite())
            || color[3] <= 0.0
        {
            return None;
        }
        let world_from_local = Mat3::from_mat4(transform) * Mat3::from_diagonal(decal.half_extents);
        let determinant = world_from_local.determinant();
        if determinant == 0.0 || !determinant.is_finite() {
            return None;
        }
        let local_from_center = world_from_local.inverse();
        let center = transform.w_axis;
        let [x, y, z] = [
            world_from_local.x_axis,
            world_from_local.y_axis,
            world_from_local.z_axis,
        ]
        .map(|axis| axis.as_dvec3());
        // The farthest corner of the transformed box bounds even a sheared hierarchy.
        // Opposite corners have the same length.
        let radius = [x + y + z, x + y - z, x - y + z, x - y - z]
            .into_iter()
            .map(|corner| corner.length())
            .fold(0.0, f64::max) as f32;
        if !local_from_center.is_finite() || !center.is_finite() {
            return None;
        }
        let bounds = BoundingSphere::new(center.truncate(), radius)?;
        let [r, g, b, a] = color;
        Some(Self {
            data: DecalData {
                local_from_center: [
                    local_from_center.x_axis,
                    local_from_center.y_axis,
                    local_from_center.z_axis,
                ]
                .map(|axis| axis.extend(0.0).to_array()),
                center: center.to_array(),
                color: [r.max(0.0), g.max(0.0), b.max(0.0), a.min(1.0)],
                feather: feather.clamp(0.0, 1.0),
                elliptical,
                _padding: [0; 2],
            },
            bounds,
            order: (decal.order, entity.to_bits()),
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DecalData {
    local_from_center: [[f32; 4]; 3],
    center: [f32; 4],
    color: [f32; 4],
    feather: f32,
    elliptical: u32,
    _padding: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DecalView {
    clip_to_relative: [[f32; 4]; 4],
    viewport: [u32; 4],
    cluster: ClusterView,
    fog_camera: FogCamera,
}

pub(super) struct DecalTargets<'a> {
    pub(super) depth: RenderTargetView<'a>,
    pub(super) color: RenderTargetView<'a>,
    pub(super) resolve: Option<RenderTargetView<'a>>,
}

#[derive(Default)]
pub(super) struct GpuDecals {
    gpu: Option<DecalPipelines>,
    data: Vec<DecalData>,
    clusters: ClusterLists,
    bytes: Vec<u8>,
}

impl GpuDecals {
    pub(super) fn clear_caches(&mut self) {
        self.gpu = None;
    }

    /// Loads scene color and reconstructs the projection at the matching depth sample.
    /// The last multisampled color writer may also resolve to the graph's scene color.
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &DecalScene,
        view: &ExtractedView,
        fog: ViewFog,
        targets: DecalTargets<'_>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let DecalTargets {
            depth,
            color,
            resolve,
        } = targets;
        let samples = validate_targets(view, depth, color, resolve)?;
        let layout = self.prepare(scene, view, fog, &context.device.limits())?;
        let Some(layout) = layout else {
            // A view can cull every projector and still be the final multisampled writer.
            if resolve.is_some() {
                drop(begin_pass(context.encoder, color, resolve));
            }
            return Ok(());
        };

        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.pipelines.check_device(context.device).is_err())
        {
            self.clear_caches();
        }
        let gpu = self
            .gpu
            .get_or_insert_with(|| DecalPipelines::new(context.device));
        let pipeline = gpu.get(color.format, samples, frame)?;
        let buffer = context.upload_buffer(
            "nara_3d_decal_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE,
            &self.bytes,
        )?;
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(LABEL),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    buffer_entry(0, &buffer, layout.view),
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(depth.view),
                    },
                    buffer_entry(2, &buffer, layout.decals),
                    buffer_entry(3, &buffer, layout.clusters),
                ],
            });
        {
            let mut pass = begin_pass(context.encoder, color, resolve);
            set_viewport(&mut pass, view.viewport);
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        context.record_world_instances(self.data.len());
        context.record_draw_calls(1);
        Ok(())
    }

    fn prepare(
        &mut self,
        scene: &DecalScene,
        view: &ExtractedView,
        fog: ViewFog,
        limits: &wgpu::Limits,
    ) -> Result<Option<UploadLayout>, WgpuRenderError> {
        self.data.clear();
        self.bytes.clear();
        if scene.is_empty() {
            return Ok(None);
        }
        let camera =
            view.mapping_3d()
                .and_then(Camera::new)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D decals require a valid 3D camera",
                ))?;
        let viewport = view.viewport;
        let grid = ClusterGrid::new(camera, viewport);
        let data = &mut self.data;
        data.try_reserve(scene.items.len()).map_err(|_| CAPACITY)?;
        let entries = scene.items.iter().filter_map(|decal| {
            let span = grid.sphere(decal.bounds.center(), decal.bounds.radius())?;
            let index = data.len() as u32;
            data.push(decal.data);
            Some((index, span))
        });
        let words = self
            .clusters
            .pack(entries, limits.max_storage_buffer_binding_size)?;
        if data.is_empty() {
            return Ok(None);
        }
        let fog_camera = FogCamera::new(camera, fog);
        let clip_to_relative =
            Mat4::from_translation(-fog_camera.origin()) * camera.mapping.clip_to_world_matrix();
        let uniform = DecalView {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            cluster: grid.view,
            fog_camera,
        };
        let storage = bytemuck::cast_slice(data);
        let clusters = bytemuck::cast_slice(words);
        let layout = UploadLayout::new(storage.len(), clusters.len(), limits)?;
        self.bytes
            .try_reserve(layout.clusters.end)
            .map_err(|_| CAPACITY)?;
        self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
        self.bytes.resize(layout.decals.start, 0);
        self.bytes.extend_from_slice(storage);
        self.bytes.resize(layout.clusters.start, 0);
        self.bytes.extend_from_slice(clusters);
        Ok(Some(layout))
    }
}

struct UploadLayout {
    view: Range<usize>,
    decals: Range<usize>,
    clusters: Range<usize>,
}

impl UploadLayout {
    fn new(decals: usize, clusters: usize, limits: &wgpu::Limits) -> Result<Self, WgpuRenderError> {
        let alignment = limits.min_storage_buffer_offset_alignment as usize;
        let uniform = size_of::<DecalView>();
        let decals_start = uniform
            .checked_next_multiple_of(alignment)
            .ok_or(CAPACITY)?;
        let decals_end = decals_start.checked_add(decals).ok_or(CAPACITY)?;
        let clusters_start = decals_end
            .checked_next_multiple_of(alignment)
            .ok_or(CAPACITY)?;
        let end = clusters_start.checked_add(clusters).ok_or(CAPACITY)?;
        if uniform as u64 > limits.max_uniform_buffer_binding_size
            || decals.max(clusters) as u64 > limits.max_storage_buffer_binding_size
            || end as u64 > limits.max_buffer_size
        {
            return Err(CAPACITY);
        }
        Ok(Self {
            view: 0..uniform,
            decals: decals_start..decals_end,
            clusters: clusters_start..end,
        })
    }
}

fn buffer_entry(
    binding: u32,
    buffer: &wgpu::Buffer,
    range: Range<usize>,
) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: range.start as u64,
            size: wgpu::BufferSize::new(range.len() as u64),
        }),
    }
}

fn validate_targets(
    view: &ExtractedView,
    depth: RenderTargetView<'_>,
    color: RenderTargetView<'_>,
    resolve: Option<RenderTargetView<'_>>,
) -> Result<u32, WgpuRenderError> {
    validate_viewport(view.viewport, color.extent)?;
    let samples = color.view.texture().sample_count();
    if depth.extent != color.extent
        || depth.format != DEPTH_FORMAT
        || depth.view.texture().sample_count() != samples
        || !depth
            .view
            .texture()
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || !matches!(samples, 1 | 4)
        || resolve.is_some_and(|resolve| {
            samples != 4
                || resolve.format != color.format
                || resolve.extent != color.extent
                || resolve.view.texture().sample_count() != 1
        })
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid 3D decal attachments",
        ));
    }
    Ok(samples)
}

fn begin_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    color: RenderTargetView<'_>,
    resolve: Option<RenderTargetView<'_>>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(LABEL),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: color.view,
            depth_slice: None,
            resolve_target: resolve.map(|resolve| resolve.view),
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: if resolve.is_some() {
                    wgpu::StoreOp::Discard
                } else {
                    wgpu::StoreOp::Store
                },
            },
        })],
        ..Default::default()
    })
}

struct DecalPipelines {
    shaders: [Option<wgpu::ShaderModule>; 2],
    pipelines: RenderPipelineCache<(wgpu::TextureFormat, u32)>,
}

impl DecalPipelines {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            shaders: Default::default(),
            pipelines: RenderPipelineCache::new(device, 8),
        }
    }

    fn get(
        &mut self,
        format: wgpu::TextureFormat,
        count: u32,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let multisampled = count == 4;
        let shader = &mut self.shaders[usize::from(multisampled)];
        let (pipeline, ()) =
            self.pipelines
                .get_or_try_create((format, count), frame, |device| {
                    let shader = shader.get_or_insert_with(|| {
                        device.create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some(LABEL),
                            source: wgpu::ShaderSource::Wgsl(
                                if multisampled { DECALS_MSAA } else { DECALS }.into(),
                            ),
                        })
                    });
                    Ok((
                        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                            label: Some(LABEL),
                            layout: None,
                            vertex: wgpu::VertexState {
                                module: shader,
                                entry_point: Some("vs_fullscreen"),
                                compilation_options: Default::default(),
                                buffers: &[],
                            },
                            fragment: Some(wgpu::FragmentState {
                                module: shader,
                                entry_point: Some("fs_decals"),
                                compilation_options: Default::default(),
                                targets: &[Some(wgpu::ColorTargetState {
                                    format,
                                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                                    write_mask: wgpu::ColorWrites::ALL,
                                })],
                            }),
                            primitive: Default::default(),
                            depth_stencil: None,
                            multisample: wgpu::MultisampleState {
                                count,
                                ..Default::default()
                            },
                            multiview_mask: None,
                            cache: None,
                        }),
                        (),
                    ))
                })?;
        Ok(pipeline)
    }
}

#[cfg(test)]
mod tests;
