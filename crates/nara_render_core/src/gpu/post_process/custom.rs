mod scene;

use std::{
    any::type_name,
    cell::{Cell, RefCell},
    collections::HashMap,
    mem::size_of,
    sync::Arc,
};

use bytemuck::NoUninit;
use nara_app::{App, PluginError, PluginId};
use nara_asset::{AssetSlotRevision, Assets, Handle, image::SamplerDescriptor};
use nara_ecs::{Component, World};

use crate::{
    ExtractedView, RenderFramePacket, RenderViewId, ViewDimension,
    gpu::{
        GpuAllocationId, GpuCallbackHub, GpuContext, GraphPass, GraphTexture,
        PooledTextureDescriptor, RenderPassContext, RenderPassRegistry, RenderPipelineCache,
        WgpuRenderError, sampler_layout_entry, texture_layout_entry,
    },
    graph::{GraphError, PassId},
    material::{MaterialDeclarationError, MaterialParameterLayout, MaterialParameters},
    shader::{PostProcessSceneInputs, PostProcessShaderAsset, ShaderAssetFailure, builtin},
};

use super::{
    PostProcessPass, PostProcessStage, PostProcessViewScope,
    pipeline::{BindingCache, bind_group, binding, buffer_layout, create_fullscreen_pipeline},
};
use scene::SceneBindings;

#[cfg(target_family = "wasm")]
use crate::gpu::work::ValidationRedraw;
#[cfg(not(target_family = "wasm"))]
use crate::{gpu::validate_custom_pipeline, shader::NativePipelineJob};

const LABEL: &str = "nara_fullscreen_material";
const PIPELINE_CAPACITY: usize = 8;
const PIPELINE_GRACE_FRAMES: u64 = 3;
const MAX_MATERIAL_PROGRAMS: usize = 256;

/// Shader source for one fullscreen material component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FullscreenShader {
    /// Validated once per resident program, from plain WGSL.
    Wgsl(&'static str),
    /// The current revision of a loaded or cooked post-process asset.
    Asset(Handle<PostProcessShaderAsset>),
}

/// A camera component that draws one fullscreen pass using typed uniform data.
///
/// Register the type once through [`FullscreenMaterialAppExt`] or
/// [`RenderPassRegistry::register_fullscreen_material`]. Insert the component on each camera
/// that should draw the effect. Binding 2 uses the WGSL uniform layout, including alignment and
/// padding. Use `()` for shaders without a parameter uniform. The shader operates on premultiplied
/// linear RGBA and receives full-raster pixel coordinates in `fs_main`.
pub trait FullscreenMaterial: Component {
    const STAGE: PostProcessStage;
    type Uniform: NoUninit;

    fn shader(&self) -> FullscreenShader;
    fn uniform(&self) -> Self::Uniform;
}

/// Registers camera material types during app setup or on a later frame.
pub trait FullscreenMaterialAppExt {
    fn register_fullscreen_material<M: FullscreenMaterial>(&mut self) -> Result<(), PluginError>;
}

impl FullscreenMaterialAppExt for App {
    fn register_fullscreen_material<M: FullscreenMaterial>(&mut self) -> Result<(), PluginError> {
        let world = self.world_mut()?;
        world.init_non_send::<RenderPassRegistry>();
        world
            .non_send_mut::<RenderPassRegistry>()
            .register_fullscreen_material::<M>()
            .map_err(|error| PluginError::SetupFailed {
                plugin: PluginId::new(type_name::<M>()),
                message: error.to_string(),
            })
    }
}

impl RenderPassRegistry {
    /// Registers a typed camera effect in this renderer's pass order.
    pub fn register_fullscreen_material<M: FullscreenMaterial>(
        &mut self,
    ) -> Result<(), GraphError> {
        self.register_post_process(
            PassId(type_name::<M>()),
            M::STAGE,
            MaterialPass::typed::<M>(),
        )
    }

    /// Returns the latest GPU or uniform validation failure for this camera effect.
    pub fn custom_post_process_error(
        &self,
        view: RenderViewId,
        effect: &CustomPostProcess,
    ) -> Option<WgpuRenderError> {
        let (_, _, _, _, pass) = self.post_processes().find(|(_, id, _, pipeline, _)| {
            pipeline.is_none() && *id == CustomPostProcess::pass_id(effect.stage)
        })?;
        let pass = (pass as &dyn std::any::Any).downcast_ref::<MaterialPass>()?;
        let key = ProgramKey {
            shader: FullscreenShader::Asset(effect.shader),
            camera: Some(view),
        };
        pass.programs.borrow().get(&key)?.last_error.clone()
    }
}

/// A camera effect backed by a hot-reloadable shader asset and optional encoded uniforms.
///
/// Bindings 0 and 1 supply scene color and a linear sampler. Binding 2 accepts parameters.
/// Bindings 3 through 6 optionally supply reverse-Z depth, view-space normals, unjittered
/// current-minus-previous viewport UV velocity, and the 128-byte `nara::post::PostProcessView`
/// uniform. Cameras without requested scene attachments skip the effect. Attach
/// `MotionVectors3d` to publish velocity. A pending or rejected shader revision retains the
/// latest validated effect while its asset generation remains resident.
#[derive(Clone, Component)]
pub struct CustomPostProcess {
    pub shader: Handle<PostProcessShaderAsset>,
    pub stage: PostProcessStage,
    pub enabled: bool,
    parameters: Option<Parameters>,
}

impl CustomPostProcess {
    /// Identifies the stock pass in a frame report.
    pub const fn pass_id(stage: PostProcessStage) -> PassId {
        PassId(match stage {
            PostProcessStage::AfterView => "nara.custom_post.after_view",
            PostProcessStage::BeforeToneMapping => "nara.custom_post.before_tone_mapping",
            PostProcessStage::AfterBloom => "nara.custom_post.after_bloom",
            PostProcessStage::AfterToneMapping => "nara.custom_post.after_tone_mapping",
        })
    }

    #[must_use]
    pub const fn new(shader: Handle<PostProcessShaderAsset>, stage: PostProcessStage) -> Self {
        Self {
            shader,
            stage,
            enabled: true,
            parameters: None,
        }
    }

    pub fn with_parameters(
        mut self,
        parameters: &impl MaterialParameters,
    ) -> Result<Self, MaterialDeclarationError> {
        self.set_parameters(parameters)?;
        Ok(self)
    }

    pub fn set_parameters<P: MaterialParameters>(
        &mut self,
        parameters: &P,
    ) -> Result<(), MaterialDeclarationError> {
        let layout = P::parameter_layout()?;
        let bytes = parameters.encode_uniform()?;
        if bytes.len() != layout.byte_size() as usize {
            return Err(MaterialDeclarationError::UniformEncoding(format!(
                "post-process parameters encode {} bytes, expected {}",
                bytes.len(),
                layout.byte_size(),
            )));
        }
        self.parameters = Some(Parameters {
            layout: Arc::new(layout),
            bytes: bytes.into(),
        });
        Ok(())
    }

    pub fn clear_parameters(&mut self) {
        self.parameters = None;
    }

    #[must_use]
    pub fn shader_asset_failure<'a>(&self, world: &'a World) -> Option<ShaderAssetFailure<'a>> {
        ShaderAssetFailure::for_handle(world, self.shader)
    }
}

#[derive(Clone)]
struct Parameters {
    layout: Arc<MaterialParameterLayout>,
    bytes: Arc<[u8]>,
}

#[derive(Clone, Default)]
struct UniformContract {
    size: usize,
    layout: Option<Arc<MaterialParameterLayout>>,
}

impl UniformContract {
    fn matches(&self, reflected: Option<&MaterialParameterLayout>) -> bool {
        reflected.map_or(self.size == 0, |layout| {
            self.size == layout.byte_size() as usize
                && self
                    .layout
                    .as_ref()
                    .is_none_or(|provided| layouts_match(layout, provided))
        })
    }
}

struct MaterialSource {
    shader: FullscreenShader,
    uniform: UniformContract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ProgramKey {
    shader: FullscreenShader,
    // Dynamic parameter layouts can change independently on each camera.
    camera: Option<RenderViewId>,
}

pub(in crate::gpu) struct MaterialPass {
    stage: PostProcessStage,
    dynamic: bool,
    source: fn(&World, &ExtractedView, PostProcessStage) -> Option<MaterialSource>,
    encode: fn(&World, &ExtractedView, &mut Vec<u8>),
    programs: RefCell<HashMap<ProgramKey, CustomState>>,
    last_inputs: Cell<PostProcessSceneInputs>,
    prepared: Option<ProgramKey>,
    bytes: Vec<u8>,
    // Only reflected, mutable parameters need a per-camera fallback during a layout edit.
    last_uniform: HashMap<ProgramKey, Vec<u8>>,
    frame: u64,
}

impl MaterialPass {
    fn new(
        stage: PostProcessStage,
        dynamic: bool,
        source: fn(&World, &ExtractedView, PostProcessStage) -> Option<MaterialSource>,
        encode: fn(&World, &ExtractedView, &mut Vec<u8>),
    ) -> Self {
        Self {
            stage,
            dynamic,
            source,
            encode,
            programs: RefCell::default(),
            last_inputs: Cell::default(),
            prepared: None,
            bytes: Vec::new(),
            last_uniform: HashMap::new(),
            frame: 0,
        }
    }

    fn typed<M: FullscreenMaterial>() -> Self {
        Self::new(
            M::STAGE,
            false,
            |world, view, _| {
                let material = world.get::<M>(view.camera_entity)?;
                Some(MaterialSource {
                    shader: material.shader(),
                    uniform: UniformContract {
                        size: size_of::<M::Uniform>(),
                        layout: None,
                    },
                })
            },
            |world, view, output| {
                if let Some(material) = world.get::<M>(view.camera_entity) {
                    output.extend_from_slice(bytemuck::bytes_of(&material.uniform()));
                }
            },
        )
    }

    pub(in crate::gpu) fn custom(stage: PostProcessStage) -> Self {
        Self::new(
            stage,
            true,
            |world, view, stage| {
                let material = world
                    .get::<CustomPostProcess>(view.camera_entity)
                    .filter(|material| material.enabled && material.stage == stage)?;
                let uniform = material.parameters.as_ref().map_or_else(
                    UniformContract::default,
                    |parameters| UniformContract {
                        size: parameters.bytes.len(),
                        layout: Some(Arc::clone(&parameters.layout)),
                    },
                );
                Some(MaterialSource {
                    shader: FullscreenShader::Asset(material.shader),
                    uniform,
                })
            },
            |world, view, output| {
                if let Some(parameters) = world
                    .get::<CustomPostProcess>(view.camera_entity)
                    .and_then(|effect| effect.parameters.as_ref())
                {
                    output.extend_from_slice(parameters.bytes.as_ref());
                }
            },
        )
    }

    fn key(&self, view: &ExtractedView, shader: FullscreenShader) -> ProgramKey {
        ProgramKey {
            shader,
            camera: self.dynamic.then_some(view.id),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn plan_material(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        gpu: &GpuContext,
        view: &ExtractedView,
        source: MaterialSource,
        state: &mut CustomState,
        format: wgpu::TextureFormat,
    ) -> Result<Option<PostProcessSceneInputs>, WgpuRenderError> {
        let device = gpu.device();
        if state
            .gpu
            .as_ref()
            .or(state.pending.as_ref())
            .is_some_and(|gpu| gpu.pipelines.check_device(device).is_err())
        {
            *state = CustomState::default();
        }
        state.last_used = self.frame;
        let shader = match source.shader {
            FullscreenShader::Wgsl(wgsl) => state
                .static_shader
                .get_or_insert_with(|| {
                    PostProcessShaderAsset::from_wgsl(wgsl).map_err(|error| error.to_string())
                })
                .as_ref()
                .map_err(|message| WgpuRenderError::Validation(message.clone()))?
                .clone(),
            FullscreenShader::Asset(handle) => {
                let Some(assets) = world.get_resource::<Assets<PostProcessShaderAsset>>() else {
                    state.clear_shader();
                    return Ok(None);
                };
                let Some(shader) = assets.get(handle) else {
                    state.clear_shader();
                    return Ok(None);
                };
                let revision = assets.slot_revision(handle);
                if state
                    .revision
                    .as_ref()
                    .is_some_and(|old| !old.same_generation(&revision))
                {
                    state.clear_shader();
                }
                state.revision = Some(revision);
                if ShaderAssetFailure::for_handle(world, handle).is_some() && state.active.is_some()
                {
                    state.clear_candidate();
                    return Ok(state.active.as_ref().map(|active| active.scene_inputs));
                }
                shader.clone()
            }
        };
        let key = (shader.content_hash(), format);
        let inputs = shader.scene_inputs();
        let result = validate_uniform(&source.uniform, &shader, device).and_then(|()| {
            if view.dimension() != ViewDimension::ThreeD
                && inputs != PostProcessSceneInputs::default()
            {
                return Ok(false);
            }
            if let Some(rejected) = &state.rejected
                && rejected.key == key
                && &rejected.device == device
            {
                return Err(rejected.error.clone());
            }
            state.admit(
                device,
                &shader,
                format,
                self.frame,
                frame.logical_target(),
                Some(gpu.callbacks()),
            )
        });
        state.last_error = result.as_ref().err().cloned();
        match result {
            Ok(_) => state.rejected = None,
            Err(error) => {
                state.clear_candidate();
                // A parameter edit can become valid without changing the shader revision.
                if source.uniform.matches(shader.parameter_layout()) {
                    state.rejected = Some(RejectedEffect {
                        key,
                        device: device.clone(),
                        error: error.clone(),
                    });
                }
                if state.active.is_none() {
                    return Err(error);
                }
            }
        }
        Ok(state
            .active
            .as_ref()
            .map(|active| active.scene_inputs)
            .filter(|inputs| {
                view.dimension() == ViewDimension::ThreeD
                    || *inputs == PostProcessSceneInputs::default()
            }))
    }
}

impl PostProcessPass for MaterialPass {
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        let mut programs = self.programs.borrow_mut();
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter_map(|view| {
                    if (self.source)(world, view, self.stage).is_some() {
                        return Some(view.id);
                    }
                    // A disabled component can be reenabled while the simulation is paused.
                    if self.dynamic
                        && let Some(effect) = world.get::<CustomPostProcess>(view.camera_entity)
                        && effect.stage == self.stage
                        && let Some(program) = programs
                            .get_mut(&self.key(view, FullscreenShader::Asset(effect.shader)))
                    {
                        program.last_used = self.frame;
                    }
                    None
                })
                .collect(),
        )
    }

    fn plan_view_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        view: Option<&ExtractedView>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.last_inputs.set(PostProcessSceneInputs::default());
        let Some(view) = view else {
            return Ok(None);
        };
        let Some(source) = (self.source)(world, view, self.stage) else {
            return Ok(None);
        };
        let key = self.key(view, source.shader);
        let mut programs = self.programs.borrow_mut();
        if programs.len() == MAX_MATERIAL_PROGRAMS && !programs.contains_key(&key) {
            // Earlier invocations in this batch still need their planned programs for recording.
            let oldest = programs
                .iter()
                .filter(|(_, program)| program.last_used < self.frame && program.active.is_none())
                .min_by_key(|(_, program)| program.last_used)
                .map(|(key, _)| *key)
                .ok_or(WgpuRenderError::Capacity("fullscreen material programs"))?;
            programs.remove(&oldest);
        }
        let inputs = self.plan_material(
            world,
            frame,
            gpu,
            view,
            source,
            programs.entry(key).or_default(),
            output.format,
        )?;
        self.last_inputs.set(inputs.unwrap_or_default());
        Ok(inputs.map(|_| Vec::new()))
    }

    fn required_view_transients(&self) -> &[&'static str] {
        scene::labels(self.last_inputs.get())
    }

    fn begin_planning(&mut self) {
        self.frame = self.frame.saturating_add(1);
        let programs = self.programs.get_mut();
        programs.retain(|_, program| {
            if let Some(gpu) = &mut program.gpu {
                gpu.pipelines.prune(self.frame, PIPELINE_GRACE_FRAMES);
                gpu.bindings
                    .retain(|ids| ids.iter().flatten().all(|id| id.is_live()));
            }
            self.frame.saturating_sub(program.last_used) <= PIPELINE_GRACE_FRAMES
        });
        self.last_uniform
            .retain(|key, _| programs.contains_key(key));
    }

    fn prepare_view(&mut self, world: &World, _: &RenderFramePacket, view: Option<&ExtractedView>) {
        self.prepared = None;
        self.bytes.clear();
        let Some(view) = view else {
            return;
        };
        let Some(source) = (self.source)(world, view, self.stage) else {
            return;
        };
        let key = self.key(view, source.shader);
        let Some(active) = self
            .programs
            .get_mut()
            .get(&key)
            .and_then(|state| state.active.as_ref())
        else {
            return;
        };
        if source.uniform.matches(active.parameter_layout.as_ref()) {
            (self.encode)(world, view, &mut self.bytes);
            if self.dynamic {
                let saved = self.last_uniform.entry(key).or_default();
                saved.clear();
                saved.extend_from_slice(&self.bytes);
            }
        } else if let Some(saved) = self.last_uniform.get(&key) {
            self.bytes.extend_from_slice(saved);
        }
        self.prepared = Some(key);
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let Some(key) = self.prepared else {
            return Ok(());
        };
        let state = self
            .programs
            .get_mut()
            .get_mut(&key)
            .expect("planned fullscreen material");
        let (Some(gpu), Some(active)) = (&mut state.gpu, &state.active) else {
            return Ok(());
        };
        let Some(scene) = scene::bindings(active.scene_inputs, context, pass)? else {
            return Ok(());
        };
        let expected_size = active
            .parameter_layout
            .as_ref()
            .map_or(0, |layout| layout.byte_size() as usize);
        if self.bytes.len() != expected_size {
            return Ok(());
        }
        let uniform = if self.bytes.is_empty() {
            None
        } else {
            Some(context.upload_buffer_with_allocation(
                LABEL,
                wgpu::BufferUsages::UNIFORM,
                &self.bytes,
            )?)
        };
        let group = gpu.bind_source(context, pass.read(0)?, scene, uniform, self.frame)?;
        let mut pass = context.begin_color_pass(LABEL, wgpu::LoadOp::Load);
        pass.set_pipeline(&active.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.programs.get_mut().clear();
        self.last_uniform.clear();
        self.prepared = None;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/post_process/custom.rs"]
mod tests;

fn validate_uniform(
    uniform: &UniformContract,
    shader: &PostProcessShaderAsset,
    device: &wgpu::Device,
) -> Result<(), WgpuRenderError> {
    let inputs = shader.scene_inputs();
    scene::validate(inputs, device)?;
    let expected = shader.parameter_layout();
    if !uniform.matches(expected) {
        return Err(WgpuRenderError::Validation(format!(
            "fullscreen material binding 2 expects {expected:?}, received {} bytes and {:?}",
            uniform.size, uniform.layout,
        )));
    }
    let limits = device.limits();
    if let Some(layout) = expected
        && (u64::from(layout.byte_size()) > limits.max_uniform_buffer_binding_size
            || limits.max_bindings_per_bind_group <= 2
            || limits.max_uniform_buffers_per_shader_stage <= u32::from(inputs.view_uniform))
    {
        return Err(WgpuRenderError::Capacity("fullscreen material uniform"));
    }
    Ok(())
}

struct ActiveEffect {
    key: PipelineKey,
    pipeline: wgpu::RenderPipeline,
    scene_inputs: PostProcessSceneInputs,
    parameter_layout: Option<MaterialParameterLayout>,
}

#[derive(Default)]
struct CustomState {
    revision: Option<AssetSlotRevision>,
    static_shader: Option<Result<PostProcessShaderAsset, String>>,
    last_used: u64,
    gpu: Option<CustomGpu>,
    pending: Option<CustomGpu>,
    active: Option<ActiveEffect>,
    rejected: Option<RejectedEffect>,
    last_error: Option<WgpuRenderError>,
}

struct RejectedEffect {
    key: PipelineKey,
    device: wgpu::Device,
    error: WgpuRenderError,
}

impl CustomState {
    fn clear_shader(&mut self) {
        self.revision = None;
        self.clear_candidate();
        self.active = None;
        self.rejected = None;
        self.last_error = None;
    }

    fn clear_candidate(&mut self) {
        self.pending = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.validation = None;
        }
    }

    fn admit(
        &mut self,
        device: &wgpu::Device,
        shader: &PostProcessShaderAsset,
        format: wgpu::TextureFormat,
        frame: u64,
        target: crate::RenderTarget,
        callbacks: Option<&GpuCallbackHub>,
    ) -> Result<bool, WgpuRenderError> {
        let size = shader
            .parameter_layout()
            .map(MaterialParameterLayout::byte_size);
        let scene_inputs = shader.scene_inputs();
        let key = (shader.content_hash(), format);
        if self.active.as_ref().is_some_and(|active| active.key == key) {
            self.clear_candidate();
            let active = self.active.as_ref().expect("matching active pipeline");
            self.gpu
                .as_mut()
                .expect("active pipeline cache")
                .reuse_pipeline(active, frame)?;
            return Ok(true);
        }
        let destination = (target, callbacks, self.active.is_some());
        let pipeline = if let Some(gpu) = self
            .gpu
            .as_mut()
            .filter(|gpu| gpu.matches(size, scene_inputs))
        {
            self.pending = None;
            gpu.plan_pipeline(device, shader, key, frame, destination)?
        } else {
            if let Some(gpu) = &mut self.gpu {
                gpu.validation = None;
            }
            if self
                .pending
                .as_ref()
                .is_none_or(|gpu| !gpu.matches(size, scene_inputs))
            {
                self.pending = Some(CustomGpu::new(device, size, scene_inputs));
            }
            let gpu = self
                .pending
                .as_mut()
                .expect("initialized pipeline candidate");
            let pipeline = gpu.plan_pipeline(device, shader, key, frame, destination)?;
            if pipeline.is_some() {
                self.gpu = self.pending.take();
            }
            pipeline
        };
        let Some(pipeline) = pipeline else {
            return Ok(false);
        };
        self.active = Some(ActiveEffect {
            key,
            pipeline,
            scene_inputs,
            parameter_layout: shader.parameter_layout().cloned(),
        });
        Ok(true)
    }
}

fn layouts_match(authored: &MaterialParameterLayout, provided: &MaterialParameterLayout) -> bool {
    authored.byte_size() == provided.byte_size()
        && authored.fields().len() == provided.fields().len()
        && authored
            .fields()
            .iter()
            .zip(provided.fields())
            .all(|(a, b)| a.name() == b.name() && a.kind() == b.kind() && a.offset() == b.offset())
}

type PipelineKey = (blake3::Hash, wgpu::TextureFormat);

struct CustomGpu {
    pipelines: RenderPipelineCache<PipelineKey>,
    validation: Option<PipelineValidation>,
    stock_vertex: Option<wgpu::ShaderModule>,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    parameter_size: Option<u32>,
    scene_inputs: PostProcessSceneInputs,
    bindings: BindingCache<[Option<GpuAllocationId>; 6], wgpu::BindGroup>,
}

impl CustomGpu {
    fn new(
        device: &wgpu::Device,
        parameter_size: Option<u32>,
        scene_inputs: PostProcessSceneInputs,
    ) -> Self {
        let mut entries = vec![texture_layout_entry(0), sampler_layout_entry(1)];
        if let Some(size) = parameter_size {
            entries.push(buffer_layout(
                2,
                wgpu::BufferBindingType::Uniform,
                wgpu::BufferSize::new(u64::from(size)),
            ));
        }
        scene::append_layout(&mut entries, scene_inputs);
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        Self {
            pipelines: RenderPipelineCache::new(device, PIPELINE_CAPACITY),
            validation: None,
            stock_vertex: None,
            layout,
            pipeline_layout,
            parameter_size,
            scene_inputs,
            bindings: BindingCache::default(),
        }
    }

    fn matches(&self, size: Option<u32>, inputs: PostProcessSceneInputs) -> bool {
        self.parameter_size == size && self.scene_inputs == inputs
    }

    fn reuse_pipeline(&mut self, active: &ActiveEffect, frame: u64) -> Result<(), WgpuRenderError> {
        // The active effect still owns its pipeline after the cache prunes an idle entry.
        self.admit_pipeline(active.key, frame, active.pipeline.clone())
            .map(drop)
    }

    fn admit_pipeline(
        &mut self,
        key: PipelineKey,
        frame: u64,
        pipeline: wgpu::RenderPipeline,
    ) -> Result<Option<wgpu::RenderPipeline>, WgpuRenderError> {
        self.pipelines
            .get_or_try_create(key, frame, |_| Ok((pipeline, ())))
            .map(|(pipeline, ())| Some(pipeline))
    }

    #[cfg(not(target_family = "wasm"))]
    fn plan_pipeline(
        &mut self,
        device: &wgpu::Device,
        shader: &PostProcessShaderAsset,
        key: PipelineKey,
        frame: u64,
        (_, callbacks, replacement): (crate::RenderTarget, Option<&GpuCallbackHub>, bool),
    ) -> Result<Option<wgpu::RenderPipeline>, WgpuRenderError> {
        use std::task::Poll;

        if let Some((pipeline, ())) = self.pipelines.resident(&key, frame) {
            self.validation = None;
            return Ok(Some(pipeline));
        }
        if !replacement {
            let (pipeline, ()) = self.pipelines.get_or_try_create(key, frame, |device| {
                validate_custom_pipeline(device, || {
                    let pipeline = create_pipeline(
                        device,
                        shader,
                        &self.pipeline_layout,
                        &mut self.stock_vertex,
                        key.1,
                    );
                    (pipeline, ())
                })
            })?;
            return Ok(Some(pipeline));
        }
        let redraw = callbacks.and_then(GpuCallbackHub::redraw_waker);
        let mut validation = if let Some(validation) = self
            .validation
            .take()
            .filter(|validation| validation.key == key)
        {
            validation
        } else {
            let device = device.clone();
            let shader = shader.clone();
            let layout = self.pipeline_layout.clone();
            let mut stock_vertex = self.stock_vertex.clone();
            let job = NativePipelineJob::start(move || {
                let pipeline = validate_custom_pipeline(&device, || {
                    create_pipeline(&device, &shader, &layout, &mut stock_vertex, key.1)
                })?;
                Ok((pipeline, stock_vertex))
            });
            match job {
                Ok(job) => {
                    job.set_waker(redraw.as_ref());
                    self.validation = Some(PipelineValidation {
                        key,
                        job,
                        last_poll: frame,
                    });
                    return Ok(None);
                }
                Err(WgpuRenderError::TargetsBusy) => {
                    if let Some(redraw) = redraw {
                        redraw.wake();
                    }
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        };
        if validation.last_poll == frame {
            self.validation = Some(validation);
            return Ok(None);
        }
        validation.last_poll = frame;
        match validation.job.poll(redraw.as_ref()) {
            Poll::Pending => {
                self.validation = Some(validation);
                Ok(None)
            }
            Poll::Ready(result) => {
                let (pipeline, stock_vertex) = result?;
                self.stock_vertex = stock_vertex;
                self.admit_pipeline(key, frame, pipeline)
            }
        }
    }

    #[cfg(target_family = "wasm")]
    fn plan_pipeline(
        &mut self,
        device: &wgpu::Device,
        shader: &PostProcessShaderAsset,
        key: PipelineKey,
        frame: u64,
        (target, callbacks, _): (crate::RenderTarget, Option<&GpuCallbackHub>, bool),
    ) -> Result<Option<wgpu::RenderPipeline>, WgpuRenderError> {
        use std::task::{Context, Poll, Waker};

        if let Some((pipeline, ())) = self.pipelines.resident(&key, frame) {
            self.validation = None;
            return Ok(Some(pipeline));
        }
        let mut validation = self
            .validation
            .take()
            .filter(|validation| validation.key == key)
            .unwrap_or_else(|| {
                let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
                let pipeline = create_pipeline(
                    device,
                    shader,
                    &self.pipeline_layout,
                    &mut self.stock_vertex,
                    key.1,
                );
                PipelineValidation {
                    key,
                    pipeline,
                    error: Box::pin(scope.pop()),
                    redraw: ValidationRedraw::default(),
                    waker: None,
                    last_poll: None,
                }
            });
        validation.redraw.insert(target);
        if let Some(callbacks) = callbacks {
            validation
                .waker
                .get_or_insert_with(|| validation.redraw.waker(callbacks));
        }
        if validation.last_poll == Some(frame) {
            self.validation = Some(validation);
            return Ok(None);
        }
        validation.last_poll = Some(frame);
        // Every destination using this candidate can retry when the browser settles the scope.
        // A direct call to plan with only a wgpu::Device can still poll the result manually.
        let waker = validation.waker.as_ref().unwrap_or_else(|| Waker::noop());
        match validation
            .error
            .as_mut()
            .poll(&mut Context::from_waker(waker))
        {
            Poll::Pending => {
                self.validation = Some(validation);
                Ok(None)
            }
            Poll::Ready(Some(error)) => Err(WgpuRenderError::Validation(error.to_string())),
            Poll::Ready(None) => self.admit_pipeline(key, frame, validation.pipeline),
        }
    }

    fn bind_source(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: GraphTexture<'_>,
        scene: SceneBindings,
        uniform: Option<(wgpu::Buffer, GpuAllocationId)>,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let source_id = source.allocation_id.ok_or(WgpuRenderError::InvalidTarget(
            "fullscreen material source is not pooled",
        ))?;
        let [depth, normal, velocity, view_uniform] = scene.allocations();
        let key = [
            Some(source_id),
            depth,
            normal,
            velocity,
            view_uniform,
            uniform.as_ref().map(|(_, id)| *id),
        ];
        Ok(self
            .bindings
            .get_or_create(&key, frame, || {
                let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
                let mut entries = vec![
                    binding(0, wgpu::BindingResource::TextureView(source.target.view)),
                    binding(1, wgpu::BindingResource::Sampler(&sampler)),
                ];
                if let Some((buffer, _)) = &uniform {
                    entries.push(binding(
                        2,
                        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer,
                            offset: 0,
                            size: self
                                .parameter_size
                                .map(u64::from)
                                .and_then(wgpu::BufferSize::new),
                        }),
                    ));
                }
                scene.append_entries(&mut entries);
                context.record_post_process_bind_group_creation();
                bind_group(context.device, LABEL, &self.layout, &entries)
            })
            .clone())
    }
}

#[cfg(target_family = "wasm")]
struct PipelineValidation {
    key: PipelineKey,
    pipeline: wgpu::RenderPipeline,
    error: std::pin::Pin<Box<dyn std::future::Future<Output = Option<wgpu::Error>>>>,
    redraw: ValidationRedraw,
    waker: Option<std::task::Waker>,
    last_poll: Option<u64>,
}

#[cfg(not(target_family = "wasm"))]
struct PipelineValidation {
    key: PipelineKey,
    job: NativePipelineJob<(wgpu::RenderPipeline, Option<wgpu::ShaderModule>)>,
    last_poll: u64,
}

fn create_pipeline(
    device: &wgpu::Device,
    shader: &PostProcessShaderAsset,
    layout: &wgpu::PipelineLayout,
    stock_vertex: &mut Option<wgpu::ShaderModule>,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(LABEL),
        source: wgpu::ShaderSource::Wgsl(shader.wgsl().into()),
    });
    let vertex = if shader.has_custom_vertex() {
        &fragment
    } else {
        stock_vertex.get_or_insert_with(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_post_fullscreen_vertex"),
                source: wgpu::ShaderSource::Wgsl(builtin::POST_PROCESS.into()),
            })
        })
    };
    create_fullscreen_pipeline(
        device,
        LABEL,
        Some(layout),
        (vertex, "vs_main"),
        (&fragment, "fs_main"),
        format.into(),
    )
}
