mod blend;
mod scene;

mod pass;
#[cfg(test)]
mod tests;

pub use blend::PostBlendMode;

use std::{
    any::type_name,
    cell::{Cell, RefCell},
    collections::HashMap,
    mem::size_of,
    sync::Arc,
};

use bytemuck::NoUninit;
use nara_app::{App, PluginError, PluginId};
use nara_asset::{
    AssetResolver, AssetSlot, AssetSlotRevision, Assets, Handle,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_ecs::{Component, Entity, World};

use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderTarget, RenderViewId, ViewDimension,
    gpu::{
        BindGroupKind, GpuAllocationId, GpuCallbackHub, GpuContext, GraphPass, GraphTexture,
        PhysicalImageRevision, PooledTextureDescriptor, PostProcessInvocation, PostProcessPass,
        PostProcessShaderDiagnostic, PostProcessStage, PostProcessViewScope, RenderPassContext,
        RenderPassRegistry, ResidencyBindGroupCache, WgpuRenderError, begin_color_pass,
        bind_group_with_kind, binding,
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

use blend::{BlendPass, BlendPlan, classify_blend};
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

    /// Optional user texture for `@group(0) @binding(7)` (`slot == 0`) or `@binding(8)` (`slot == 1`).
    /// Unset or loading slots fall back to a 1x1 linear white texture.
    fn texture(&self, _slot: usize) -> Option<AssetSlot<ImageAsset>> {
        None
    }

    /// Blend opacity in `[0.0, 1.0]`. Values `<= 0.0` or non-finite skip the pass completely.
    fn opacity(&self) -> f32 {
        1.0
    }

    /// How the shader output combines with the pre-effect scene color.
    fn blend_mode(&self) -> PostBlendMode {
        PostBlendMode::Replace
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

/// A camera effect backed by a hot-reloadable shader asset and optional encoded uniforms.
///
/// Bindings 0 and 1 supply scene color and a linear sampler. Binding 2 accepts parameters.
/// Bindings 3 through 6 optionally supply reverse-Z depth, view-space normals, unjittered
/// current-minus-previous viewport UV velocity, and the 128-byte `nara::post::PostProcessView`
/// uniform. Binding 6 works on 2D and 3D cameras. Bindings 3 through 5 require 3D;
/// declaring binding 5 requests motion vectors. Bindings 7 and 8 optionally supply user
/// `texture_2d<f32>` slots (`0` and `1`) on both 2D and 3D cameras, sampled via binding 1
/// and falling back to a 1x1 linear white texture when unset or still loading.
/// A pending or rejected shader revision retains the latest validated effect while its asset
/// generation remains resident.
#[derive(Clone, Component)]
pub struct CustomPostProcess {
    pub shader: Handle<PostProcessShaderAsset>,
    pub stage: PostProcessStage,
    pub enabled: bool,
    pub opacity: f32,
    pub blend_mode: PostBlendMode,
    parameters: Option<Parameters>,
    textures: [Option<AssetSlot<ImageAsset>>; 2],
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
            opacity: 1.0,
            blend_mode: PostBlendMode::Replace,
            parameters: None,
            textures: [None, None],
        }
    }

    /// Sets the blend opacity in `[0.0, 1.0]`. Values `<= 0.0` or non-finite skip the pass.
    #[must_use]
    pub const fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    /// Sets how the shader output blends with the pre-effect scene color.
    #[must_use]
    pub const fn with_blend_mode(mut self, mode: PostBlendMode) -> Self {
        self.blend_mode = mode;
        self
    }

    /// Binds an image asset to user texture slot `0` (`@binding(7)`) or `1` (`@binding(8)`).
    ///
    /// # Panics
    /// Panics if `slot >= 2`.
    #[must_use]
    pub fn with_texture(mut self, slot: usize, image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        self.set_texture(slot, image);
        self
    }

    /// Replaces the image asset bound to user texture slot `0` (`@binding(7)`) or `1` (`@binding(8)`).
    ///
    /// # Panics
    /// Panics if `slot >= 2`.
    pub fn set_texture(&mut self, slot: usize, image: impl Into<AssetSlot<ImageAsset>>) {
        assert!(
            slot < self.textures.len(),
            "post-process user texture slot {slot} out of bounds (expected 0 or 1)"
        );
        self.textures[slot] = Some(image.into());
    }

    /// Clears user texture slot `0` or `1` so shaders declaring that binding receive the white fallback.
    pub fn clear_texture(&mut self, slot: usize) {
        if let Some(entry) = self.textures.get_mut(slot) {
            *entry = None;
        }
    }

    /// Returns the image slot assigned to user texture slot `0` or `1`, if any.
    #[must_use]
    pub fn texture(&self, slot: usize) -> Option<&AssetSlot<ImageAsset>> {
        self.textures.get(slot).and_then(Option::as_ref)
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
    blend: BlendPlan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ProgramKey {
    shader: ShaderSource,
    // Dynamic parameter layouts can change independently on each camera.
    camera: Option<RenderViewId>,
    invocation: usize,
}

struct PreparedInvocation {
    key: ProgramKey,
    bytes: Vec<u8>,
    textures: [Option<ImageAsset>; 2],
    blend: BlendPlan,
}

enum MaterialKind {
    Typed {
        #[cfg(feature = "shader-reflect")]
        shader: Option<PostProcessShaderAsset>,
        source: fn(&World, Entity, bool) -> Option<ShaderSource>,
        uniform_size: usize,
        layout: RefCell<Option<Arc<MaterialParameterLayout>>>,
        encode: fn(&World, Entity, &mut Vec<u8>),
        blend: fn(&World, Entity) -> BlendPlan,
        textures: fn(&World, Entity) -> [Option<AssetSlot<ImageAsset>>; 2],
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
    prepared: HashMap<(RenderTarget, RenderViewId, usize), PreparedInvocation>,
    bytes: Vec<u8>,
    blend: BlendPass,
    frame: u64,
    access: Cell<u64>,
}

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
    // Stored per active shader/layout so shader reloads and clear_shader() never leak stale bytes.
    last_uniform: Option<Vec<u8>>,
}

impl ActiveEffect {
    fn uniform_size(&self) -> usize {
        self.parameter_layout
            .as_ref()
            .map_or(0, |layout| layout.byte_size() as usize)
    }

    fn restore_uniform(&self, out: &mut Vec<u8>) -> bool {
        restore_saved_uniform(self.last_uniform.as_deref(), self.uniform_size(), out)
    }
}

pub(super) fn restore_saved_uniform(
    saved: Option<&[u8]>,
    expected_size: usize,
    out: &mut Vec<u8>,
) -> bool {
    if expected_size == 0 {
        return true;
    }
    let Some(saved) = saved.filter(|bytes| bytes.len() == expected_size) else {
        return false;
    };
    out.extend_from_slice(saved);
    true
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
// Only 3D scene textures (bindings 3..=5) require a 3D camera.
// Binding 6 (view uniform) and bindings 7..=8 (user textures) work on both 2D and 3D.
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
type CustomBindingKey = (
    [Option<GpuAllocationId>; 6],
    [(Option<GpuAllocationId>, Option<PhysicalImageRevision>); 2],
);

struct CustomGpu {
    device: wgpu::Device,
    pipeline: Option<wgpu::RenderPipeline>,
    validation: Option<Candidate>,
    stock_vertex: Option<wgpu::ShaderModule>,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    parameter_size: Option<u32>,
    bindings_frame: u64,
    bindings: ResidencyBindGroupCache<CustomBindingKey>,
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
        let user = scene.user_residency();
        let base = [
            Some(source_id),
            depth,
            normal,
            velocity,
            view_uniform,
            uniform.as_ref().map(|(_, id)| *id),
        ];
        let key = (base, user);
        let tokens = [
            base[0], base[1], base[2], base[3], base[4], base[5], user[0].0, user[1].0,
        ];
        Ok(self.bindings.optional(key, tokens, || {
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
