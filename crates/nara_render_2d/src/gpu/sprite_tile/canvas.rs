use std::{collections::HashMap, mem::size_of, ops::Range};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::{Entity, World, bevy_ecs::entity_disabling::Disabled};
use nara_render_core::{
    ExtractedView, RenderFramePacket, ViewLoadOp, ViewMapping2d, ViewportRect,
    gpu::{
        GraphPass, RenderPassContext, RenderPipelineCache, RenderTargetView, WgpuRenderError,
        begin_color_pass, premultiplied_clear_color,
    },
};
use nara_render_data::{CanvasBlendMode2d, CanvasGroup2d, ClipMask2d, RenderLayers};
use nara_scene::spatial::{ChildOf, GlobalTransform2d, InheritedVisibility};

use crate::{
    camera::{CameraLayers2d, parallax::ParallaxScratch},
    shader::builtin::{CANVAS_COMPOSITE_2D, CLIP_MASK_2D},
    sprite_render::{SpriteBatches, subtrees::ExtractedSubtrees},
};

use super::{
    Draw, DrawSource, MeshQueue, PreparedView, RasterClip, append_uniform, draw_list,
    meshes::QueuedGeometry, pipeline::UniformBindings,
};

/// Maximum number of nested canvas groups in a single view.
pub const MAX_CANVAS_GROUP_DEPTH: usize = 4;
pub(super) const STENCIL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Stencil8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Scissor {
    x: u32,
    y: u32,
    right: u32,
    bottom: u32,
}

impl From<ViewportRect> for Scissor {
    fn from(viewport: ViewportRect) -> Self {
        Self {
            x: viewport.physical_x,
            y: viewport.physical_y,
            right: viewport.physical_x.saturating_add(viewport.physical_width),
            bottom: viewport.physical_y.saturating_add(viewport.physical_height),
        }
    }
}

impl Scissor {
    fn intersect(self, other: Self) -> Option<Self> {
        let result = Self {
            x: self.x.max(other.x),
            y: self.y.max(other.y),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (result.x < result.right && result.y < result.bottom).then_some(result)
    }

    pub(super) fn apply(self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_scissor_rect(self.x, self.y, self.right - self.x, self.bottom - self.y);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Mask {
    x_axis: [f32; 2],
    y_axis: [f32; 2],
    translation: [f32; 2],
    half_size: [f32; 2],
    radius: f32,
    mode: u32,
    padding: [u32; 2],
}

impl Mask {
    fn clip(pixel_from_local: Affine2, clip: ClipMask2d, scissor: &mut Scissor) -> Option<Self> {
        let half = clip.size * 0.5;
        let determinant = pixel_from_local.matrix2.determinant();
        if !half.is_finite()
            || half.min_element() <= 0.0
            || !determinant.is_finite()
            || determinant == 0.0
        {
            return clip.inverted.then(Self::zeroed);
        }
        let radius = clip.corner_radius.max(0.0).min(half.min_element());
        let x = pixel_from_local.matrix2.x_axis * half.x;
        let y = pixel_from_local.matrix2.y_axis * half.y;
        const PIXEL_EPSILON: f32 = 0.0001;
        let aligned = (x.y.abs() <= PIXEL_EPSILON && y.x.abs() <= PIXEL_EPSILON)
            || (x.x.abs() <= PIXEL_EPSILON && y.y.abs() <= PIXEL_EPSILON);
        if aligned && radius == 0.0 && !clip.inverted {
            let center = pixel_from_local.translation;
            let half = x.abs() + y.abs();
            let minimum = (center - half - Vec2::splat(0.5)).ceil();
            let maximum = (center + half - Vec2::splat(0.5)).floor() + Vec2::ONE;
            *scissor = scissor.intersect(Scissor {
                x: minimum.x as u32,
                y: minimum.y as u32,
                right: maximum.x as u32,
                bottom: maximum.y as u32,
            })?;
            return Some(Self::zeroed());
        }
        let local_from_pixel = pixel_from_local.inverse();
        local_from_pixel.is_finite().then(|| Self {
            x_axis: local_from_pixel.matrix2.x_axis.to_array(),
            y_axis: local_from_pixel.matrix2.y_axis.to_array(),
            translation: local_from_pixel.translation.to_array(),
            half_size: half.to_array(),
            radius,
            mode: if clip.inverted { 2 } else { 1 },
            padding: [0; 2],
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CompositeUniform {
    tint: [f32; 4],
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Placement {
    scope: usize,
    scissor: Scissor,
    mask: Option<usize>,
}

struct ClipEntry {
    mask: Mask,
    parent: Option<usize>,
    offset: u64,
}

struct Scope {
    parent: Placement,
    blend: CanvasBlendMode2d,
    composite: CompositeUniform,
    depth: usize,
    offset: u64,
}

#[derive(Default)]
pub(super) struct CanvasViews {
    views: Vec<CanvasView>,
    owners: Vec<Range<usize>>,
}

impl CanvasViews {
    pub(super) fn clear(&mut self) {
        self.views.clear();
        self.owners.clear();
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
        meshes: &MeshQueue,
    ) {
        self.clear();
        if !world
            .get_resource::<ExtractedSubtrees>()
            .is_some_and(|extracted| extracted.has_effects)
        {
            return;
        }
        self.views
            .resize_with(frame.views().len(), CanvasView::default);
        let mut end = 0;
        let mut ancestry = Vec::new();
        let mut parallax = ParallaxScratch::default();
        for batch in sprites.as_slice() {
            let range = end..end + batch.instances.len();
            end = range.end;
            self.owners.push(range.clone());
            let Some(view_index) = frame.local_view_index(batch.view_index) else {
                continue;
            };
            let Some(owners) = sprites
                .owners
                .as_deref()
                .and_then(|owners| owners.get(range))
            else {
                continue;
            };
            let view = &frame.views()[view_index];
            let Some(capture) = ViewCapture::new(world, view, &mut ancestry, &mut parallax) else {
                continue;
            };
            let mut capture = capture;
            for &entity in owners {
                capture.capture(&mut self.views[view_index], entity);
            }
        }
        for (index, view) in frame.views().iter().enumerate() {
            let Some(mut capture) = ViewCapture::new(world, view, &mut ancestry, &mut parallax)
            else {
                continue;
            };
            for mesh in meshes.for_view(index) {
                capture.capture(&mut self.views[index], mesh.entity);
            }
        }
    }

    pub(super) fn get(&self, index: usize) -> Option<&CanvasView> {
        self.views.get(index).filter(|view| view.active)
    }

    pub(super) fn has_groups(&self) -> bool {
        self.views.iter().any(|view| view.depth != 0)
    }

    pub(super) fn sprite_owners<'a>(
        &self,
        sprites: &'a SpriteBatches,
        batch: usize,
    ) -> Option<&'a [Entity]> {
        sprites
            .owners
            .as_deref()?
            .get(self.owners.get(batch)?.clone())
    }

    pub(super) fn pack_uniforms(
        &mut self,
        bytes: &mut Vec<u8>,
        alignment: usize,
    ) -> Result<(), WgpuRenderError> {
        for canvas in &mut self.views {
            for scope in &mut canvas.scopes {
                scope.offset =
                    append_uniform(bytes, alignment, bytemuck::bytes_of(&scope.composite))?;
            }
            for entry in &mut canvas.masks {
                entry.offset = append_uniform(bytes, alignment, bytemuck::bytes_of(&entry.mask))?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct CanvasView {
    active: bool,
    placements: HashMap<Entity, Option<Placement>>,
    scopes: Vec<Scope>,
    masks: Vec<ClipEntry>,
    pub depth: usize,
    pub stencil: bool,
}

struct ViewCapture<'a> {
    world: &'a World,
    mapping: ViewMapping2d,
    viewport: ViewportRect,
    layers: RenderLayers,
    ancestry: &'a mut Vec<Entity>,
    parallax: &'a mut ParallaxScratch,
}

impl<'a> ViewCapture<'a> {
    fn new(
        world: &'a World,
        view: &ExtractedView,
        ancestry: &'a mut Vec<Entity>,
        parallax: &'a mut ParallaxScratch,
    ) -> Option<Self> {
        Some(Self {
            world,
            mapping: view.mapping_2d()?,
            viewport: view.viewport,
            layers: CameraLayers2d::for_view(world.get_resource(), view, |entity| {
                world.get(entity).copied()
            }),
            ancestry,
            parallax,
        })
    }

    fn capture(&mut self, canvas: &mut CanvasView, entity: Entity) {
        if let Some(placement) = self.placement(canvas, entity) {
            canvas.stencil |= placement.mask.is_some();
            if placement.scope != 0 {
                canvas.depth = canvas.depth.max(canvas.scopes[placement.scope - 1].depth);
            }
        }
    }

    fn placement(&mut self, canvas: &mut CanvasView, entity: Entity) -> Option<Placement> {
        self.ancestry.clear();
        let mut current = entity;
        let mut placement = loop {
            if let Some(captured) = canvas.placements.get(&current) {
                break *captured;
            }
            self.ancestry.push(current);
            if self.ancestry.len() > self.world.entities().len() as usize {
                break None;
            }
            let Some(parent) = self.world.get::<ChildOf>(current) else {
                break Some(Placement {
                    scope: 0,
                    scissor: self.viewport.into(),
                    mask: None,
                });
            };
            current = parent.parent();
        };
        while let Some(entity) = self.ancestry.pop() {
            placement = placement.and_then(|parent| self.node(canvas, entity, parent));
            canvas.placements.insert(entity, placement);
        }
        placement
    }

    fn node(
        &mut self,
        canvas: &mut CanvasView,
        entity: Entity,
        mut placement: Placement,
    ) -> Option<Placement> {
        let node = self.world.get_entity(entity).ok()?;
        let group = node.get::<CanvasGroup2d>();
        let mask = node.get::<ClipMask2d>();
        if group.is_none() && mask.is_none() {
            return Some(placement);
        }
        canvas.active = true;
        if node.contains::<Disabled>()
            || node
                .get::<InheritedVisibility>()
                .is_some_and(|visibility| !visibility.get())
            || node
                .get::<RenderLayers>()
                .is_some_and(|layers| !self.layers.intersects(*layers))
        {
            return None;
        }
        let effect = group.copied().unwrap_or_default();
        let opacity = saturate_opacity(effect.opacity) * saturate_opacity(effect.tint.a);
        if opacity == 0.0 {
            return None;
        }
        if effect.clip_rect.is_some() || mask.is_some() {
            let pixel_from_local =
                self.pixel_transform(entity, node.get::<GlobalTransform2d>()?)?;
            let group_clip = effect.clip_rect.map(|size| ClipMask2d {
                size,
                ..Default::default()
            });
            for clip in group_clip.into_iter().chain(mask.copied()) {
                let mask = Mask::clip(pixel_from_local, clip, &mut placement.scissor)?;
                if mask.mode != 0 {
                    let index = canvas.masks.len();
                    canvas.masks.push(ClipEntry {
                        mask,
                        parent: placement.mask,
                        offset: 0,
                    });
                    placement.mask = Some(index);
                }
            }
        }
        if group.is_some() {
            let depth = if placement.scope == 0 {
                1
            } else {
                canvas.scopes[placement.scope - 1].depth + 1
            };
            canvas.scopes.push(Scope {
                parent: placement,
                blend: effect.blend_mode,
                composite: CompositeUniform {
                    tint: [effect.tint.r, effect.tint.g, effect.tint.b, opacity],
                },
                depth,
                offset: 0,
            });
            placement.scope = canvas.scopes.len();
        }
        Some(placement)
    }

    fn pixel_transform(&mut self, entity: Entity, global: &GlobalTransform2d) -> Option<Affine2> {
        let mut affine = global.affine();
        if let Some(pose) = self
            .parallax
            .world_placement(self.world, entity, self.mapping)
        {
            affine.translation = pose.presented;
        }
        let scale = Vec2::new(
            self.viewport.physical_width as f32,
            -(self.viewport.physical_height as f32),
        ) * 0.5;
        let origin = Vec2::new(
            self.viewport.physical_x as f32,
            self.viewport.physical_y as f32,
        ) + scale.abs();
        let pixel_from_local = Affine2::from_cols(
            self.mapping.world_vector_to_clip(affine.matrix2.x_axis) * scale,
            self.mapping.world_vector_to_clip(affine.matrix2.y_axis) * scale,
            self.mapping.world_to_clip(affine.translation) * scale + origin,
        );
        pixel_from_local.is_finite().then_some(pixel_from_local)
    }
}

fn saturate_opacity(opacity: f32) -> f32 {
    if opacity.is_nan() {
        0.0
    } else {
        opacity.clamp(0.0, 1.0)
    }
}

enum Command {
    Draws(Placement, Vec<Draw>),
    Composite(usize),
}

pub(super) struct CanvasCommands(Vec<Vec<Command>>);

impl CanvasView {
    pub(super) fn commands<'a>(
        &self,
        view: &ExtractedView,
        draws: &[Draw],
        owners: impl Fn(usize) -> Option<&'a [Entity]>,
        auxiliary: &[QueuedGeometry],
    ) -> CanvasCommands {
        let mut commands = CanvasCommands((0..=self.scopes.len()).map(|_| Vec::new()).collect());
        let mut used = vec![false; self.scopes.len() + 1];
        let root = Placement {
            scope: 0,
            scissor: view.viewport.into(),
            mask: None,
        };
        let placement =
            |entity: Entity| self.placements.get(&entity).copied().unwrap_or(Some(root));
        for draw in draws {
            match draw.source {
                DrawSource::Sprite(start) => {
                    if let Some(items) = owners(start.0)
                        .and_then(|owners| owners.get(start.1..start.1 + draw.instances.len()))
                    {
                        let mut cursor = draw.instances.start;
                        // Preserve batching when adjacent instances use the same subtree and scissor.
                        for run in
                            items.chunk_by(|left, right| placement(*left) == placement(*right))
                        {
                            let end = cursor + run.len() as u32;
                            if let Some(placement) = placement(run[0]) {
                                self.push(
                                    &mut commands,
                                    &mut used,
                                    placement,
                                    Draw {
                                        instances: cursor..end,
                                        source: DrawSource::Sprite(super::DrawPosition(
                                            start.0,
                                            start.1 + (cursor - draw.instances.start) as usize,
                                        )),
                                        ..draw.clone()
                                    },
                                );
                            }
                            cursor = end;
                        }
                    } else {
                        self.push(&mut commands, &mut used, root, draw.clone());
                    }
                }
                DrawSource::Aux(index) => {
                    if let Some(placement) =
                        auxiliary.get(index).and_then(|aux| placement(aux.entity))
                    {
                        self.push(&mut commands, &mut used, placement, draw.clone());
                    }
                }
            }
        }
        commands
    }

    fn push(
        &self,
        commands: &mut CanvasCommands,
        used: &mut [bool],
        placement: Placement,
        draw: Draw,
    ) {
        let mut scope = placement.scope;
        while scope != 0 && !used[scope] {
            used[scope] = true;
            let parent = self.scopes[scope - 1].parent.scope;
            // A flattened group occupies the painter position of its first visible draw.
            commands.0[parent].push(Command::Composite(scope));
            scope = parent;
        }
        let commands = &mut commands.0[placement.scope];
        if let Some(Command::Draws(previous, items)) = commands.last_mut()
            && *previous == placement
        {
            items.push(draw);
        } else {
            commands.push(Command::Draws(placement, vec![draw]));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CompositeBlend {
    Normal,
    Additive,
    MultiplyBackdrop,
    MultiplySource,
}

pub(super) struct CanvasComposite {
    shader: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipelines: RenderPipelineCache<(wgpu::TextureFormat, CompositeBlend)>,
    bindings: UniformBindings,
    stencil: Option<StencilWriter>,
    frame: u64,
}

impl CanvasComposite {
    pub(super) fn new(device: &wgpu::Device, frame: u64) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_2d_canvas"),
            source: wgpu::ShaderSource::Wgsl(CANVAS_COMPOSITE_2D.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_2d_canvas"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(
                            size_of::<CompositeUniform>() as u64
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        Self {
            shader,
            layout,
            pipelines: RenderPipelineCache::new(device, 16),
            bindings: UniformBindings::default(),
            stencil: None,
            frame,
        }
    }

    pub(super) fn prune(&mut self, frame: u64) {
        self.frame = frame;
        self.bindings.prune(frame);
    }

    pub(super) fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
        view: &ExtractedView,
        canvas: &CanvasView,
        commands: &CanvasCommands,
        prepared: &PreparedView,
    ) -> Result<(), WgpuRenderError> {
        let targets = (0..=canvas.depth)
            .map(|index| pass.write(index).map(|bound| bound.target))
            .collect::<Result<Vec<_>, _>>()?;
        let stencil = canvas
            .stencil
            .then(|| pass.write(canvas.depth + 1).map(|bound| bound.target.view))
            .transpose()?;
        let mut recorder = CanvasRecorder {
            ctx,
            view: *view,
            targets: &targets,
            stencil,
            mask: None,
            canvas,
            commands,
            prepared,
        };
        self.scope(&mut recorder, 0, 0, view.load)
    }

    fn scope(
        &mut self,
        recorder: &mut CanvasRecorder<'_, '_>,
        scope: usize,
        depth: usize,
        load: ViewLoadOp,
    ) -> Result<(), WgpuRenderError> {
        let target = recorder.targets[depth];
        if let ViewLoadOp::Clear(color) = load {
            drop(begin_color_pass(
                recorder.ctx.encoder,
                target.view,
                "nara_2d_canvas_clear",
                wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            ));
        }
        let view = ExtractedView {
            load: ViewLoadOp::Load,
            ..recorder.view
        };
        for command in &recorder.commands.0[scope] {
            match command {
                Command::Draws(placement, draws) => {
                    if let Some(stencil) = recorder.stencil
                        && recorder.mask != Some(placement.mask)
                    {
                        let writer = self
                            .stencil
                            .get_or_insert_with(|| StencilWriter::new(recorder.ctx.device));
                        writer.write(
                            recorder,
                            stencil,
                            placement.mask,
                            (&mut self.bindings, self.frame),
                        )?;
                        recorder.mask = Some(placement.mask);
                    }
                    let clip = RasterClip {
                        scissor: placement.scissor,
                        stencil: recorder.stencil,
                    };
                    draw_list(
                        recorder.ctx.encoder,
                        target,
                        &view,
                        recorder.prepared,
                        draws,
                        None,
                        clip,
                    );
                    recorder.ctx.record_draw_calls(draws.len());
                    recorder.ctx.record_world_instances(
                        draws.iter().map(|draw| draw.instances.len()).sum(),
                    );
                }
                Command::Composite(child) => {
                    self.scope(
                        recorder,
                        *child,
                        depth + 1,
                        ViewLoadOp::Clear(Color::TRANSPARENT),
                    )?;
                    self.composite(
                        recorder,
                        target,
                        recorder.targets[depth + 1],
                        &recorder.canvas.scopes[*child - 1],
                    )?;
                }
            }
        }
        Ok(())
    }

    fn composite(
        &mut self,
        recorder: &mut CanvasRecorder<'_, '_>,
        target: RenderTargetView<'_>,
        source: RenderTargetView<'_>,
        scope: &Scope,
    ) -> Result<(), WgpuRenderError> {
        let uniform = recorder.uniform::<CompositeUniform>(scope.offset)?;
        let ctx = &mut *recorder.ctx;
        let viewport = recorder.view.viewport;
        let binding = self.bindings.bind(
            ctx.device,
            &self.layout,
            uniform,
            vec![(1, source.view.clone())],
            self.frame,
        );
        let modes: &[CompositeBlend] = match scope.blend {
            CanvasBlendMode2d::Normal => &[CompositeBlend::Normal],
            CanvasBlendMode2d::Additive => &[CompositeBlend::Additive],
            CanvasBlendMode2d::Multiply => &[
                CompositeBlend::MultiplyBackdrop,
                CompositeBlend::MultiplySource,
            ],
        };
        let mut pass = begin_color_pass(
            ctx.encoder,
            target.view,
            "nara_2d_canvas_composite",
            wgpu::LoadOp::Load,
        );
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        scope.parent.scissor.apply(&mut pass);
        pass.set_bind_group(0, &binding, &[]);
        for &mode in modes {
            let (pipeline, ()) =
                self.pipelines
                    .get_or_try_create((target.format, mode), self.frame, |device| {
                        Ok((
                            create_pipeline(
                                device,
                                &self.shader,
                                &self.layout,
                                target.format,
                                mode,
                            ),
                            (),
                        ))
                    })?;
            pass.set_pipeline(&pipeline);
            pass.draw(0..3, 0..1);
        }
        drop(pass);
        ctx.record_draw_calls(modes.len());
        Ok(())
    }
}

struct CanvasRecorder<'a, 'gpu> {
    ctx: &'a mut RenderPassContext<'gpu>,
    view: ExtractedView,
    targets: &'a [RenderTargetView<'a>],
    stencil: Option<&'a wgpu::TextureView>,
    mask: Option<Option<usize>>,
    canvas: &'a CanvasView,
    commands: &'a CanvasCommands,
    prepared: &'a PreparedView,
}

impl<'a> CanvasRecorder<'a, '_> {
    fn uniform<T>(&self, offset: u64) -> Result<wgpu::BufferBinding<'a>, WgpuRenderError> {
        let buffer = self
            .prepared
            .canvas_uniforms
            .as_ref()
            .ok_or(WgpuRenderError::Capacity("missing canvas uniforms"))?;
        Ok(wgpu::BufferBinding {
            buffer,
            offset,
            size: wgpu::BufferSize::new(size_of::<T>() as u64),
        })
    }
}

struct StencilWriter {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

impl StencilWriter {
    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_2d_clip_mask"),
            source: wgpu::ShaderSource::Wgsl(CLIP_MASK_2D.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nara_2d_clip_mask"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[],
            }),
            depth_stencil: Some(stencil_state(true)),
            primitive: Default::default(),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Self { pipeline, layout }
    }

    fn write(
        &self,
        recorder: &mut CanvasRecorder<'_, '_>,
        stencil: &wgpu::TextureView,
        mut mask: Option<usize>,
        (bindings, frame): (&mut UniformBindings, u64),
    ) -> Result<(), WgpuRenderError> {
        let mut groups = Vec::new();
        while let Some(index) = mask {
            let entry = &recorder.canvas.masks[index];
            let uniform = recorder.uniform::<Mask>(entry.offset)?;
            groups.push(bindings.bind(
                recorder.ctx.device,
                &self.layout,
                uniform,
                Vec::new(),
                frame,
            ));
            mask = entry.parent;
        }
        // Start covered and clear the outside of each mask. Intersections are order
        // independent and use a single stencil bit regardless of hierarchy depth.
        let ctx = &mut *recorder.ctx;
        let viewport = recorder.view.viewport;
        let mut pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nara_2d_clip_mask"),
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1),
                    store: wgpu::StoreOp::Store,
                }),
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
        pass.set_pipeline(&self.pipeline);
        for group in &groups {
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
        drop(pass);
        ctx.record_draw_calls(groups.len());
        Ok(())
    }
}

pub(super) fn stencil_state(write: bool) -> wgpu::DepthStencilState {
    let face = if write {
        wgpu::StencilFaceState {
            pass_op: wgpu::StencilOperation::Zero,
            ..Default::default()
        }
    } else {
        wgpu::StencilFaceState {
            compare: wgpu::CompareFunction::Equal,
            ..Default::default()
        }
    };
    wgpu::DepthStencilState {
        format: STENCIL_FORMAT,
        depth_write_enabled: None,
        depth_compare: None,
        stencil: wgpu::StencilState {
            front: face,
            back: face,
            read_mask: 1,
            write_mask: u32::from(write),
        },
        bias: Default::default(),
    }
}

fn create_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    bindings: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    mode: CompositeBlend,
) -> wgpu::RenderPipeline {
    use wgpu::{BlendComponent, BlendFactor, BlendOperation, ColorWrites};

    // Multiply needs both premultiplied colors and both coverages. Keep the original
    // backdrop alpha for the second blend, then write the source-over alpha once.
    let (src_factor, dst_factor, write_mask) = match mode {
        CompositeBlend::Normal => (
            BlendFactor::One,
            BlendFactor::OneMinusSrcAlpha,
            ColorWrites::ALL,
        ),
        CompositeBlend::Additive => (BlendFactor::One, BlendFactor::One, ColorWrites::ALL),
        CompositeBlend::MultiplyBackdrop => (
            BlendFactor::Dst,
            BlendFactor::OneMinusSrcAlpha,
            ColorWrites::COLOR,
        ),
        CompositeBlend::MultiplySource => (
            BlendFactor::OneMinusDstAlpha,
            BlendFactor::One,
            ColorWrites::ALL,
        ),
    };
    let blend = wgpu::BlendState {
        color: BlendComponent {
            src_factor,
            dst_factor,
            operation: BlendOperation::Add,
        },
        alpha: BlendComponent::OVER,
    };
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("nara_2d_canvas"),
        bind_group_layouts: &[Some(bindings)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_2d_canvas"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}
