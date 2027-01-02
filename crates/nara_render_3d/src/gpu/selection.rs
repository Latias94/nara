//! A reverse-Z selection image for post-processing and offscreen inspection.
use crate::gpu::bindings;
use crate::gpu::{GpuResult, pipeline::DEPTH_FORMAT};
use crate::{Camera, ViewVisibility};
use nara_animation::MeshSkin3d;
use nara_asset::model::Material3dAsset;
use nara_asset::{
    AssetSnapshots, Handle, TextureRef,
    image::{ImageAsset, SamplerDescriptor},
    model::{AlphaMode, MeshAsset, MeshTopology, TextureUvSet},
};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedViews, FrozenFeatureFrame, RenderFramePacket, RenderImage2d, RenderTarget,
    ViewDimension, ViewMapping3d, ViewportRect,
    gpu::{
        BindGroupKind, GpuAllocationId, GpuContext, GpuEpoch, PooledTextureDescriptor,
        RasterPipeline, RenderPass, RenderPassContext, WgpuRenderError, begin_raster_pass, binding,
        color_attachment, depth_attachment, mesh_asset, sampler_binding, texture_binding,
    },
    view::AdditionalViews,
};
use nara_render_data_3d::{DetailLayer3d, Mesh3d, SkinnedMesh, StandardMaterial};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
use std::sync::Arc;

const LABEL: &str = "3d.selection_mask";

fn selection_camera(
    world: &World,
    frame: &RenderFramePacket,
    entity: Entity,
) -> Option<(ViewMapping3d, ViewportRect, nara_render_data::RenderLayers)> {
    let target = ViewportRect::from_extent(frame.target().extent())?;
    // A separate mask image normally has no camera of its own. The extracted
    // scene still carries the final shot after CameraShotOverrides is drained.
    let scene = world.get_resource::<ExtractedViews>();
    let additional = world.get_resource::<AdditionalViews>();
    let view = frame
        .views()
        .iter()
        .chain(scene.into_iter().flat_map(ExtractedViews::as_slice))
        .chain(
            additional
                .and_then(|views| views.views(ViewDimension::ThreeD))
                .unwrap_or_default(),
        )
        .find(|view| view.camera_entity == entity && view.mapping_3d().is_some());
    let camera = world.get::<Camera>(entity);
    if let Some(camera) = camera {
        camera.pbr()?;
        if !camera.is_active(
            world.get::<nara_render_data::CameraBinding>(entity),
            world.get::<InheritedVisibility>(entity),
            world.get::<nara_ecs::Disabled>(entity).is_some(),
        ) {
            return None;
        }
    }
    let Some(view) = view else {
        // Never reconstruct a camera omitted by the extractor or another packet view.
        if !frame.views().is_empty() || scene.is_some() || additional.is_some() {
            return None;
        }
        let global = world.get::<GlobalTransform>(entity)?;
        let pose = crate::gpu::presentation_pose(world, entity, global).into();
        return Some((
            camera?.mapping_3d(pose, target)?,
            target,
            camera?.render_layers,
        ));
    };
    let mapping = view.mapping_3d()?;
    let layers = nara_render_data::RenderLayers::from_mask(view.view_layers);
    if view.target == frame.logical_target() {
        return Some((mapping, view.viewport, layers));
    }
    let source_aspect = view.viewport.extent().aspect_ratio()?;
    let target_aspect = target.extent().aspect_ratio()?;
    if camera
        .and_then(Camera::pbr)
        .and_then(|c| c.aspect_ratio)
        .is_none()
        && source_aspect != target_aspect
        && let Some(mut projection) = mapping.view_to_clip_matrix()
        && let Some(normal) = mapping.world_to_view_normal_matrix()
        && let Some(origin) = mapping.camera_world_position()
    {
        // Both projection types preserve vertical framing. The normal matrix
        // is the transpose of the captured camera's world-space linear part.
        projection.x_axis.x *= source_aspect / target_aspect;
        let mut pose = nara_core::Mat4::from_mat3(normal.transpose());
        pose.w_axis = origin.extend(1.0);
        return Some((
            ViewMapping3d::from_camera(pose, projection)?,
            target,
            layers,
        ));
    }
    Some((mapping, target, layers))
}

#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct Draw {
    clip: [[f32; 4]; 4],
    skin: [u32; 4],
}

// Only masked draws consume a slot. Draw.skin.w is one-based so the opaque
// path keeps its original stride and needs no extra storage or texture binds.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct CutoutParameters {
    u: [f32; 4],
    v: [f32; 4],
    alpha_cutoff: [f32; 2],
    uv1: u32,
    flags: u32,
    model: [[f32; 4]; 4],
    phase_u: [f32; 4],
    phase_v: [f32; 4],
}

// Keep interpolation and derivatives on the linear part of the model. Apply the
// projected translation after the UV transform so rotated and mirrored maps retain phase.
fn projected_phase(
    translation: nara_core::Vec3,
    row: [f32; 4],
    scale: f32,
    address: nara_asset::image::AddressMode,
) -> [f32; 4] {
    use nara_asset::image::AddressMode;
    let p = translation.as_dvec3() * f64::from(scale);
    let mut phase = [0.; 4];
    for (axis, value) in phase[..3].iter_mut().enumerate() {
        let offset = p[(axis + 1) % 3] * f64::from(row[0])
            + p[(axis + 2) % 3] * f64::from(row[1])
            + f64::from(row[2]);
        *value = match address {
            AddressMode::Repeat => offset.rem_euclid(1.),
            AddressMode::MirrorRepeat => offset.rem_euclid(2.),
            AddressMode::ClampToEdge => offset,
        } as f32;
    }
    phase
}

fn selection_alpha(alpha: f32) -> f32 {
    if alpha.is_finite() {
        alpha.clamp(0., 1.)
    } else {
        1.
    }
}

#[test]
fn invalid_selection_alpha_is_finite() {
    assert!(selection_alpha(f32::NAN).is_finite());
    let phase = projected_phase(
        nara_core::Vec3::splat(2_097_152.),
        [1., 0., 0.0625, 0.],
        1.,
        nara_asset::image::AddressMode::Repeat,
    );
    assert_eq!(phase, [0.0625, 0.0625, 0.0625, 0.]);
}

struct Cutout {
    image: Option<Arc<ImageAsset>>,
    target: Option<Handle<RenderImage2d>>,
    sampler: SamplerDescriptor,
    parameters: CutoutParameters,
}

impl Cutout {
    fn projected(&self) -> bool {
        self.parameters.u[3] > 0.0
    }

    fn capture(
        world: &World,
        images: &mut AssetSnapshots<ImageAsset>,
        material: &Material3dAsset,
        surface: &DetailLayer3d,
        model: nara_core::Mat4,
    ) -> Option<Self> {
        let desc = material.descriptor();
        let AlphaMode::Mask { cutoff } = desc.alpha_mode else {
            return None;
        };
        let map = desc.base_color_texture.as_ref();
        let image = map.and_then(|map| match &map.texture {
            TextureRef::Image(slot) => images.resolve(world, slot),
            TextureRef::RenderTarget(_) => None,
        });
        let uv = map.map(|map| map.uv_transform).unwrap_or_default();
        let (sin, cos) = uv.rotation.sin_cos();
        let uv1 = map.is_some_and(|map| map.uv_set == TextureUvSet::Uv1);
        // Use the same finite scale and clamped/default exponent as stock PBR.
        let [.., scale, sharpness] = surface.procedural_key().map(f32::from_bits);
        let sampler = map.map(|map| map.sampler).unwrap_or_default();
        let u = [cos * uv.scale.x, sin * uv.scale.y, uv.offset.x, scale];
        let v = [-sin * uv.scale.x, cos * uv.scale.y, uv.offset.y, sharpness];
        let translation = model.w_axis.truncate();
        Some(Self {
            image,
            target: map.and_then(|map| map.texture.target()),
            sampler,
            parameters: CutoutParameters {
                u,
                v,
                phase_u: projected_phase(translation, u, scale, sampler.address_mode_u),
                phase_v: projected_phase(translation, v, scale, sampler.address_mode_v),
                alpha_cutoff: [selection_alpha(desc.base_color.a), cutoff],
                uv1: u32::from(uv1),
                // Match vertex tint, sharp sampling and vertex AO flags in pbr::bindings.
                flags: (u32::from(desc.use_vertex_colors) << 2)
                    | (u32::from(desc.sharp_bilinear) << 7)
                    | (u32::from(desc.vertex_alpha_as_ao) << 8),
                model: model.to_cols_array_2d(),
            },
        })
    }

    fn view(
        &self,
        ctx: &mut RenderPassContext<'_>,
    ) -> GpuResult<(wgpu::TextureView, Option<GpuAllocationId>)> {
        if let Some(image) = &self.image {
            let (view, id, _) = ctx.sampled_image_with_residency(image)?;
            return Ok((view, Some(id)));
        }
        if let Some(output) = self
            .target
            .and_then(|target| ctx.frame_image_output(target))
            && let Some(view) = output.native_view()
        {
            return Ok((view.clone(), Some(output.allocation_id())));
        }
        Ok((ctx.white_image()?, None))
    }
}

/// Resolved mesh and stock surface inputs for selection and occlusion.
pub struct SelectionMesh3d {
    pub entity: Entity,
    pub mesh: Arc<MeshAsset>,
    pub transform: nara_core::Mat4,
    pub material: Option<Arc<Material3dAsset>>,
    pub surface: DetailLayer3d,
    selected: bool,
    joint_offset: u32,
    joint_count: u32,
    cutout: u32,
}

/// All data required to prepare a selection mask, including the extracted skin palettes.
pub struct SelectionSnapshot3d {
    pub frame: RenderFramePacket,
    pub camera_entity: Entity,
    pub camera: Option<ViewMapping3d>,
    viewport: Option<ViewportRect>,
    classify_material: Option<fn(&SelectionMesh3d) -> bool>,
    meshes: Vec<SelectionMesh3d>,
    cutouts: Vec<Cutout>,
    joints: Vec<[[f32; 4]; 4]>,
}

impl SelectionSnapshot3d {
    /// Plan selections and occluders in the same order as the frozen mesh buffers.
    pub fn plan(&self) -> impl ExactSizeIterator<Item = (&SelectionMesh3d, bool)> {
        self.meshes.iter().map(move |mesh| {
            let selected = self
                .classify_material
                .map_or(mesh.selected, |classify| classify(mesh));
            (mesh, selected)
        })
    }

    fn prepare(&self, draws: &mut Vec<Draw>) {
        draws.clear();
        let Some(camera) = self
            .camera
            .and_then(nara_render_data_3d::view_geometry::CameraGeometry3d::new)
        else {
            return;
        };
        let origin = camera.relative_origin(None);
        let clip = camera.relative_clip(origin);
        draws.extend(self.plan().map(|(mesh, selected)| Draw {
            clip: model_clip(clip, origin, mesh.transform).to_cols_array_2d(),
            skin: [
                mesh.joint_offset,
                mesh.joint_count,
                selected.into(),
                mesh.cutout,
            ],
        }));
    }
}

fn model_clip(
    clip: nara_core::Mat4,
    origin: nara_core::Vec3,
    mut model: nara_core::Mat4,
) -> nara_core::Mat4 {
    model.w_axis = (model.w_axis.as_dvec4() - origin.as_dvec3().extend(0.0)).as_vec4();
    clip * model
}

#[test]
fn mask_projection_preserves_small_offsets_in_large_worlds() {
    use nara_core::{Mat4, Quat, Vec3};
    use nara_render_data_3d::view_geometry::CameraGeometry3d;
    let project = |origin| {
        let pose = Mat4::from_rotation_translation(Quat::from_rotation_y(0.42), origin);
        let mapping = crate::CameraProjection::default()
            .view_mapping(pose, ViewportRect::new(0, 0, 160, 100).unwrap())
            .unwrap();
        let camera = CameraGeometry3d::new(mapping).unwrap();
        let basis = camera.relative_origin(None);
        model_clip(
            camera.relative_clip(basis),
            basis,
            Mat4::from_translation(origin + Vec3::new(0.125, 0.25, -4.0)),
        )
    };
    assert!(project(Vec3::ZERO).abs_diff_eq(project(Vec3::splat(524288.)), 1e-6));
}

enum Classifier {
    Entity(fn(&World, Entity) -> Option<bool>),
    Material(fn(&SelectionMesh3d) -> bool),
}

struct Pipeline {
    raw: wgpu::RenderPipeline,
    groups: bindings::PassBindings,
}

impl Pipeline {
    fn new(ctx: &RenderPassContext<'_>, vertex: &str, fragment: &str) -> Self {
        let shader = bindings::shader(ctx.device, LABEL, crate::shader::builtin::SELECTION());
        let targets = [Some(ctx.target.format.into())];
        let raw = RasterPipeline {
            vertex: (&shader, vertex),
            buffers: &[Some(mesh_asset::Vertex::LAYOUT)],
            depth: Some(nara_render_core::gpu::depth_state(
                DEPTH_FORMAT,
                true,
                wgpu::CompareFunction::GreaterEqual,
            )),
            cache: ctx.pipeline_cache(),
            ..RasterPipeline::fullscreen(LABEL, &shader, fragment, &targets)
        }
        .create(ctx.device);
        Self {
            raw,
            groups: Default::default(),
        }
    }

    fn bind(
        &mut self,
        device: &wgpu::Device,
        draws: &(wgpu::Buffer, GpuAllocationId),
        joints: &(wgpu::Buffer, GpuAllocationId),
    ) -> (&wgpu::RenderPipeline, wgpu::BindGroup) {
        let group = self.groups.group(
            device,
            &self.raw.get_bind_group_layout(0),
            (
                BindGroupKind::Other,
                LABEL,
                &[
                    binding(0, draws.0.as_entire_binding()),
                    binding(1, joints.0.as_entire_binding()),
                ],
            ),
            [Some(draws.1), Some(joints.1)],
        );
        (&self.raw, group)
    }
}

#[derive(Default)]
struct CutoutBindings {
    pipelines: [Option<Pipeline>; 2],
    groups: bindings::PassBindings,
}

impl CutoutBindings {
    fn prepare(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        cutouts: &[Cutout],
    ) -> GpuResult<Vec<wgpu::BindGroup>> {
        if cutouts.is_empty() {
            return Ok(Vec::new());
        }
        // Auto layouts belong to their pipeline, even for identical bindings.
        let mut layouts = [None, None];
        let data: Vec<_> = cutouts.iter().map(|mask| mask.parameters).collect();
        let (buffer, allocation) = ctx.upload_buffer_with_allocation(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&data),
        )?;
        let mut bindings = Vec::with_capacity(cutouts.len());
        for mask in cutouts {
            let projected = mask.projected();
            let index = usize::from(projected);
            let layout = layouts[index].get_or_insert_with(|| {
                let pipeline = self.pipelines[index].get_or_insert_with(|| {
                    if projected {
                        Pipeline::new(ctx, "vs_projected", "fs_projected")
                    } else {
                        Pipeline::new(ctx, "vs_mask", "fs_mask")
                    }
                });
                pipeline.raw.get_bind_group_layout(1)
            });
            let (view, image_id) = mask.view(ctx)?;
            let sampler = ctx.image_sampler(mask.sampler);
            bindings.push(self.groups.group(
                ctx.device,
                layout,
                (
                    BindGroupKind::Other,
                    LABEL,
                    &[
                        binding(0, buffer.as_entire_binding()),
                        texture_binding(1, &view),
                        sampler_binding(2, &sampler),
                    ],
                ),
                [Some(allocation), image_id],
            ));
        }
        Ok(bindings)
    }
}

type SelectionMeshQuery = (
    Entity,
    &'static Mesh3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

/// Register as an overlay on a mask image, then composite with `SelectionOutline::from_frame_image`.
/// Mesh buffers use the same device residency and vertex layout as the main renderer.
pub struct SelectionMask3dPass {
    image: Handle<RenderImage2d>,
    camera: Entity,
    classify: Classifier,
    mesh_query: nara_ecs::CachedQuery<SelectionMeshQuery>,
    snapshots: AssetSnapshots<MeshAsset>,
    materials: AssetSnapshots<Material3dAsset>,
    images: AssetSnapshots<ImageAsset>,
    prepared: Option<FrozenFeatureFrame<SelectionSnapshot3d>>,
    draws: Vec<Draw>,
    skin_model_scratch: Vec<nara_core::Affine3A>,
    skin_palette: Vec<nara_core::Mat4>,
    pipeline: Option<(GpuEpoch, wgpu::TextureFormat, Pipeline)>,
    masked: CutoutBindings,
}

impl SelectionMask3dPass {
    /// The classifier returns `Some(true)` for selections, `Some(false)` for occluders,
    /// and `None` for unrelated geometry.
    pub fn new(
        image: Handle<RenderImage2d>,
        camera: Entity,
        classify: fn(&World, Entity) -> Option<bool>,
    ) -> Self {
        Self::with_classifier(image, camera, Classifier::Entity(classify))
    }

    /// Select meshes by their frozen material during planning. Other visible meshes occlude them.
    pub fn from_materials(
        image: Handle<RenderImage2d>,
        camera: Entity,
        classify: fn(&SelectionMesh3d) -> bool,
    ) -> Self {
        Self::with_classifier(image, camera, Classifier::Material(classify))
    }

    fn with_classifier(image: Handle<RenderImage2d>, camera: Entity, classify: Classifier) -> Self {
        Self {
            image,
            camera,
            classify,
            mesh_query: Default::default(),
            snapshots: Default::default(),
            materials: Default::default(),
            images: Default::default(),
            prepared: None,
            draws: vec![],
            skin_model_scratch: Vec::new(),
            skin_palette: Vec::new(),
            pipeline: None,
            masked: Default::default(),
        }
    }

    /// Capture one target without retaining any ECS borrows.
    pub fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        gpu_epoch: u64,
    ) -> FrozenFeatureFrame<SelectionSnapshot3d> {
        self.snapshots.prune();
        self.materials.prune();
        self.images.prune();
        let selected = selection_camera(world, frame, self.camera);
        let (camera, viewport) = selected.map(|(m, v, _)| (m, v)).unzip();
        let mut snapshot = SelectionSnapshot3d {
            frame: frame.clone(),
            camera_entity: self.camera,
            camera,
            viewport,
            classify_material: match self.classify {
                Classifier::Entity(_) => None,
                Classifier::Material(classify) => Some(classify),
            },
            meshes: Vec::new(),
            cutouts: Vec::new(),
            joints: Vec::new(),
        };
        if let Some((_, _, layers)) = selected
            && frame.logical_target() == RenderTarget::Image(self.image)
        {
            self.extract_meshes(world, &mut snapshot, layers);
        }
        frame.freeze_feature(snapshot, gpu_epoch)
    }

    fn extract_meshes(
        &mut self,
        world: &World,
        snapshot: &mut SelectionSnapshot3d,
        layers: nara_render_data::RenderLayers,
    ) {
        let Self {
            camera,
            classify,
            mesh_query,
            snapshots,
            materials,
            images,
            skin_model_scratch,
            skin_palette,
            ..
        } = self;
        let visibility = ViewVisibility::with_layers(world, *camera, layers);
        snapshot
            .joints
            .push(nara_core::Mat4::IDENTITY.to_cols_array_2d());
        for (entity, mesh, pose, visible) in mesh_query.iter(world) {
            let pose =
                GlobalTransform::from_affine(crate::gpu::presentation_pose(world, entity, pose));
            if !pose.matrix().is_finite()
                || !visible.get()
                || !visibility.sees(
                    entity,
                    world
                        .get::<nara_render_data::RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default(),
                )
            {
                continue;
            }
            let selected = match *classify {
                Classifier::Entity(classify) => {
                    let Some(selected) = classify(world, entity) else {
                        continue;
                    };
                    selected
                }
                Classifier::Material(_) => false,
            };
            let Some(mesh) = snapshots
                .resolve(world, &mesh.0)
                .filter(|m| m.topology() == MeshTopology::TriangleList)
            else {
                continue;
            };
            let offset = snapshot.joints.len();
            if mesh.attributes().skin.is_some() {
                let matrices = if let Some(skin) = world.get::<MeshSkin3d>(entity)
                    && let Some(inverse) = pose.matrix().try_inverse()
                {
                    nara_render_data_3d::skinning::write_presentation_palette_with_scratch(
                        skin,
                        world,
                        Some(entity),
                        inverse,
                        skin_model_scratch,
                        skin_palette,
                    );
                    skin_palette.as_slice()
                } else {
                    world
                        .get::<SkinnedMesh>(entity)
                        .map(SkinnedMesh::joint_matrices)
                        .unwrap_or_default()
                };
                snapshot
                    .joints
                    .extend(matrices.iter().map(|m| m.to_cols_array_2d()));
            }
            let material = world
                .get::<StandardMaterial>(entity)
                .and_then(|base| materials.resolve(world, &base.0));
            let surface = world
                .get::<DetailLayer3d>(entity)
                .cloned()
                .unwrap_or_default();
            let transform = pose.matrix();
            let cutout = if let Some(mask) = material
                .as_deref()
                .and_then(|base| Cutout::capture(world, images, base, &surface, transform))
            {
                let mut mask = mask;
                if let Some(color) = world
                    .get::<nara_render_data::MaterialParameterOverrides>(entity)
                    .and_then(|o| o.base_color())
                {
                    mask.parameters.alpha_cutoff[0] = selection_alpha(color.a);
                }
                snapshot.cutouts.push(mask);
                snapshot.cutouts.len() as u32
            } else {
                0
            };
            snapshot.meshes.push(SelectionMesh3d {
                entity,
                mesh,
                transform,
                material,
                cutout,
                surface,
                selected,
                joint_offset: offset as u32,
                joint_count: (snapshot.joints.len() - offset) as u32,
            });
        }
    }

    pub fn prepare_frozen(&mut self, frozen: FrozenFeatureFrame<SelectionSnapshot3d>) {
        frozen.snapshot().prepare(&mut self.draws);
        self.prepared = Some(frozen);
    }
}

impl RenderPass for SelectionMask3dPass {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::RenderPassTransfer> {
        Some(|pass| {
            let pass: Box<dyn std::any::Any> = pass;
            pass.downcast::<Self>().expect("registered pass type")
        })
    }

    fn begin_frame(&mut self) {
        if let Some((_, _, pipeline)) = &mut self.pipeline {
            pipeline.groups.begin_frame();
        }
        for pipeline in self.masked.pipelines.iter_mut().flatten() {
            pipeline.groups.begin_frame();
        }
        self.masked.groups.begin_frame();
    }
    fn scratch_textures(
        &self,
        gpu: &GpuContext,
        _: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        _: wgpu::TextureFormat,
    ) -> Vec<PooledTextureDescriptor> {
        if frame.logical_target() != RenderTarget::Image(self.image) {
            return vec![];
        }
        vec![super::schedule::scratch_depth(
            extent,
            gpu.transient_saves_memory(),
        )]
    }
    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        if frame.logical_target() != RenderTarget::Image(self.image) {
            return;
        }
        let epoch = frame.gpu_epoch().map_or(0, |epoch| epoch.get());
        let frozen = self.extract(world, frame, epoch);
        self.prepare_frozen(frozen);
    }

    fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> GpuResult {
        if ctx.frame.logical_target() != RenderTarget::Image(self.image) {
            return Ok(());
        }
        let clear = wgpu::LoadOp::Clear(wgpu::Color::BLACK);
        let Some(frozen) = self.prepared.take().filter(|frozen| {
            let snapshot = frozen.snapshot();
            snapshot.camera_entity == self.camera && ctx.accepts_overlay(frozen, &snapshot.frame)
        }) else {
            drop(ctx.begin_color_pass(LABEL, clear));
            return Ok(());
        };
        let snapshot = frozen.snapshot();
        if !self.draws.iter().any(|d| d.skin[2] != 0) {
            drop(ctx.begin_color_pass(LABEL, clear));
            return Ok(());
        }
        let buffers = snapshot
            .meshes
            .iter()
            .map(|mesh| ctx.mesh_buffers(&mesh.mesh))
            .collect::<Result<Vec<_>, _>>()?;
        let draws = ctx.upload_buffer_with_allocation(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&self.draws),
        )?;
        let joints = ctx.upload_buffer_with_allocation(
            LABEL,
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&snapshot.joints),
        )?;
        let format = ctx.target.format;
        if self
            .pipeline
            .as_ref()
            .is_none_or(|(epoch, f, _)| *epoch != ctx.epoch || *f != format)
        {
            self.masked = CutoutBindings::default();
            self.pipeline = None;
        }
        let pipeline = &mut self
            .pipeline
            .get_or_insert_with(|| (ctx.epoch, format, Pipeline::new(ctx, "vs", "fs")))
            .2;
        let (opaque, group) = pipeline.bind(ctx.device, &draws, &joints);
        let textures = self.masked.prepare(ctx, &snapshot.cutouts)?;
        let masked = self.masked.pipelines.each_mut().map(|pipeline| {
            pipeline
                .as_mut()
                .filter(|_| !textures.is_empty())
                .map(|pipeline| pipeline.bind(ctx.device, &draws, &joints))
        });
        let depth = ctx.scratch_texture(0)?.target.view;
        let mut pass = begin_raster_pass(
            ctx,
            LABEL,
            &[color_attachment(ctx.target.view, clear, None)],
            Some(depth_attachment(
                depth,
                Some(wgpu::LoadOp::Clear(0.0)),
                wgpu::StoreOp::Discard,
            )),
        );
        if let Some(viewport) = snapshot.viewport {
            nara_render_core::gpu::set_viewport(&mut pass, viewport);
        }
        pass.set_pipeline(opaque);
        pass.set_bind_group(0, &group, &[]);
        let mut active_mask = None;
        let mut calls = 0;
        for band in [0, 1] {
            for (i, mesh) in buffers
                .iter()
                .enumerate()
                .filter(|(i, _)| self.draws[*i].skin[2] == band)
            {
                let Some(indices) = &mesh.indices else {
                    continue;
                };
                let slot = self.draws[i].skin[3];
                let cutout = slot.checked_sub(1).map(|slot| slot as usize);
                let kind = cutout.map(|slot| usize::from(snapshot.cutouts[slot].projected()));
                if active_mask != kind {
                    let (raw, bindings) = if let Some(k) = kind {
                        let (raw, group) = masked[k]
                            .as_ref()
                            .ok_or(WgpuRenderError::InvalidTarget("missing cutout pipeline"))?;
                        (*raw, group)
                    } else {
                        (opaque, &group)
                    };
                    pass.set_pipeline(raw);
                    pass.set_bind_group(0, bindings, &[]);
                    active_mask = kind;
                }
                if let Some(slot) = cutout {
                    pass.set_bind_group(1, &textures[slot], &[]);
                }
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_index_buffer(indices.buffer.slice(..), indices.format);
                for range in mesh_asset::index_ranges(&snapshot.meshes[i].mesh) {
                    pass.draw_indexed(range, 0, i as u32..i as u32 + 1);
                    calls += 1;
                }
            }
        }
        drop(pass);
        ctx.record_draw_calls(calls);
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.masked = CutoutBindings::default();
        self.pipeline = None;
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn selection_scratch_uses_only_private_depth_for_the_matching_target() {
    use nara_render_core::{RenderFrameBuilder, RenderFrameSourceGeneration, RenderImagePacket};
    use wgpu::TextureUsages as Usage;

    let extent = Extent2d::new(8, 8).unwrap();
    for saves in [false, true] {
        let desc = super::schedule::scratch_depth(extent, saves);
        assert_eq!(desc.format, wgpu::TextureFormat::Depth32Float);
        assert_eq!(desc.sample_count, 1);
        let mut usage = Usage::RENDER_ATTACHMENT;
        usage.set(Usage::TRANSIENT_ATTACHMENT, saves);
        assert_eq!(desc.usage, usage);
    }
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let mut world = World::new();
    let image = RenderImage2d::allocate_handle().unwrap();
    let pass = SelectionMask3dPass::new(image, world.spawn_empty().id(), |_, _| None);
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for target in [image, RenderImage2d::allocate_handle().unwrap()] {
        builder.add_image(RenderImagePacket::new(target, extent).unwrap());
    }
    for packet in builder.build().unwrap().packets() {
        let scratch = pass.scratch_textures(
            &gpu,
            &world,
            packet,
            extent,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        if packet.logical_target() == RenderTarget::Image(image) {
            assert_eq!(
                scratch,
                [super::schedule::scratch_depth(
                    extent,
                    gpu.transient_saves_memory()
                )]
            );
        } else {
            assert!(scratch.is_empty());
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn selection_fallback_requires_a_manual_overlay_and_an_active_pbr_camera() {
    use nara_render_core::{RenderFrameBuilder, RenderFrameSourceGeneration, RenderImagePacket};
    use nara_scene::components::CameraSource;
    let mut app = nara_app::App::new();
    nara_render_data::install_camera_sources(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn((Camera::pbr_3d(), GlobalTransform::IDENTITY))
        .id();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let empty = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(source, 1, &empty);
    builder.add_image(
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap(),
    );
    let frame = builder.build().unwrap();
    let selected = |world: &World| selection_camera(world, &frame.packets()[0], entity).is_some();
    assert!(selected(world));
    world.entity_mut(entity).insert(nara_ecs::Disabled);
    assert!(!selected(world));
    world
        .entity_mut(entity)
        .remove::<nara_ecs::Disabled>()
        .insert(InheritedVisibility::HIDDEN);
    assert!(!selected(world));
    world
        .entity_mut(entity)
        .insert((InheritedVisibility::VISIBLE, Camera::flat_2d()));
    assert!(!selected(world));
    world.entity_mut(entity).insert(Camera::pbr_3d());
    world.insert_resource(ExtractedViews::default());
    assert!(!selected(world));
    world.remove_resource::<ExtractedViews>();
    world.entity_mut(entity).insert(CameraSource {
        enabled: false,
        ..CameraSource::pbr_3d()
    });
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(entity).unwrap().enabled = true;
    assert!(
        !world
            .get::<nara_render_data::CameraBinding>(entity)
            .unwrap()
            .accepted_enabled()
    );
    assert!(!selected(world));
}
