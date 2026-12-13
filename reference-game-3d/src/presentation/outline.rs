use nara::{
    asset::{AssetResolver, model::MeshTopology},
    core::Mat4,
    ecs::schedule::IntoScheduleConfigs,
    prelude::*,
    render_core::{RenderFramePacket, ViewportRect, graph::PassId, view::RenderExtractSet},
    render_wgpu::{
        PooledTextureDescriptor, RenderPass, RenderPassContext, RenderPassRegistry,
        WgpuRenderError,
        post_process::{PostProcessStage, SelectionOutline},
        wgpu,
    },
    scene::spatial::{GlobalTransform3d, InheritedVisibility},
    window::{PrimaryWindowId, Window},
};

use crate::{
    GameResult,
    simulation::{Phase, Run},
};

const MASK: PassId = PassId("relay_vault.selection_mask");
const OUTLINE: PassId = PassId("relay_vault.selection_outline");
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Renders the active objective and the level geometry that can occlude it into a mask.
#[derive(Component)]
pub(crate) enum OutlineGeometry {
    Occluder,
    Objective(Phase),
}

#[derive(Clone, Copy, Resource)]
pub(crate) struct ObjectiveMask {
    pub(crate) image: Handle<RenderImage2d>,
    target: RenderTarget,
}

pub(super) fn install(app: &mut App, camera: Entity, target: RenderTarget) -> GameResult<()> {
    let image = RenderImage2d::allocate_handle()?;
    let world = app.world_mut()?;
    world.insert_resource(ObjectiveMask { image, target });
    let mut passes = world
        .get_non_send_mut::<RenderPassRegistry>()
        .ok_or("Relay Vault needs the 3D render pass registry")?;
    passes.register_overlay(
        MASK,
        MaskPass {
            image,
            camera,
            vertices: Vec::new(),
            occluders: 0,
            pipeline: None,
        },
    )?;
    passes.register_post_process(
        OUTLINE,
        PostProcessStage::AfterToneMapping,
        SelectionOutline::from_frame_image(Color::rgb(0.10, 0.90, 0.85), image),
    )?;
    app.add_systems(
        RenderExtract,
        resize_mask.before(RenderExtractSet::AdditionalViews),
    )?;
    Ok(())
}

fn resize_mask(
    mask: Res<ObjectiveMask>,
    primary: Option<Res<PrimaryWindowId>>,
    canvas: Option<Res<WorldCanvas>>,
    windows: Query<&Window>,
    mut targets: ResMut<RenderImageTargets>,
) {
    let extent = match mask.target {
        RenderTarget::Image(image) => targets.get(image).map(|packet| packet.extent()),
        target => target
            .window_id(primary.map(|primary| primary.0))
            .and_then(|id| {
                let resolution = windows.iter().find(|window| window.id == id)?.resolution;
                let extent = Extent2d::new(resolution.physical_width, resolution.physical_height)?;
                Some(canvas.as_ref().map_or(extent, |canvas| canvas.extent()))
            }),
    };
    let Some(packet) = extent.and_then(|extent| RenderImagePacket::new(mask.image, extent).ok())
    else {
        if targets.get(mask.image).is_some() {
            targets.remove(mask.image);
        }
        return;
    };
    let packet = packet.with_post_process_mode(PostProcessMode::Disabled);
    if targets.get(mask.image) != Some(packet) {
        targets.insert(packet);
        targets.add_dependency(RenderTargetDependency {
            producer: mask.image,
            consumer: mask.target,
        });
    }
}

struct MaskPass {
    image: Handle<RenderImage2d>,
    camera: Entity,
    vertices: Vec<[f32; 4]>,
    occluders: u32,
    pipeline: Option<(wgpu::Device, wgpu::TextureFormat, wgpu::RenderPipeline)>,
}

impl RenderPass for MaskPass {
    fn scratch_textures(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        _: wgpu::TextureFormat,
    ) -> Vec<PooledTextureDescriptor> {
        if frame.logical_target() == RenderTarget::Image(self.image) {
            vec![PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                ..PooledTextureDescriptor::target(extent, DEPTH)
            }]
        } else {
            Vec::new()
        }
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.vertices.clear();
        self.occluders = 0;
        if frame.logical_target() != RenderTarget::Image(self.image) {
            return;
        }
        let Some(mapping) = world
            .get::<Camera3d>(self.camera)
            .zip(world.get::<GlobalTransform3d>(self.camera))
            .and_then(|(camera, pose)| {
                camera.view_mapping(
                    pose.matrix(),
                    ViewportRect::from_extent(frame.target().extent())?,
                )
            })
        else {
            return;
        };
        let phase = world.resource::<Run>().phase;
        let Some(mut geometry) = world.try_query::<(
            &Mesh3d,
            &GlobalTransform3d,
            &InheritedVisibility,
            &OutlineGeometry,
        )>() else {
            return;
        };
        if matches!(phase, Phase::FindCell | Phase::ChargeGate) {
            let selected = |role: &OutlineGeometry| matches!(role, OutlineGeometry::Objective(objective) if *objective == phase);
            let visible =
                |(_, _, visibility, _): &(_, _, &InheritedVisibility, _)| visibility.get();
            let clip = mapping.world_to_clip_matrix();
            for (mesh, pose, _, _) in geometry
                .iter(world)
                .filter(visible)
                .filter(|(.., role)| !selected(role))
            {
                append(world, &mut self.vertices, mesh, clip * pose.matrix());
            }
            self.occluders = self.vertices.len() as u32;
            for (mesh, pose, _, _) in geometry
                .iter(world)
                .filter(visible)
                .filter(|(.., role)| selected(role))
            {
                append(world, &mut self.vertices, mesh, clip * pose.matrix());
            }
        }
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if context.frame.logical_target() != RenderTarget::Image(self.image) {
            return Ok(());
        }
        let count = self.vertices.len() as u32;
        if count == self.occluders {
            // A mask with no active or visible objective still clears the previous frame's value.
            context.begin_color_pass(MASK.0, wgpu::LoadOp::Clear(wgpu::Color::BLACK));
            return Ok(());
        }
        let vertex_buffer = context.upload_buffer(
            MASK.0,
            wgpu::BufferUsages::VERTEX,
            bytemuck::cast_slice(&self.vertices),
        )?;
        let format = context.target.format;
        if self
            .pipeline
            .as_ref()
            .is_none_or(|(device, cached, _)| device != context.device || *cached != format)
        {
            self.pipeline = Some((
                context.device.clone(),
                format,
                pipeline(context.device, format),
            ));
        }
        let (_, _, pipeline) = self
            .pipeline
            .as_ref()
            .expect("selection pipeline was created");
        let depth = context.scratch_texture(0)?.target.view;
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(MASK.0),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: context.target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, vertex_buffer.slice(..));
        pass.draw(0..self.occluders, 0..1);
        pass.draw(self.occluders..count, 1..2);
        drop(pass);
        context.record_draw_calls(2);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
    }
}

fn append(world: &World, vertices: &mut Vec<[f32; 4]>, mesh: &Mesh3d, clip: Mat4) {
    if let Some(mesh) = AssetResolver::resolve(world, Some(&mesh.0)).value
        && mesh.topology() == MeshTopology::TriangleList
    {
        vertices.extend(
            mesh.indices()
                .iter()
                .map(|index| (clip * mesh.positions()[index as usize].extend(1.0)).to_array()),
        );
    }
}

fn pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(MASK.0),
        source: wgpu::ShaderSource::Wgsl(
            r"
            struct Vertex { @builtin(position) clip: vec4f, @location(0) coverage: f32 }
            @vertex fn vs(@location(0) clip: vec4f, @builtin(instance_index) band: u32) -> Vertex {
                return Vertex(clip, f32(band));
            }
            @fragment fn fs(vertex: Vertex) -> @location(0) vec4f {
                return vec4f(vertex.coverage, 0.0, 0.0, 1.0);
            }
        "
            .into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(MASK.0),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<[f32; 4]>() as u64,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x4],
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        primitive: wgpu::PrimitiveState {
            cull_mode: Some(wgpu::Face::Back),
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}
