use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewLoadOp, ViewportRect,
    gpu::{
        GpuMesh, GpuMeshCache, PooledTextureDescriptor, RenderPassContext, RenderViewPass,
        TextureLease, WgpuRenderError, premultiplied_clear_color,
    },
};
use nara_scene::spatial::Frustum;

mod environment;
mod frame;
mod material;
mod mesh;
mod pipeline;
mod scene;
mod shadows;

use frame::FrameData;
use material::{Alpha, ImageBindings};
use mesh::{MeshKey, Vertex, mesh_upload, pack_vertices};
use pipeline::{DEPTH_FORMAT, MeshPipeline, Pipelines};
use scene::{Camera, Scene, index_ranges};

/// Native metallic-roughness rendering for the host's ordered 3D views.
#[derive(Default)]
pub struct Gpu3dPass {
    frame: u64,
    scene: Scene,
    upload_bytes: Vec<u8>,
    uploaded: Option<FrameData>,
    gpu: Option<DeviceData>,
}

impl RenderViewPass for Gpu3dPass {
    fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.uploaded = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.meshes.prune(self.frame, 3);
            gpu.images.begin_frame(self.frame);
        }
    }

    fn abort_frame(&mut self) {
        self.uploaded = None;
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.uploaded = None;
        self.scene.capture(world, frame);
    }

    fn execute(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
    ) -> Result<(), WgpuRenderError> {
        let viewport = view.viewport;
        validate_viewport(viewport, context.target.extent)?;
        let camera =
            view.mapping_3d()
                .and_then(Camera::new)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D pass requires a valid 3D projection",
                ))?;
        let frustum = Frustum::from_clip_matrix(camera.mapping.world_to_clip_matrix()).ok_or(
            WgpuRenderError::InvalidTarget("3D pass requires a valid camera frustum"),
        )?;
        let has_sky = self.scene.views.contains_key(&view.id);
        let mut visible: Vec<_> = self
            .scene
            .draws
            .iter()
            .enumerate()
            .filter_map(|(index, draw)| {
                draw.bounds
                    .is_none_or(|bounds| frustum.intersects_aabb(bounds))
                    .then_some((
                        index,
                        self.scene.materials[draw.material].alpha == Alpha::Blend,
                        camera.distance(draw.center),
                    ))
            })
            .collect();
        let keep_depth = context.has_view_overlays();
        if visible.is_empty() && !has_sky && !keep_depth {
            if let ViewLoadOp::Clear(color) = view.load {
                context.clear(color);
            }
            return Ok(());
        }
        visible.sort_unstable_by(|&(a, a_blend, a_distance), &(b, b_blend, b_distance)| {
            a_blend
                .cmp(&b_blend)
                .then_with(|| {
                    if a_blend {
                        b_distance.total_cmp(&a_distance)
                    } else {
                        a_distance.total_cmp(&b_distance)
                    }
                })
                .then(a.cmp(&b))
        });

        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *context.device)
        {
            self.clear_caches();
        }
        let gpu = self
            .gpu
            .get_or_insert_with(|| DeviceData::new(context.device));
        if self.uploaded.is_none() {
            self.uploaded = Some(FrameData::upload(
                context,
                &gpu.pipelines,
                &self.scene,
                &mut self.upload_bytes,
            )?);
        }
        let Some(data) = &self.uploaded else {
            return Ok(());
        };
        let layers = data.shadows(view.id);
        let shadow_map = context.transient_texture(shadows::descriptor(
            shadows::resolution(context.device),
            !layers.is_empty(),
        ))?;
        if !layers.is_empty() {
            gpu.record_shadows(context, &self.scene, data, layers, &shadow_map, self.frame)?;
        }
        let view_bindings = data.view(
            context,
            &gpu.pipelines,
            &mut gpu.images,
            &self.scene,
            view.id,
            shadow_map.target().view,
        )?;
        let depth = context.transient_texture(PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            ..PooledTextureDescriptor::target(context.target.extent, DEPTH_FORMAT)
        })?;
        let format = context.target.format;
        let sky = has_sky
            .then(|| gpu.pipelines.sky(format, self.frame))
            .transpose()?;
        let commands = visible
            .iter()
            .map(|&(index, _, _)| {
                gpu.command(
                    context,
                    &self.scene,
                    index,
                    self.frame,
                    DrawPass::Scene(format),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let depth_target = depth.target();
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: context.target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: match view.load {
                            ViewLoadOp::Clear(color) => {
                                wgpu::LoadOp::Clear(premultiplied_clear_color(color))
                            }
                            ViewLoadOp::Load => wgpu::LoadOp::Load,
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth_target.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: if keep_depth {
                            wgpu::StoreOp::Store
                        } else {
                            wgpu::StoreOp::Discard
                        },
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(
            viewport.physical_x,
            viewport.physical_y,
            viewport.physical_width,
            viewport.physical_height,
        );
        pass.set_bind_group(0, &view_bindings, &[]);
        if let Some(sky) = &sky {
            pass.set_pipeline(sky);
            pass.draw(0..3, 0..1);
        }
        pass.set_bind_group(1, &data.geometry, &[]);
        for command in &commands {
            command.draw(&mut pass, &self.scene);
        }
        drop(pass);
        if keep_depth {
            context.publish_view_depth(depth);
        }
        context.record_world_instances(commands.len());
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
        self.uploaded = None;
    }
}

fn validate_viewport(viewport: ViewportRect, extent: Extent2d) -> Result<(), WgpuRenderError> {
    if viewport.extent().is_empty()
        || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
            > u64::from(extent.width)
        || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
            > u64::from(extent.height)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "3D viewport is empty or outside its attachment",
        ));
    }
    Ok(())
}

struct DeviceData {
    device: wgpu::Device,
    pipelines: Pipelines,
    meshes: GpuMeshCache<MeshKey>,
    vertex_scratch: Vec<Vertex>,
    images: ImageBindings,
}

impl DeviceData {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            pipelines: Pipelines::new(device),
            meshes: GpuMeshCache::new(device, 1024),
            vertex_scratch: Vec::new(),
            images: ImageBindings::new(),
        }
    }

    fn command(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &Scene,
        index: usize,
        frame: u64,
        pass: DrawPass,
    ) -> Result<DrawCommand, WgpuRenderError> {
        let draw = &scene.draws[index];
        let material = &scene.materials[draw.material];
        let key = MeshPipeline {
            alpha: material.alpha,
            double_sided: material.double_sided,
            reflected: draw.reflected,
            topology: MeshPipeline::topology(draw.mesh.0.topology()),
        };
        let pipeline = match pass {
            DrawPass::Scene(format) => {
                self.pipelines
                    .mesh(key, format, frame, material.custom.as_ref())?
            }
            DrawPass::Shadow => self.pipelines.shadow(key, frame)?,
        };
        let textures = self.images.material(
            context,
            &self.pipelines.material_layout,
            &material.images,
            frame,
        )?;
        let mesh = if let Some(mesh) = self.meshes.resident(&draw.mesh, frame) {
            mesh
        } else {
            pack_vertices(&draw.mesh.0, &mut self.vertex_scratch);
            let upload = mesh_upload(&draw.mesh.0, &self.vertex_scratch);
            self.meshes
                .get_or_upload(context, draw.mesh.clone(), upload, frame)?
        };
        Ok(DrawCommand {
            index,
            mesh,
            pipeline,
            textures,
        })
    }

    fn record_shadows(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &Scene,
        data: &FrameData,
        layers: &[frame::ShadowLayer],
        map: &TextureLease,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let texture = map.texture().ok_or(WgpuRenderError::DeviceLost)?;
        for (layer, cascade) in layers.iter().enumerate() {
            let frustum = Frustum::from_clip_matrix(cascade.matrix).ok_or(
                WgpuRenderError::InvalidTarget("3D shadow cascade must have a valid frustum"),
            )?;
            let commands = scene
                .draws
                .iter()
                .enumerate()
                .filter_map(|(index, draw)| {
                    (shadows::casts_shadow(scene, draw)
                        && draw
                            .bounds
                            .is_none_or(|bounds| frustum.intersects_aabb(bounds)))
                    .then_some(index)
                })
                .map(|index| self.command(context, scene, index, frame, DrawPass::Shadow))
                .collect::<Result<Vec<_>, _>>()?;
            let depth = texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("nara_3d_shadow_layer"),
                dimension: Some(wgpu::TextureViewDimension::D2),
                aspect: wgpu::TextureAspect::DepthOnly,
                base_array_layer: layer as u32,
                array_layer_count: Some(1),
                ..Default::default()
            });
            let camera = data.shadow_camera(context.device, &self.pipelines, cascade);
            let mut pass = context
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("nara_3d_shadow_cascade"),
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &depth,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(0.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
            pass.set_bind_group(0, &camera, &[]);
            pass.set_bind_group(1, &data.geometry, &[]);
            for command in &commands {
                command.draw(&mut pass, scene);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum DrawPass {
    Scene(wgpu::TextureFormat),
    Shadow,
}

struct DrawCommand {
    index: usize,
    mesh: GpuMesh,
    pipeline: wgpu::RenderPipeline,
    textures: wgpu::BindGroup,
}

impl DrawCommand {
    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, scene: &Scene) {
        let Some(indices) = &self.mesh.indices else {
            return;
        };
        let index = self.index as u32;
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(2, &self.textures, &[]);
        pass.set_vertex_buffer(0, self.mesh.vertex_buffer.slice(..));
        pass.set_index_buffer(indices.buffer.slice(..), indices.format);
        for range in index_ranges(&scene.draws[self.index].mesh.0) {
            pass.draw_indexed(range, 0, index..index + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_must_be_nonempty_and_fit_its_attachment() {
        let extent = Extent2d {
            width: 128,
            height: 64,
        };
        assert!(validate_viewport(ViewportRect::new(32, 16, 96, 48).unwrap(), extent).is_ok());

        for (x, y, width, height) in [
            (0, 0, 0, 1),
            (0, 0, 1, 0),
            (32, 16, 97, 48),
            (32, 16, 96, 49),
            (u32::MAX, 0, 2, 1),
            (0, u32::MAX, 1, 2),
        ] {
            let viewport = ViewportRect {
                physical_x: x,
                physical_y: y,
                physical_width: width,
                physical_height: height,
            };
            assert!(matches!(
                validate_viewport(viewport, extent),
                Err(WgpuRenderError::InvalidTarget(_))
            ));
        }
    }
}
