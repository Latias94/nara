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
use nara_ecs::{Component, Entity, World};

use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderTarget, RenderViewId, ViewDimension,
    gpu::{
        BindGroupKind, GpuAllocationId, GpuCallbackHub, GpuContext, GraphPass, GraphTexture,
        PooledTextureDescriptor, PostProcessInvocation, PostProcessPass,
        PostProcessShaderDiagnostic, PostProcessStage, PostProcessViewScope, RenderPassContext,
        RenderPassRegistry, ResidencyBindGroupCache, WgpuRenderError, bind_group_with_kind,
        binding,
        post_process::{MOTION_VECTORS_DEMAND, buffer_layout, create_fullscreen_pipeline},
        sampler_layout_entry, texture_layout_entry,
    },
    graph::PassId,
    material::{MaterialDeclarationError, MaterialParameterLayout, MaterialParameters},
    shader::{
        PipelineValidation, PostProcessSceneInputs, PostProcessSceneTexture,
        PostProcessShaderAsset, ShaderAssetFailure, builtin,
    },
};

use scene::SceneBindings;

#[cfg(target_family = "wasm")]
use nara_render_core::gpu::ValidationRedraw;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;

const LABEL: &str = "nara_fullscreen_material";
const PIPELINE_GRACE_FRAMES: u64 = 3;
const MAX_MATERIAL_PROGRAMS: usize = 256;

/// Shader source for one fullscreen material component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FullscreenShader {
    /// Plain WGSL validated when the material type is registered.
    #[cfg(feature = "shader-reflect")]
    Wgsl(&'static str),
    /// Use the current revision of the asset returned by [`FullscreenMaterial::shader_asset`].
    Asset,
}

/// A camera component that draws one fullscreen pass using typed uniform data.
///
/// Register the type once through [`FullscreenMaterialAppExt`] or
/// [`PostProcessRegistryExt::register_fullscreen_material`]. Insert the component on each camera
/// that should draw the effect. Binding 2 uses the WGSL uniform layout, including alignment and
/// padding. Use `()` for shaders without a parameter uniform. The shader operates on premultiplied
/// linear RGBA and receives full-raster pixel coordinates in `fs_main`.
pub trait FullscreenMaterial: Component {
    const STAGE: PostProcessStage;
    const SHADER: FullscreenShader;
    type Uniform: NoUninit;

    /// Supplies the instance's shader when [`Self::SHADER`] is [`FullscreenShader::Asset`].
    fn shader_asset(&self) -> Option<Handle<PostProcessShaderAsset>> {
        None
    }

    fn uniform(&self) -> Self::Uniform;
    /// Explicit binding 2 ABI. Raw uniform types pin the first admitted reflection.
    fn parameter_layout() -> Option<MaterialParameterLayout> {
        None
    }
    fn enabled(&self) -> bool {
        true
    }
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

/// Registers and inspects fullscreen materials on a [`RenderPassRegistry`].
pub trait PostProcessRegistryExt {
    /// Registers a typed camera effect in this renderer's pass order.
    fn register_fullscreen_material<M: FullscreenMaterial>(
        &mut self,
    ) -> Result<(), WgpuRenderError>;

    /// Returns the latest GPU or uniform validation failure for this camera effect.
    fn custom_post_process_error(
        &self,
        view: RenderViewId,
        effect: &CustomPostProcess,
    ) -> Option<WgpuRenderError>;
}

impl PostProcessRegistryExt for RenderPassRegistry {
    fn register_fullscreen_material<M: FullscreenMaterial>(
        &mut self,
    ) -> Result<(), WgpuRenderError> {
        let pass = MaterialPass::typed::<M>()?;
        Ok(self.register_post_process(PassId(type_name::<M>()), M::STAGE, pass)?)
    }

    fn custom_post_process_error(
        &self,
        view: RenderViewId,
        effect: &CustomPostProcess,
    ) -> Option<WgpuRenderError> {
        let (_, _, _, _, pass) = self.post_processes().find(|(_, id, _, pipeline, _)| {
            pipeline.is_none() && *id == CustomPostProcess::pass_id(effect.stage)
        })?;
        let pass = (pass as &dyn std::any::Any).downcast_ref::<MaterialPass>()?;
        pass.errors
            .borrow()
            .iter()
            .find(|error| error.view == view && error.shader == Some(effect.shader))
            .map(|error| error.error.clone())
    }
}

/// A camera effect backed by a hot-reloadable shader asset and optional encoded uniforms.
///
/// Bindings 0 and 1 supply scene color and a linear sampler. Binding 2 accepts parameters.
/// Bindings 3 through 6 optionally supply reverse-Z depth, view-space normals, unjittered
/// current-minus-previous viewport UV velocity, and the 128-byte `nara::post::PostProcessView`
/// uniform. Binding 6 works on 2D and 3D cameras. Bindings 3 through 5 require 3D;
/// declaring binding 5 requests motion vectors. A pending or rejected shader revision retains the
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
            PostProcessStage::BeforeTransparent => "nara.custom_post.before_transparent",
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

/// Ordered asset-backed effects on one camera. Stages run in graph order, and entries
/// within a stage run in vector order, after a standalone [`CustomPostProcess`] if present.
#[derive(Clone, Default, Component)]
pub struct CustomPostProcessStack(pub Vec<CustomPostProcess>);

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

    fn validate(&self, shader: &PostProcessShaderAsset) -> Result<(), WgpuRenderError> {
        let expected = shader.parameter_layout();
        if !self.matches(expected) {
            return Err(WgpuRenderError::Validation(format!(
                "fullscreen material binding 2 expects {expected:?}, received {} bytes and {:?}",
                self.size, self.layout,
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ShaderSource {
    #[cfg(feature = "shader-reflect")]
    Wgsl,
    Asset(Handle<PostProcessShaderAsset>),
}

impl ShaderSource {
    fn asset(self) -> Option<Handle<PostProcessShaderAsset>> {
        match self {
            #[cfg(feature = "shader-reflect")]
            Self::Wgsl => None,
            Self::Asset(handle) => Some(handle),
        }
    }
}

struct MaterialSource {
    shader: ShaderSource,
    uniform: UniformContract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ProgramKey {
    shader: ShaderSource,
    // Dynamic parameter layouts can change independently on each camera.
    camera: Option<RenderViewId>,
    invocation: usize,
}

enum MaterialKind {
    Typed {
        #[cfg(feature = "shader-reflect")]
        shader: Option<PostProcessShaderAsset>,
        source: fn(&World, Entity, bool) -> Option<ShaderSource>,
        uniform_size: usize,
        layout: RefCell<Option<Arc<MaterialParameterLayout>>>,
        encode: fn(&World, Entity, &mut Vec<u8>),
    },
    Custom,
}

/// Executes typed [`FullscreenMaterial`] or asset-backed [`CustomPostProcess`] shaders.
pub struct MaterialPass {
    id: PassId,
    stage: PostProcessStage,
    kind: MaterialKind,
    programs: RefCell<HashMap<ProgramKey, CustomState>>,
    compiled: RefCell<HashMap<PipelineKey, CachedProgram>>,
    errors: RefCell<Vec<PostProcessShaderDiagnostic>>,
    last_inputs: Cell<PostProcessSceneInputs>,
    // Planning can freeze multiple cameras and multiple entries of the same stack.
    prepared: HashMap<(RenderTarget, RenderViewId, usize), (ProgramKey, Vec<u8>)>,
    bytes: Vec<u8>,
    // Only reflected, mutable parameters need a per-invocation fallback during a layout edit.
    last_uniform: HashMap<ProgramKey, Vec<u8>>,
    frame: u64,
    access: Cell<u64>,
}

fn custom_effects(world: &World, camera: Entity) -> impl Iterator<Item = &CustomPostProcess> {
    world.get::<CustomPostProcess>(camera).into_iter().chain(
        world
            .get::<CustomPostProcessStack>(camera)
            .into_iter()
            .flat_map(|stack| &stack.0),
    )
}

impl MaterialPass {
    fn new(id: PassId, stage: PostProcessStage, kind: MaterialKind) -> Self {
        Self {
            id,
            stage,
            kind,
            programs: RefCell::default(),
            compiled: RefCell::default(),
            errors: RefCell::default(),
            last_inputs: Cell::default(),
            prepared: HashMap::new(),
            bytes: Vec::new(),
            last_uniform: HashMap::new(),
            frame: 0,
            access: Cell::new(0),
        }
    }

    fn typed<M: FullscreenMaterial>() -> Result<Self, WgpuRenderError> {
        let size = size_of::<M::Uniform>();
        let layout = M::parameter_layout().map(Arc::new);
        #[cfg(feature = "shader-reflect")]
        let shader = match M::SHADER {
            FullscreenShader::Wgsl(wgsl) => {
                let shader = PostProcessShaderAsset::from_wgsl(wgsl)
                    .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
                UniformContract {
                    size,
                    layout: layout.clone(),
                }
                .validate(&shader)?;
                Some(shader)
            }
            FullscreenShader::Asset => None,
        };
        Ok(Self::new(
            PassId(type_name::<M>()),
            M::STAGE,
            MaterialKind::Typed {
                #[cfg(feature = "shader-reflect")]
                shader,
                source: |world, camera, include_disabled| {
                    let material = world
                        .get::<M>(camera)
                        .filter(|material| include_disabled || material.enabled())?;
                    match M::SHADER {
                        #[cfg(feature = "shader-reflect")]
                        FullscreenShader::Wgsl(_) => Some(ShaderSource::Wgsl),
                        FullscreenShader::Asset => material.shader_asset().map(ShaderSource::Asset),
                    }
                },
                uniform_size: size,
                layout: RefCell::new(layout),
                encode: |world, camera, output| {
                    if let Some(material) = world.get::<M>(camera) {
                        output.extend_from_slice(bytemuck::bytes_of(&material.uniform()));
                    }
                },
            },
        ))
    }

    /// Creates the stock pass executing [`CustomPostProcess`] entries at `stage`.
    #[must_use]
    pub fn custom(stage: PostProcessStage) -> Self {
        Self::new(
            CustomPostProcess::pass_id(stage),
            stage,
            MaterialKind::Custom,
        )
    }

    fn source(&self, world: &World, camera: Entity, invocation: usize) -> Option<MaterialSource> {
        match &self.kind {
            MaterialKind::Typed {
                source,
                uniform_size,
                layout,
                ..
            } => Some(MaterialSource {
                shader: source(world, camera, false)?,
                uniform: UniformContract {
                    size: *uniform_size,
                    layout: layout.borrow().clone(),
                },
            }),
            MaterialKind::Custom => {
                let effect = custom_effects(world, camera)
                    .nth(invocation)
                    .filter(|effect| effect.enabled && effect.stage == self.stage)?;
                Some(MaterialSource {
                    shader: ShaderSource::Asset(effect.shader),
                    uniform: effect.parameters.as_ref().map_or_else(
                        UniformContract::default,
                        |parameters| UniformContract {
                            size: parameters.bytes.len(),
                            layout: Some(Arc::clone(&parameters.layout)),
                        },
                    ),
                })
            }
        }
    }

    fn key(&self, view: &ExtractedView, shader: ShaderSource, invocation: usize) -> ProgramKey {
        ProgramKey {
            shader,
            camera: Some(view.id),
            invocation,
        }
    }

    fn plan_material(
        &self,
        world: &World,
        target: RenderTarget,
        gpu: &GpuContext,
        view: (&ExtractedView, wgpu::TextureFormat),
        source: MaterialSource,
        state: &mut CustomState,
    ) -> Result<Option<PostProcessSceneInputs>, WgpuRenderError> {
        let device = gpu.device();
        let (view, format) = view;
        let mut compiled = self.compiled.borrow_mut();
        if state.active.as_ref().is_some_and(|a| {
            a.key.1 != format
                || !compatible(view.dimension(), a.scene_inputs)
                || !a.program.reusable_on(device)
        }) {
            state.clear_shader();
        }
        state.last_used = self.frame;
        self.access.set(self.access.get().saturating_add(1));
        state.access = self.access.get();
        let shader = match source.shader {
            #[cfg(feature = "shader-reflect")]
            ShaderSource::Wgsl => {
                let MaterialKind::Typed {
                    shader: Some(shader),
                    ..
                } = &self.kind
                else {
                    return Err(WgpuRenderError::Validation(
                        "missing registered fullscreen shader".into(),
                    ));
                };
                shader.clone()
            }
            ShaderSource::Asset(handle) => {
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
                if let Some(failure) = ShaderAssetFailure::for_handle(world, handle)
                    && state.active.is_some()
                {
                    state.last_error = Some(WgpuRenderError::Validation(failure.message.into()));
                    if let Some(active) = &state.active
                        && let Some(p) = compiled.get_mut(&active.key)
                    {
                        p.last_used = self.frame;
                        p.access = state.access;
                    }
                    return Ok(state.active.as_ref().map(|active| active.scene_inputs));
                }
                shader.clone()
            }
        };
        let key = (shader.content_hash(), format);
        let inputs = shader.scene_inputs();
        let result = (|| {
            if !compatible(view.dimension(), inputs) {
                return Err(WgpuRenderError::InvalidTarget(
                    "2D post-process cannot bind 3D scene textures (depth, normals, velocity)",
                ));
            }
            validate_uniform(&source.uniform, &shader, device)?;
            if let Some(rejected) = &state.rejected
                && rejected.key == key
                && &rejected.device == device
            {
                return Err(rejected.error.clone());
            }
            let published = state
                .active
                .as_ref()
                .filter(|a| a.key == key)
                .map(|a| &a.program)
                .or_else(|| compiled.get(&key).map(|entry| &entry.program))
                .filter(|program| program.reusable_on(device))
                .cloned();
            // A pending validation belongs to its invocation. A failed or pending
            // edit cannot evict a published program, even at full capacity.
            let program = if let Some(program) = published {
                state.candidate = None;
                program
            } else {
                let mut candidate = match state.candidate.take() {
                    Some((k, pending)) if k == key && &pending.device == device => pending,
                    _ => CustomGpu::new(gpu, &shader, format)?,
                };
                if !candidate.plan_pipeline(
                    device,
                    gpu.pipeline_cache(),
                    &shader,
                    key,
                    self.frame,
                    (target, Some(gpu.callbacks()), state.active.is_some()),
                )? {
                    state.candidate = Some((key, candidate));
                    return Ok(());
                }
                Arc::new(CompiledProgram {
                    device: device.clone(),
                    gpu: std::sync::Mutex::new(candidate),
                })
            };
            if compiled.len() >= MAX_MATERIAL_PROGRAMS
                && !compiled.contains_key(&key)
                && let Some(oldest) = compiled
                    .iter()
                    .min_by_key(|(_, p)| p.access)
                    .map(|(k, _)| *k)
            {
                compiled.remove(&oldest);
            }
            compiled.insert(
                key,
                CachedProgram {
                    last_used: self.frame,
                    access: state.access,
                    program: program.clone(),
                },
            );
            if let MaterialKind::Typed { layout, .. } = &self.kind
                && let Some(reflected) = shader.parameter_layout()
            {
                layout
                    .borrow_mut()
                    .get_or_insert_with(|| Arc::new(reflected.clone()));
            }
            state.active = Some(ActiveEffect {
                program,
                key,
                scene_inputs: inputs,
                parameter_layout: shader.parameter_layout().cloned(),
            });
            Ok(())
        })();
        state.last_error = result.as_ref().err().cloned();
        match result {
            Ok(_) => state.rejected = None,
            Err(error) => {
                // A parameter edit can become valid without changing the shader revision.
                if compatible(view.dimension(), inputs)
                    && source.uniform.matches(shader.parameter_layout())
                    && matches!(error, WgpuRenderError::Validation(_))
                {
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
        if let Some(active) = &state.active
            && let Some(program) = compiled.get_mut(&active.key)
        {
            program.last_used = self.frame;
            program.access = state.access;
        }
        Ok(state.active.as_ref().map(|a| a.scene_inputs))
    }
}

impl PostProcessPass for MaterialPass {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
        Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter_map(|view| {
                    let mut programs = self.programs.borrow_mut();
                    let mut touch = |shader, invocation| {
                        if let Some(state) = programs.get_mut(&self.key(view, shader, invocation)) {
                            state.last_used = self.frame;
                        }
                    };
                    let active = match self.kind {
                        MaterialKind::Typed { source, .. } => {
                            if let Some(shader) = source(world, view.camera_entity, true) {
                                touch(shader, 0);
                            }
                            source(world, view.camera_entity, false).is_some()
                        }
                        MaterialKind::Custom => {
                            let mut active = false;
                            for (index, e) in custom_effects(world, view.camera_entity).enumerate()
                            {
                                if e.stage == self.stage {
                                    touch(ShaderSource::Asset(e.shader), index);
                                    active |= e.enabled;
                                }
                            }
                            active
                        }
                    };
                    active.then_some(view.id)
                })
                .collect(),
        )
    }

    fn invocation_count(&self, world: &World, view: Option<&ExtractedView>) -> usize {
        view.map_or(0, |view| match self.kind {
            MaterialKind::Typed { .. } => 1,
            MaterialKind::Custom => custom_effects(world, view.camera_entity).count(),
        })
    }

    fn plan_view_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.last_inputs.set(PostProcessSceneInputs::default());
        let Some(view) = invocation.view else {
            return Ok(None);
        };
        let Some(source) = self.source(world, view.camera_entity, invocation.index) else {
            return Ok(None);
        };
        let key = self.key(view, source.shader, invocation.index);
        let mut programs = self.programs.borrow_mut();
        if programs.len() == MAX_MATERIAL_PROGRAMS && !programs.contains_key(&key) {
            // Earlier invocations in this batch still need their planned programs for recording.
            let oldest = programs
                .iter()
                .filter(|(_, program)| program.last_used < self.frame)
                .min_by_key(|(_, program)| (program.last_used, program.access))
                .map(|(key, _)| *key)
                .ok_or(WgpuRenderError::Capacity("fullscreen material programs"))?;
            programs.remove(&oldest);
        }
        let program = programs.entry(key).or_default();
        let result = self.plan_material(
            world,
            frame.logical_target(),
            gpu,
            (view, output.format),
            source,
            program,
        );
        let target = frame.logical_target();
        let mut errors = self.errors.borrow_mut();
        errors.retain(|error| {
            (error.target, error.view, error.invocation) != (target, view.id, invocation.index)
        });
        if let Some(error) = result.as_ref().err().or(program.last_error.as_ref()) {
            errors.push(PostProcessShaderDiagnostic {
                target,
                view: view.id,
                camera: view.camera_entity,
                pass: self.id,
                stage: self.stage,
                invocation: invocation.index,
                shader: key.shader.asset(),
                error: error.clone(),
            });
        }
        let inputs = result?;
        self.last_inputs.set(inputs.unwrap_or_default());
        Ok(inputs.map(|_| Vec::new()))
    }

    fn required_view_transients(&self) -> &[&'static str] {
        scene::labels(self.last_inputs.get())
    }

    fn view_demands(&self) -> &'static [&'static str] {
        if self.last_inputs.get().textures[PostProcessSceneTexture::Velocity as usize] {
            &[MOTION_VECTORS_DEMAND]
        } else {
            &[]
        }
    }

    fn begin_planning(&mut self) {
        self.prepared.clear();
        self.errors.get_mut().clear();
        self.frame = self.frame.saturating_add(1);
        let programs = self.programs.get_mut();
        self.compiled.get_mut().retain(|_, p| {
            self.frame.saturating_sub(p.last_used) <= PIPELINE_GRACE_FRAMES
                && !p.program.gpu.is_poisoned()
        });
        programs.retain(|_, p| {
            self.frame.saturating_sub(p.last_used) <= PIPELINE_GRACE_FRAMES
                && p.active
                    .as_ref()
                    .is_none_or(|a| !a.program.gpu.is_poisoned())
        });
        self.last_uniform
            .retain(|key, _| programs.contains_key(key));
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        self.bytes.clear();
        let Some(view) = invocation.view else {
            return;
        };
        let camera = view.camera_entity;
        let Some(source) = self.source(world, camera, invocation.index) else {
            return;
        };
        let key = self.key(view, source.shader, invocation.index);
        let Some(active) = self
            .programs
            .get_mut()
            .get(&key)
            .and_then(|state| state.active.as_ref())
        else {
            return;
        };
        if source.uniform.matches(active.parameter_layout.as_ref()) {
            match self.kind {
                MaterialKind::Typed { encode, .. } => encode(world, camera, &mut self.bytes),
                MaterialKind::Custom => {
                    if let Some(parameters) = custom_effects(world, camera)
                        .nth(invocation.index)
                        .and_then(|effect| effect.parameters.as_ref())
                    {
                        self.bytes.extend_from_slice(&parameters.bytes);
                    }
                    let saved = self.last_uniform.entry(key).or_default();
                    saved.clear();
                    saved.extend_from_slice(&self.bytes);
                }
            }
        } else if let Some(saved) = self.last_uniform.get(&key) {
            self.bytes.extend_from_slice(saved);
        }
        self.prepared.insert(
            (frame.logical_target(), view.id, invocation.index),
            (key, std::mem::take(&mut self.bytes)),
        );
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record_invocation(context, pass, 0)
    }
    fn record_invocation(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
        invocation: usize,
    ) -> Result<(), WgpuRenderError> {
        let Some(view) = context.active_view_id() else {
            return Ok(());
        };
        let Some((key, bytes)) =
            self.prepared
                .remove(&(context.frame.logical_target(), view, invocation))
        else {
            return Ok(());
        };
        self.bytes = bytes;
        let state = self
            .programs
            .get_mut()
            .get_mut(&key)
            .ok_or(WgpuRenderError::InvalidTarget(
                "unplanned fullscreen invocation",
            ))?;
        let Some(active) = &state.active else {
            return Ok(());
        };
        let scene = scene::bindings(active.scene_inputs, context, pass)?;
        let expected_size = active
            .parameter_layout
            .as_ref()
            .map_or(0, |layout| layout.byte_size() as usize);
        if self.bytes.len() != expected_size {
            return Err(WgpuRenderError::InvalidTarget(
                "fullscreen parameter size mismatch",
            ));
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
        let mut gpu = active
            .program
            .gpu
            .lock()
            .map_err(|_| WgpuRenderError::InvalidTarget("fullscreen program lock poisoned"))?;
        if gpu.bindings_frame != self.frame {
            gpu.bindings.begin_frame();
            gpu.bindings_frame = self.frame;
        }
        let group = gpu.bind_source(context, pass.read(0)?, scene, uniform)?;
        let pipeline = gpu.pipeline.clone().ok_or(WgpuRenderError::InvalidTarget(
            "unavailable fullscreen pipeline",
        ))?;
        drop(gpu);
        let mut pass = context.begin_color_pass(LABEL, wgpu::LoadOp::Load);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn collect_diagnostics(&self, errors: &mut Vec<PostProcessShaderDiagnostic>) {
        errors.extend(self.errors.borrow().iter().cloned());
    }

    fn clear_caches(&mut self) {
        self.compiled.get_mut().clear();
        self.programs.get_mut().clear();
        self.errors.get_mut().clear();
        self.last_uniform.clear();
        self.prepared.clear();
    }
}

#[cfg(test)]
#[path = "../tests/unit/custom.rs"]
mod tests;

fn validate_uniform(
    uniform: &UniformContract,
    shader: &PostProcessShaderAsset,
    device: &wgpu::Device,
) -> Result<(), WgpuRenderError> {
    let inputs = shader.scene_inputs();
    scene::validate(inputs, device)?;
    let expected = shader.parameter_layout();
    uniform.validate(shader)?;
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
    program: Arc<CompiledProgram>,
    key: PipelineKey,
    scene_inputs: PostProcessSceneInputs,
    parameter_layout: Option<MaterialParameterLayout>,
}

#[derive(Default)]
struct CustomState {
    candidate: Option<(PipelineKey, CustomGpu)>,
    access: u64,
    revision: Option<AssetSlotRevision>,
    last_used: u64,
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
        self.candidate = None;
        self.revision = None;
        self.active = None;
        self.rejected = None;
        self.last_error = None;
    }
}
fn compatible(dimension: ViewDimension, inputs: PostProcessSceneInputs) -> bool {
    dimension == ViewDimension::ThreeD || !inputs.textures.into_iter().any(|used| used)
}
struct CachedProgram {
    last_used: u64,
    access: u64,
    program: Arc<CompiledProgram>,
}
struct CompiledProgram {
    device: wgpu::Device,
    gpu: std::sync::Mutex<CustomGpu>,
}

impl CompiledProgram {
    fn reusable_on(&self, device: &wgpu::Device) -> bool {
        &self.device == device && !self.gpu.is_poisoned()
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
    device: wgpu::Device,
    pipeline: Option<wgpu::RenderPipeline>,
    validation: Option<Candidate>,
    stock_vertex: Option<wgpu::ShaderModule>,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    parameter_size: Option<u32>,
    bindings_frame: u64,
    bindings: ResidencyBindGroupCache<[Option<GpuAllocationId>; 6]>,
}

impl CustomGpu {
    fn new(
        gpu: &GpuContext,
        shader: &PostProcessShaderAsset,
        format: wgpu::TextureFormat,
    ) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let parameter_size = shader
            .parameter_layout()
            .map(MaterialParameterLayout::byte_size);
        let mut entries = vec![texture_layout_entry(0), sampler_layout_entry(1)];
        if let Some(size) = parameter_size {
            entries.push(buffer_layout(
                2,
                wgpu::BufferBindingType::Uniform,
                wgpu::BufferSize::new(u64::from(size)),
            ));
        }
        scene::append_layout(&mut entries, shader.scene_inputs());
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[format],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        }
        .admit_wgsl(gpu, LABEL, &[&entries], shader.wgsl())?;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        Ok(Self {
            device: device.clone(),
            pipeline: None,
            validation: None,
            stock_vertex: None,
            layout,
            pipeline_layout,
            parameter_size,
            bindings_frame: 0,
            bindings: Default::default(),
        })
    }

    fn plan_pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &PostProcessShaderAsset,
        key: PipelineKey,
        frame: u64,
        (_target, callbacks, _replacement): (RenderTarget, Option<&GpuCallbackHub>, bool),
    ) -> Result<bool, WgpuRenderError> {
        use std::task::Poll;

        if self.pipeline.is_some() {
            return Ok(true);
        }
        #[cfg(not(target_family = "wasm"))]
        let redraw = callbacks.and_then(GpuCallbackHub::redraw_waker);
        if self.validation.is_none() {
            #[cfg(not(target_family = "wasm"))]
            let state = if _replacement {
                let mut stock = self.stock_vertex.clone();
                let device = device.clone();
                let pipeline_cache = cache.cloned();
                let shader = shader.clone();
                let layout = self.pipeline_layout.clone();
                let Some(state) = PipelineValidation::queue(frame, redraw.as_ref(), move || {
                    let pipeline = validate_custom_pipeline(&device, || {
                        create_pipeline(
                            &device,
                            pipeline_cache.as_ref(),
                            &shader,
                            &layout,
                            &mut stock,
                            key.1,
                        )
                    })?;
                    Ok((pipeline, stock))
                }) else {
                    return Ok(false);
                };
                Some(state)
            } else {
                None
            };
            #[cfg(target_family = "wasm")]
            let state = None;
            let mut stock = self.stock_vertex.clone();
            let state = state.unwrap_or_else(|| {
                PipelineValidation::start(device, || {
                    Ok((
                        create_pipeline(
                            device,
                            cache,
                            shader,
                            &self.pipeline_layout,
                            &mut stock,
                            key.1,
                        ),
                        stock,
                    ))
                })
            });
            self.validation = Some(Candidate {
                #[cfg(target_family = "wasm")]
                state,
                #[cfg(not(target_family = "wasm"))]
                state: match state {
                    PipelineValidation::Ready(result) => NativeCandidate::Ready(result),
                    PipelineValidation::Compiling { job, last_poll } => {
                        NativeCandidate::Compiling(job, last_poll)
                    }
                    PipelineValidation::Pending(..) => unreachable!("browser validation on native"),
                },
                #[cfg(target_family = "wasm")]
                redraw: Default::default(),
            });
        }
        let validation = self
            .validation
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing fullscreen candidate",
            ))?;
        #[cfg(target_family = "wasm")]
        let redraw = {
            validation.redraw.insert(_target);
            callbacks.map(|hub| validation.redraw.waker(hub))
        };
        let Poll::Ready(result) = validation.state.poll(frame, redraw.as_ref()) else {
            return Ok(false);
        };
        let result = result.cloned().map_err(Clone::clone);
        self.validation = None;
        let (pipeline, stock) = result?;
        self.stock_vertex = stock;
        self.pipeline = Some(pipeline);
        Ok(true)
    }

    fn bind_source(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: GraphTexture<'_>,
        scene: SceneBindings,
        uniform: Option<(wgpu::Buffer, GpuAllocationId)>,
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
        Ok(self.bindings.optional(key, key, || {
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
            bind_group_with_kind(
                context.device,
                BindGroupKind::PostProcess,
                LABEL,
                &self.layout,
                &entries,
            )
        }))
    }
}

type CompiledEffect = (wgpu::RenderPipeline, Option<wgpu::ShaderModule>);

// A browser error scope is thread-local. Native jobs only retain the compilation ticket.
#[cfg(not(target_family = "wasm"))]
enum NativeCandidate {
    Ready(Result<CompiledEffect, WgpuRenderError>),
    Compiling(
        nara_render_core::shader::NativePipelineJob<CompiledEffect>,
        u64,
    ),
}
#[cfg(not(target_family = "wasm"))]
impl NativeCandidate {
    fn poll(
        &mut self,
        frame: u64,
        redraw: Option<&std::task::Waker>,
    ) -> std::task::Poll<Result<&CompiledEffect, &WgpuRenderError>> {
        if let Self::Compiling(job, last) = self {
            if *last == frame {
                job.set_waker(redraw);
                return std::task::Poll::Pending;
            }
            *last = frame;
            *self = Self::Ready(std::task::ready!(job.poll(redraw)));
        }
        match self {
            Self::Ready(result) => std::task::Poll::Ready(result.as_ref()),
            _ => std::task::Poll::Pending,
        }
    }
}
struct Candidate {
    #[cfg(not(target_family = "wasm"))]
    state: NativeCandidate,
    #[cfg(target_family = "wasm")]
    state: PipelineValidation<CompiledEffect>,
    #[cfg(target_family = "wasm")]
    redraw: ValidationRedraw,
}
fn create_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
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
        cache,
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
#[ignore = "requires a native Vulkan adapter with SHADER_F16"]
fn custom_half_requires_enabled_device_feature_before_layout_creation() {
    use nara_render_core::gpu::{
        GpuDeviceRequirements, GpuShaderContract, PipelineRequirementViolation,
    };
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(descriptor);
    let gpu = GpuContext::request(instance.clone(), None).unwrap();
    let enabled = GpuContext::request_with_requirements(
        instance,
        None,
        GpuDeviceRequirements {
            contract: GpuShaderContract::Native,
            required_features: wgpu::Features::SHADER_F16,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!gpu.device().features().contains(wgpu::Features::SHADER_F16));
    let source = "enable f16;
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            return textureLoad(source, vec2i(pixel.xy), 0) * f32(f16(pixel.x));
        }";
    let cooked = PostProcessShaderAsset::cook_wgsl(source).unwrap();
    for shader in [
        PostProcessShaderAsset::from_wgsl(source).unwrap(),
        PostProcessShaderAsset::from_prereflected(source, false, Default::default(), None).unwrap(),
        PostProcessShaderAsset::from_cooked(&cooked).unwrap(),
    ] {
        let format = wgpu::TextureFormat::Rgba8Unorm;
        assert!(matches!(
            CustomGpu::new(&gpu, &shader, format),
            Err(WgpuRenderError::PipelineRequirements {
                label: LABEL,
                violation: PipelineRequirementViolation::ShaderF16
            })
        ));
        let mut state = CustomGpu::new(&enabled, &shader, format).unwrap();
        validate_custom_pipeline(enabled.device(), || {
            create_pipeline(
                enabled.device(),
                None,
                &shader,
                &state.pipeline_layout,
                &mut state.stock_vertex,
                format,
            )
        })
        .unwrap();
    }
}
