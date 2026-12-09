use std::ops::Range;

use crate::shader::builtin::{DECALS, DECALS_MSAA};
use bytemuck::{Pod, Zeroable};
use nara_asset::{
    Assets,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
};
use nara_core::{BoundingSphere, Mat3, Mat4};
use nara_ecs::{Entity, World};
use nara_render_core::{
    ExtractedView,
    gpu::{RenderPassContext, RenderPipelineCache, RenderTargetView, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Frustum, GlobalTransform3d, InheritedVisibility};

use crate::vfx::{Decal3d, DecalCoverage3d, DecalMaterial3d};

use super::{
    CachedQuery,
    clusters::{ClusterGrid, ClusterLists, ClusterView},
    fog::{FogCamera, ViewFog},
    pipeline::DEPTH_FORMAT,
    scene::Camera,
    set_viewport, validate_viewport,
};

const LABEL: &str = "nara_3d_decals";
const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D decal upload");

type DecalQuery = (
    Entity,
    &'static Decal3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct DecalScene {
    query: CachedQuery<DecalQuery>,
    items: Vec<Decal>,
    frusta: Vec<(RenderLayers, Frustum)>,
}

impl DecalScene {
    pub(super) fn capture(
        &mut self,
        world: &World,
        frusta: impl Iterator<Item = (RenderLayers, Frustum)>,
    ) {
        self.items.clear();
        self.frusta.clear();
        self.frusta.extend(frusta);
        if self.frusta.is_empty() {
            return;
        }
        let images = world.get_resource::<Assets<ImageAsset>>();
        for (entity, decal, transform, visibility) in self.query.iter(world) {
            if !visibility.get() {
                continue;
            }
            let layers = world
                .get::<RenderLayers>(entity)
                .copied()
                .unwrap_or_default();
            if let Some(mut projector) = Decal::new(entity, *decal, transform.matrix(), layers)
                && self
                    .frusta
                    .iter()
                    .any(|(layers, frustum)| projector.in_view(*layers, frustum))
            {
                projector.image = images
                    .zip(world.get::<DecalMaterial3d>(entity))
                    .and_then(|(images, material)| images.get(material.texture?))
                    .cloned();
                self.items.push(projector);
            }
        }
        self.items.sort_unstable_by_key(|decal| decal.order);
    }

    pub(super) fn has_for_view(&self, layers: RenderLayers, frustum: &Frustum) -> bool {
        self.items
            .iter()
            .any(|decal| decal.in_view(layers, frustum))
    }
}

struct Decal {
    data: DecalData,
    bounds: BoundingSphere,
    order: (i32, u64),
    layers: RenderLayers,
    image: Option<ImageAsset>,
}

impl Decal {
    fn new(entity: Entity, decal: Decal3d, transform: Mat4, layers: RenderLayers) -> Option<Self> {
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
        let center = transform.w_axis;
        // An overflowing determinant can give try_inverse a finite zero matrix.
        if !center.is_finite() || !world_from_local.determinant().is_finite() {
            return None;
        }
        let local_from_center = world_from_local.try_inverse()?;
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
                textured: 0,
                _padding: 0,
            },
            bounds,
            order: (decal.order, entity.to_bits()),
            layers,
            image: None,
        })
    }

    fn in_view(&self, layers: RenderLayers, frustum: &Frustum) -> bool {
        layers.intersects(self.layers) && frustum.intersects_sphere(self.bounds)
    }

    fn image_hash(&self) -> Option<ImageContentHash> {
        self.image.as_ref().map(ImageAsset::content_hash)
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
    textured: u32,
    _padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DecalView {
    clip_to_relative: [[f32; 4]; 4],
    viewport: [u32; 4],
    cluster: ClusterView,
    fog_camera: FogCamera,
    has_excluded_depth: u32,
    _padding: [u32; 3],
}

pub(super) struct DecalTargets<'a> {
    pub(super) depth: RenderTargetView<'a>,
    /// Reverse-Z depth of excluded opaque and masked fragments, at scene depth's sample count.
    pub(super) excluded: Option<RenderTargetView<'a>>,
    pub(super) color: RenderTargetView<'a>,
    pub(super) resolve: Option<RenderTargetView<'a>>,
    pub(super) preserve_color: bool,
}

#[derive(Default)]
pub(super) struct GpuDecals {
    gpu: Option<DecalPipelines>,
    data: Vec<DecalData>,
    clusters: ClusterLists,
    bytes: Vec<u8>,
    runs: Vec<DecalRun>,
}

impl GpuDecals {
    pub(super) fn clear_caches(&mut self) {
        self.gpu = None;
    }

    /// Loads scene color and reconstructs the projection at the matching depth sample.
    /// All texture runs share a render pass and its optional MSAA resolve.
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &DecalScene,
        (view, layers, jitter): (&ExtractedView, RenderLayers, crate::ViewJitter3d),
        fog: ViewFog,
        targets: DecalTargets<'_>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let samples = validate_targets(view, &targets)?;
        let DecalTargets {
            depth,
            excluded,
            color,
            resolve,
            preserve_color,
        } = targets;
        let layout = self.prepare(
            scene,
            (view, layers, jitter),
            fog,
            excluded.is_some(),
            &context.device.limits(),
        )?;
        let Some(layout) = layout else {
            // A view can cull every projector and still be the final multisampled writer.
            if resolve.is_some() {
                drop(begin_pass(context.encoder, color, resolve, preserve_color));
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
        let bind_group_layout = pipeline.get_bind_group_layout(0);
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let excluded_depth = excluded.unwrap_or(depth).view;
        let mut groups = Vec::new();
        groups
            .try_reserve_exact(self.runs.len())
            .map_err(|_| CAPACITY)?;
        for run in &self.runs {
            let image = match &scene.items[run.texture_source].image {
                Some(image) => context.sampled_image(image)?,
                None => context.white_image()?,
            };
            let group = context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(LABEL),
                    layout: &bind_group_layout,
                    entries: &[
                        buffer_entry(0, &buffer, &layout.view),
                        texture_entry(1, depth.view),
                        buffer_entry(2, &buffer, &layout.decals),
                        buffer_entry(3, &buffer, &run.clusters),
                        texture_entry(4, excluded_depth),
                        texture_entry(5, &image),
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: wgpu::BindingResource::Sampler(&sampler),
                        },
                    ],
                });
            groups.push(group);
        }
        {
            let mut pass = begin_pass(context.encoder, color, resolve, preserve_color);
            set_viewport(&mut pass, view.viewport);
            pass.set_pipeline(&pipeline);
            for group in &groups {
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        context.record_world_instances(self.data.len());
        context.record_draw_calls(groups.len());
        Ok(())
    }

    fn prepare(
        &mut self,
        scene: &DecalScene,
        (view, layers, jitter): (&ExtractedView, RenderLayers, crate::ViewJitter3d),
        fog: ViewFog,
        has_excluded_depth: bool,
        limits: &wgpu::Limits,
    ) -> Result<Option<UploadLayout>, WgpuRenderError> {
        self.data.clear();
        self.bytes.clear();
        self.runs.clear();
        if scene.items.is_empty() {
            return Ok(None);
        }
        let camera =
            view.mapping_3d()
                .and_then(Camera::new)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D decals require a valid 3D camera",
                ))?;
        let viewport = view.viewport;
        let frustum =
            Frustum::from_clip_matrix(jitter.raster_clip(camera.mapping.world_to_clip_matrix()))
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D decals require a valid frustum",
                ))?;
        let grid = ClusterGrid::new(camera, viewport, jitter);
        // Capture sorts by blend order and entity. Each view spends its budget only on
        // projectors that overlap its layers and frustum and can be assigned to its grid.
        let mut visible = scene
            .items
            .iter()
            .enumerate()
            .filter(|(_, decal)| decal.in_view(layers, &frustum))
            .filter_map(|(index, decal)| {
                let span = grid.sphere(decal.bounds.center(), decal.bounds.radius())?;
                Some((index, span))
            })
            .take(Decal3d::MAX_PER_FRAME)
            .peekable();
        if visible.peek().is_none() {
            return Ok(None);
        }
        let fog_camera = FogCamera::new(camera, fog);
        let clip_to_relative = jitter.raster_clip_inverse(
            Mat4::from_translation(-fog_camera.origin()) * camera.mapping.clip_to_world_matrix(),
        );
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
            has_excluded_depth: u32::from(has_excluded_depth),
            _padding: [0; 3],
        };
        let uniform = bytemuck::bytes_of(&uniform);
        if uniform.len() as u64 > limits.max_uniform_buffer_binding_size {
            return Err(CAPACITY);
        }
        self.bytes
            .try_reserve(uniform.len())
            .map_err(|_| CAPACITY)?;
        self.bytes.extend_from_slice(uniform);
        let data = &mut self.data;
        let capacity = scene.items.len().min(Decal3d::MAX_PER_FRAME);
        data.try_reserve(capacity).map_err(|_| CAPACITY)?;
        self.runs.try_reserve(capacity).map_err(|_| CAPACITY)?;
        // Draw the runs bottom to top. Group only adjacent textures in the visible list so each
        // cluster retains its composition order, including repeated textures in later runs.
        while let Some(&(texture_source, _)) = visible.peek() {
            let texture = scene.items[texture_source].image_hash();
            let entries = std::iter::from_fn(|| {
                let &(index, _) = visible.peek()?;
                let decal = &scene.items[index];
                if decal.image_hash() != texture {
                    return None;
                }
                let (_, span) = visible.next()?;
                let index = data.len() as u32;
                data.push(DecalData {
                    textured: u32::from(texture.is_some()),
                    ..decal.data
                });
                Some((index, span))
            });
            let words = self
                .clusters
                .pack(entries, limits.max_storage_buffer_binding_size)?;
            let clusters = append_storage(&mut self.bytes, bytemuck::cast_slice(words), limits)?;
            self.runs.push(DecalRun {
                texture_source,
                clusters,
            });
        }
        let decals = append_storage(&mut self.bytes, bytemuck::cast_slice(data), limits)?;
        Ok(Some(UploadLayout {
            view: 0..uniform.len(),
            decals,
        }))
    }
}

struct UploadLayout {
    view: Range<usize>,
    decals: Range<usize>,
}

struct DecalRun {
    texture_source: usize,
    clusters: Range<usize>,
}

fn append_storage(
    bytes: &mut Vec<u8>,
    storage: &[u8],
    limits: &wgpu::Limits,
) -> Result<Range<usize>, WgpuRenderError> {
    let start = bytes
        .len()
        .checked_next_multiple_of(limits.min_storage_buffer_offset_alignment as usize)
        .ok_or(CAPACITY)?;
    let end = start.checked_add(storage.len()).ok_or(CAPACITY)?;
    if storage.len() as u64 > limits.max_storage_buffer_binding_size
        || end as u64 > limits.max_buffer_size
    {
        return Err(CAPACITY);
    }
    bytes.try_reserve(end - bytes.len()).map_err(|_| CAPACITY)?;
    bytes.resize(start, 0);
    bytes.extend_from_slice(storage);
    Ok(start..end)
}

fn buffer_entry<'a>(
    binding: u32,
    buffer: &'a wgpu::Buffer,
    range: &Range<usize>,
) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: range.start as u64,
            size: wgpu::BufferSize::new(range.len() as u64),
        }),
    }
}

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn validate_targets(
    view: &ExtractedView,
    targets: &DecalTargets<'_>,
) -> Result<u32, WgpuRenderError> {
    let color = targets.color;
    validate_viewport(view.viewport, color.extent)?;
    let samples = color.view.texture().sample_count();
    let matching_depth = |depth: RenderTargetView<'_>| {
        let texture = depth.view.texture();
        depth.extent == color.extent
            && depth.format == DEPTH_FORMAT
            && texture.sample_count() == samples
            && texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
    };
    if !matching_depth(targets.depth)
        || targets.excluded.is_some_and(|depth| !matching_depth(depth))
        || !matches!(samples, 1 | 4)
        || targets.resolve.is_some_and(|resolve| {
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
    preserve_color: bool,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(LABEL),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: color.view,
            depth_slice: None,
            resolve_target: resolve.map(|resolve| resolve.view),
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: if resolve.is_some() && !preserve_color {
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
#[path = "../../tests/unit/gpu/decals/tests.rs"]
mod tests;
