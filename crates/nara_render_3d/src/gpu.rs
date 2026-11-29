use std::{ops::Range, sync::Arc};

use crate::{MsaaSamples, material::MATERIAL_BIND_GROUP};
use nara_core::Aabb3d;
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderViewId, ViewLoadOp, ViewportRect,
    gpu::{
        GpuMesh, GpuMeshCache, PooledTextureDescriptor, RenderPassContext, RenderViewPass,
        TextureLease, WgpuRenderError, premultiplied_clear_color,
    },
};

mod batch;
mod frame;
mod ibl;
mod local_shadows;
mod material;
mod mesh;
mod msaa;
mod pipeline;
mod scene;
mod shadows;

use frame::{FrameData, ShadowCamera};
use ibl::IblCache;
use material::{Alpha, ImageBindings};
use mesh::{MeshKey, Vertex, mesh_upload, pack_vertices};
use msaa::MsaaPipelines;
use pipeline::{DEPTH_FORMAT, MeshPipeline, Pipelines};
use scene::{Background, Camera, Scene, index_ranges};

/// Native metallic-roughness rendering for the host's ordered 3D views.
#[derive(Default)]
pub struct Gpu3dPass {
    frame: u64,
    scene: Scene,
    upload_bytes: Vec<u8>,
    instance_draws: Vec<u32>,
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
            gpu.ibl.begin_frame();
        }
    }

    fn abort_frame(&mut self) {
        self.uploaded = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.abort_frame();
        }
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
        let _camera =
            view.mapping_3d()
                .and_then(Camera::new)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D pass requires a valid 3D projection",
                ))?;
        let settings = self.scene.views.get(&view.id);
        let background = settings.and_then(|view| view.background.as_ref());
        let samples = settings.map_or(MsaaSamples::Off, |view| view.samples);
        let keep_depth = context.has_view_overlays();
        if self.scene.draws.is_empty() && background.is_none() && !keep_depth {
            if let ViewLoadOp::Clear(color) = view.load {
                context.clear(color);
            }
            return Ok(());
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *context.device)
        {
            self.gpu = None;
            self.uploaded = None;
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
                &mut self.instance_draws,
            )?);
        }
        let Some(data) = &self.uploaded else {
            return Ok(());
        };
        let batches = data.batches(view.id);
        if batches.is_empty() && background.is_none() && !keep_depth {
            if let ViewLoadOp::Clear(color) = view.load {
                context.clear(color);
            }
            return Ok(());
        }
        let shadows = gpu.record_shadows(context, &self.scene, data, view.id, self.frame)?;
        let ibl = gpu
            .ibl
            .resolve(context, background.and_then(Background::ibl_source))?;
        let view_bindings = data.view(
            context,
            &gpu.pipelines,
            &mut gpu.images,
            background.and_then(|sky| sky.image.as_ref()),
            view.id,
            [shadows.cascades.target().view, shadows.local.target().view],
            &ibl,
        )?;
        let multisampled = samples == MsaaSamples::X4;
        let sample_depth = multisampled && keep_depth;
        let mut depth_usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        if sample_depth {
            depth_usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        }
        let depth = context.transient_texture(PooledTextureDescriptor {
            usage: depth_usage,
            sample_count: samples.count(),
            ..PooledTextureDescriptor::target(context.target.extent, DEPTH_FORMAT)
        })?;
        let format = context.target.format;
        let msaa_color = if multisampled {
            let pipelines = gpu
                .msaa
                .get_or_insert_with(|| MsaaPipelines::new(context.device));
            Some(pipelines.color(context, matches!(view.load, ViewLoadOp::Load), self.frame)?)
        } else {
            None
        };
        let sky = background
            .is_some()
            .then(|| gpu.pipelines.sky(format, samples, self.frame))
            .transpose()?;
        let commands = batches
            .iter()
            .map(|batch| {
                gpu.command(
                    context,
                    &self.scene,
                    batch.draw,
                    self.frame,
                    DrawPass::Scene(format, samples),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let depth_target = depth.target();
        let color_target = msaa_color
            .as_ref()
            .map_or(context.target.view, |color| color.target().view);
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_target,
                    depth_slice: None,
                    resolve_target: multisampled.then_some(context.target.view),
                    ops: wgpu::Operations {
                        load: match view.load {
                            ViewLoadOp::Clear(color) => {
                                wgpu::LoadOp::Clear(premultiplied_clear_color(color))
                            }
                            ViewLoadOp::Load => wgpu::LoadOp::Load,
                        },
                        store: if multisampled {
                            wgpu::StoreOp::Discard
                        } else {
                            wgpu::StoreOp::Store
                        },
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
        for (command, batch) in commands.iter().zip(batches) {
            command.draw(
                &mut pass,
                &self.scene,
                batch.instances.clone(),
                data.parameters(self.scene.draws[batch.draw].material),
            );
        }
        drop(pass);
        if keep_depth {
            let depth = if let Some(pipelines) = gpu.msaa.as_mut().filter(|_| sample_depth) {
                pipelines.resolve_depth(context, &depth)?
            } else {
                depth
            };
            context.publish_view_depth(depth);
        }
        context.record_world_instances(batches.iter().map(|batch| batch.instances.len()).sum());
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
    shadow_commands: Vec<ShadowCommand>,
    ibl: IblCache,
    msaa: Option<MsaaPipelines>,
}

impl DeviceData {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            pipelines: Pipelines::new(device),
            meshes: GpuMeshCache::new(device, 1024),
            vertex_scratch: Vec::new(),
            images: ImageBindings::new(),
            shadow_commands: Vec::new(),
            ibl: IblCache::default(),
            msaa: None,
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
            DrawPass::Scene(format, samples) => {
                self.pipelines
                    .mesh(key, format, samples, frame, material.custom.as_ref())?
            }
            DrawPass::Shadow => self.pipelines.shadow(key, frame)?,
        };
        let textures = if matches!(pass, DrawPass::Shadow) && material.alpha == Alpha::Opaque {
            None
        } else {
            Some(self.images.material(
                context,
                &self.pipelines.material_layout,
                &material.images,
                frame,
            )?)
        };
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
        view: RenderViewId,
        frame: u64,
    ) -> Result<ShadowMaps, WgpuRenderError> {
        let cascades = data.cascades(view);
        let local = data.local_shadows();
        let maps = ShadowMaps {
            cascades: context.transient_texture(shadows::descriptor(
                shadows::resolution(context.device),
                !cascades.is_empty(),
            ))?,
            local: context.transient_texture(local_shadows::descriptor(data.local_atlas))?,
        };
        let Some(camera_group) = &data.shadow_camera else {
            return Ok(maps);
        };
        let result = (|| -> Result<(), WgpuRenderError> {
            for (index, draw) in scene.draws.iter().enumerate() {
                if !shadows::casts_shadow(scene, draw) {
                    continue;
                }
                let cascade_mask = shadow_mask(cascades, draw.bounds);
                let local_mask = shadow_mask(local, draw.bounds);
                if cascade_mask | local_mask != 0 {
                    self.shadow_commands
                        .try_reserve(1)
                        .map_err(|_| WgpuRenderError::Capacity("3D shadow draw commands"))?;
                    let draw = self.command(context, scene, index, frame, DrawPass::Shadow)?;
                    self.shadow_commands.push(ShadowCommand {
                        draw,
                        cascade_mask,
                        local_mask,
                    });
                }
            }

            let texture = maps.cascades.texture().ok_or(WgpuRenderError::DeviceLost)?;
            for (layer, camera) in cascades.iter().enumerate() {
                let depth = texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("nara_3d_shadow_layer"),
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    aspect: wgpu::TextureAspect::DepthOnly,
                    base_array_layer: layer as u32,
                    array_layer_count: Some(1),
                    ..Default::default()
                });
                let mut pass = begin_shadow_pass(
                    context.encoder,
                    "nara_3d_shadow_cascade",
                    &depth,
                    &data.geometry,
                );
                pass.set_bind_group(0, camera_group, &[camera.offset]);
                for command in &self.shadow_commands {
                    if command.cascade_mask & (1 << layer) != 0 {
                        command.draw.draw_one(&mut pass, scene);
                    }
                }
            }

            if let Some(layout) = data.local_atlas {
                maps.local.texture().ok_or(WgpuRenderError::DeviceLost)?;
                let mut pass = begin_shadow_pass(
                    context.encoder,
                    "nara_3d_local_shadow_atlas",
                    maps.local.target().view,
                    &data.geometry,
                );
                for (index, camera) in local.iter().enumerate() {
                    let tile = layout.tile(index as u32);
                    pass.set_viewport(
                        tile.physical_x as f32,
                        tile.physical_y as f32,
                        tile.physical_width as f32,
                        tile.physical_height as f32,
                        0.0,
                        1.0,
                    );
                    pass.set_scissor_rect(
                        tile.physical_x,
                        tile.physical_y,
                        tile.physical_width,
                        tile.physical_height,
                    );
                    pass.set_bind_group(0, camera_group, &[camera.offset]);
                    for command in &self.shadow_commands {
                        if command.local_mask & (1 << index) != 0 {
                            command.draw.draw_one(&mut pass, scene);
                        }
                    }
                }
            }
            Ok(())
        })();
        self.shadow_commands.clear();
        result?;
        Ok(maps)
    }
}

struct ShadowMaps {
    cascades: Arc<TextureLease>,
    local: Arc<TextureLease>,
}

struct ShadowCommand {
    draw: DrawCommand,
    cascade_mask: u64,
    local_mask: u64,
}

fn shadow_mask(cameras: &[ShadowCamera], bounds: Option<Aabb3d>) -> u64 {
    const _: () = assert!(local_shadows::MAX_TILES <= u64::BITS);
    cameras.iter().enumerate().fold(0, |mask, (index, camera)| {
        if bounds.is_none_or(|bounds| camera.frustum.intersects_aabb(bounds)) {
            mask | (1 << index)
        } else {
            mask
        }
    })
}

fn begin_shadow_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    label: &str,
    depth: &wgpu::TextureView,
    geometry: &wgpu::BindGroup,
) -> wgpu::RenderPass<'a> {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(0.0),
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        ..Default::default()
    });
    pass.set_bind_group(1, geometry, &[]);
    pass
}

#[derive(Clone, Copy)]
enum DrawPass {
    Scene(wgpu::TextureFormat, MsaaSamples),
    Shadow,
}

struct DrawCommand {
    index: usize,
    mesh: GpuMesh,
    pipeline: wgpu::RenderPipeline,
    textures: Option<wgpu::BindGroup>,
}

impl DrawCommand {
    fn draw_one(&self, pass: &mut wgpu::RenderPass<'_>, scene: &Scene) {
        let index = self.index as u32;
        self.draw(pass, scene, index..index + 1, None);
    }

    fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        instances: Range<u32>,
        parameters: Option<&wgpu::BindGroup>,
    ) {
        let Some(indices) = &self.mesh.indices else {
            return;
        };
        pass.set_pipeline(&self.pipeline);
        if let Some(textures) = &self.textures {
            pass.set_bind_group(2, textures, &[]);
        }
        if let Some(parameters) = parameters {
            pass.set_bind_group(MATERIAL_BIND_GROUP, parameters, &[]);
        }
        pass.set_vertex_buffer(0, self.mesh.vertex_buffer.slice(..));
        pass.set_index_buffer(indices.buffer.slice(..), indices.format);
        for range in index_ranges(&scene.draws[self.index].mesh.0) {
            pass.draw_indexed(range, 0, instances.clone());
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
