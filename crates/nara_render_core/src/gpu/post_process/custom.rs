mod scene;

use std::{cell::RefCell, sync::Arc};

use nara_asset::{
    AddAssetError, AssetSlotRevision, Assets, Handle, add_asset, image::SamplerDescriptor,
};
use nara_ecs::World;

use crate::{
    Extent2d, RenderFramePacket, ViewDimension,
    gpu::{
        GpuCallbackHub, GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext,
        RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
    },
    material::{MaterialDeclarationError, MaterialParameterLayout, MaterialParameters},
    shader::{
        PostProcessSceneInputs, PostProcessShaderAsset, PostProcessShaderError, ShaderAssetFailure,
        builtin,
    },
};

use super::{
    PostProcessPass, PostProcessViewScope, SceneComposite,
    effects::{TargetFilter, accepts_target, target_filter_method, view_scope_methods},
    pipeline::{BindingCache, bind_group, binding, buffer_layout, create_fullscreen_pipeline},
};
use scene::SceneBindings;

#[cfg(target_family = "wasm")]
use crate::gpu::work::ValidationRedraw;
#[cfg(not(target_family = "wasm"))]
use crate::{gpu::validate_custom_pipeline, shader::NativePipelineJob};

const LABEL: &str = "nara_custom_post_process";
const PIPELINE_CAPACITY: usize = 8;
const PIPELINE_GRACE_FRAMES: u64 = 3;

/// A fullscreen effect backed by a hot-reloadable [`PostProcessShaderAsset`].
///
/// Register it with [`crate::gpu::RenderPassRegistry::register_post_process`] at the desired stage.
/// The shader reads and writes premultiplied linear RGBA. The effect starts when its first
/// shader is ready. A pending or rejected replacement keeps the last validated effect active
/// while the shader asset remains resident.
///
/// All bindings are fragment-only in group 0. The pass reflects scene inputs from the active
/// shader. Scene inputs scope the effect to 3D views, intersected with any
/// explicit view selection. Register at `AfterView` to read each view's own attachment versions.
/// Later stages read the latest target-wide attachments. Texture coordinates are in scene raster
/// pixels, including the viewport offset. Enable camera motion vectors to supply velocity.
///
/// | Binding | WGSL type | Input |
/// | --- | --- | --- |
/// | 0 | `texture_2d<f32>` | Previous scene color |
/// | 1 | `sampler` | Linear clamp sampler |
/// | 2 | `var<uniform>` | Optional material parameters |
/// | 3 | `texture_depth_2d` | Resolved reverse-Z depth, zero for background |
/// | 4 | `texture_2d<f32>` | Signed view-space shading normals and coverage in alpha |
/// | 5 | `texture_2d<f32>` | Unjittered current minus previous viewport UV in XY |
/// | 6 | `var<uniform>` | Optional 128-byte view struct (`nara::post::PostProcessView` in WESL) |
///
/// ```wgsl
/// struct PostProcessView {
///     inv_view_proj: mat4x4f,
///     projection_params: vec4f,
///     camera_position: vec3f,
///     time_seconds: f32,
///     sun_direction: vec3f,
///     viewport_rect: vec4u,
/// }
/// @group(0) @binding(6) var<uniform> view: PostProcessView;
/// ```
///
/// The inverse view projection includes raster jitter. `projection_params` stores
/// `[P[2].z, P[3].z, P[2].w, P[3].w]` for `depth = (x * view_z + y) / (z * view_z + w)`.
/// `sun_direction` is the direction of light travel. `viewport_rect` holds the raster X, Y,
/// width and height. A view with missing declared textures or metadata skips the effect.
pub struct CustomPostProcess {
    shader: Handle<PostProcessShaderAsset>,
    filter: Option<Box<TargetFilter>>,
    scope: PostProcessViewScope,
    parameters: Option<Parameters>,
    state: RefCell<CustomState>,
    frame: u64,
}

/// Failure to create a code-first post-process effect.
#[derive(Debug, thiserror::Error)]
pub enum CustomPostProcessError {
    #[error("post-process shader '{name}' is invalid: {source}")]
    Shader {
        name: String,
        source: PostProcessShaderError,
    },
    #[error(transparent)]
    Asset(#[from] AddAssetError),
}

impl CustomPostProcess {
    /// Creates an effect for the shader handle. Supply parameters when the shader declares binding 2.
    #[must_use]
    pub fn new(shader: Handle<PostProcessShaderAsset>) -> Self {
        Self {
            shader,
            filter: None,
            scope: PostProcessViewScope::Target,
            parameters: None,
            state: RefCell::default(),
            frame: 0,
        }
    }

    /// Validates a WGSL effect and registers it as a resident shader in an `AssetPlugin` world.
    pub fn from_wgsl(
        world: &mut World,
        name: &str,
        source: impl Into<String>,
    ) -> Result<Self, CustomPostProcessError> {
        let shader = PostProcessShaderAsset::from_wgsl(source).map_err(|source| {
            CustomPostProcessError::Shader {
                name: name.to_owned(),
                source,
            }
        })?;
        Ok(Self::from_shader(world, shader)?)
    }

    /// Registers a validated code-first shader in an `AssetPlugin` world.
    pub fn from_shader(
        world: &mut World,
        shader: PostProcessShaderAsset,
    ) -> Result<Self, AddAssetError> {
        Ok(Self::new(add_asset(world, shader)?))
    }

    target_filter_method!();

    view_scope_methods!("Restricts the output to selected world viewports.");

    /// Supplies a value whose encase layout must match the shader's binding 2 struct.
    pub fn with_parameters(
        mut self,
        parameters: &impl MaterialParameters,
    ) -> Result<Self, MaterialDeclarationError> {
        self.set_parameters(parameters)?;
        Ok(self)
    }

    /// Updates parameters for all destinations. Identical bytes incur no GPU write.
    /// Replacing values of the same size preserves the uniform buffer and pipelines.
    /// Values compatible with the active shader also apply during a pending or failed reload.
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
                layout.byte_size()
            )));
        }
        if let Some(current) = &mut self.parameters
            && current.layout == layout
        {
            if current.bytes.as_ref() != bytes.as_slice() {
                current.bytes = bytes.into();
            }
        } else {
            self.parameters = Some(Parameters {
                layout,
                bytes: bytes.into(),
            });
            self.state.get_mut().rejected = None;
        }
        Ok(())
    }

    /// Supplies no parameters for a shader that omits binding 2.
    pub fn clear_parameters(&mut self) {
        if self.parameters.take().is_some() {
            self.state.get_mut().rejected = None;
        }
    }

    /// Returns the diagnostic for the current rejected shader or parameter layout.
    #[must_use]
    pub fn validation_error(&self) -> Option<String> {
        self.state
            .borrow()
            .rejected
            .as_ref()
            .map(|rejected| rejected.error.to_string())
    }

    /// Reads a failed import or decode for this effect's watched shader.
    #[must_use]
    pub fn shader_asset_failure<'a>(&self, world: &'a World) -> Option<ShaderAssetFailure<'a>> {
        ShaderAssetFailure::for_handle(world, self.shader)
    }

    fn validate_parameters(
        &self,
        shader: &PostProcessShaderAsset,
        device: &wgpu::Device,
    ) -> Result<(), WgpuRenderError> {
        let inputs = shader.scene_inputs();
        scene::validate(inputs, device)?;
        let expected = shader.parameter_layout();
        let provided = self
            .parameters
            .as_ref()
            .map(|parameters| &parameters.layout);
        match (expected, provided) {
            (None, None) => {}
            (Some(expected), Some(provided)) if layouts_match(expected, provided) => {}
            _ => {
                let names = |layout: Option<&MaterialParameterLayout>| {
                    layout.map_or_else(
                        || "no uniform".to_owned(),
                        |layout| {
                            format!("{} bytes, fields {:?}", layout.byte_size(), layout.fields())
                        },
                    )
                };
                return Err(WgpuRenderError::Validation(format!(
                    "custom post-process shader {:?} binding 2 expects {}, received {}",
                    self.shader.id(),
                    names(expected),
                    names(provided)
                )));
            }
        }
        if let Some(layout) = expected {
            let limits = device.limits();
            if u64::from(layout.byte_size()) > limits.max_uniform_buffer_binding_size
                || limits.max_bindings_per_bind_group <= 2
                || limits.max_uniform_buffers_per_shader_stage <= u32::from(inputs.view_uniform)
            {
                return Err(WgpuRenderError::Capacity(
                    "custom post-process parameter uniform",
                ));
            }
        }
        Ok(())
    }

    fn plan_effect(
        &self,
        world: &World,
        packet: &RenderFramePacket,
        device: &wgpu::Device,
        callbacks: Option<&GpuCallbackHub>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if !accepts_target(self.filter.as_deref(), packet) {
            return Ok(None);
        }
        let state = &mut *self.state.borrow_mut();
        let Some(assets) = world.get_resource::<Assets<PostProcessShaderAsset>>() else {
            state.clear_shader();
            return Ok(None);
        };
        let Some(shader) = assets.get(self.shader) else {
            state.clear_shader();
            return Ok(None);
        };
        if state
            .gpu
            .as_ref()
            .or(state.pending.as_ref())
            .is_some_and(|gpu| gpu.pipelines.check_device(device).is_err())
        {
            *state = CustomState::default();
        }
        let revision = assets.slot_revision(self.shader);
        if let Some(previous) = &state.revision
            && !previous.same_generation(&revision)
        {
            state.clear_shader();
        }
        state.revision = Some(revision);
        if !self.has_applicable_view(packet, shader.scene_inputs())
            && state
                .active
                .as_ref()
                .is_none_or(|active| !self.has_applicable_view(packet, active.scene_inputs))
        {
            return Ok(None);
        }
        // Planning precedes begin_frame. Touch pipelines in the frame that will use them.
        let frame = self.frame.saturating_add(1);
        if self.shader_asset_failure(world).is_some() && state.active.is_some() {
            state.clear_candidate();
            state.rejected = None;
            state.reuse_active(self.parameters.as_ref(), frame)?;
            return Ok(Some(Vec::new()));
        }
        let key = pipeline_key(shader);
        let admitted = if let Some(rejected) = &state.rejected
            && rejected.key == key
            && &rejected.device == device
        {
            if state.active.is_none() {
                return Err(rejected.error.clone());
            }
            false
        } else {
            state.rejected = None;
            let result = self.validate_parameters(shader, device).and_then(|()| {
                state.admit(
                    device,
                    shader,
                    self.parameters.as_ref(),
                    frame,
                    packet.target().logical_id(),
                    callbacks,
                )
            });
            match result {
                Ok(admitted) => admitted,
                Err(error) => {
                    state.clear_candidate();
                    if matches!(
                        error,
                        WgpuRenderError::Validation(_)
                            | WgpuRenderError::Capacity(_)
                            | WgpuRenderError::Device(_)
                    ) {
                        state.rejected = Some(RejectedEffect {
                            key,
                            device: device.clone(),
                            error: error.clone(),
                        });
                    }
                    if state.active.is_none() {
                        return Err(error);
                    }
                    false
                }
            }
        };
        if !admitted {
            state.reuse_active(self.parameters.as_ref(), frame)?;
        }
        Ok(state.active.is_some().then(Vec::new))
    }

    fn accepts_view(&self, view: &crate::ExtractedView) -> bool {
        match &self.scope {
            PostProcessViewScope::Target => true,
            PostProcessViewScope::Views(ids) => ids.contains(&view.id),
        }
    }

    fn has_applicable_view(
        &self,
        packet: &RenderFramePacket,
        inputs: PostProcessSceneInputs,
    ) -> bool {
        if inputs == PostProcessSceneInputs::default() && self.scope == PostProcessViewScope::Target
        {
            return true;
        }
        packet.views().iter().any(|view| {
            self.accepts_view(view)
                && (inputs == PostProcessSceneInputs::default()
                    || view.dimension() == ViewDimension::ThreeD)
        })
    }
}

impl PostProcessPass for CustomPostProcess {
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        let inputs = self
            .state
            .borrow()
            .active
            .as_ref()
            .map(|active| active.scene_inputs)
            .or_else(|| {
                world
                    .get_resource::<Assets<PostProcessShaderAsset>>()?
                    .get(self.shader)
                    .map(PostProcessShaderAsset::scene_inputs)
            });
        if inputs.is_none_or(|inputs| inputs == PostProcessSceneInputs::default()) {
            return self.scope.clone();
        }
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter(|view| view.dimension() == ViewDimension::ThreeD && self.accepts_view(view))
                .map(|view| view.id)
                .collect(),
        )
    }

    fn required_view_transients(&self) -> &[&'static str] {
        self.state
            .borrow()
            .active
            .as_ref()
            .map_or(&[], |active| scene::labels(active.scene_inputs))
    }

    fn plan(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        _extent: Extent2d,
        device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.plan_effect(world, frame, device, None)
    }

    fn plan_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        _extent: Extent2d,
        gpu: &GpuContext,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.plan_effect(world, frame, gpu.device(), Some(gpu.callbacks()))
    }

    fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        if let Some(gpu) = &mut self.state.get_mut().gpu {
            gpu.pipelines.prune(self.frame, PIPELINE_GRACE_FRAMES);
            gpu.bindings.prune(self.frame);
        }
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = pass.read(0)?.target;
        let target = context.target;
        if target.format != SceneComposite::FORMAT || source.format != target.format {
            return Err(WgpuRenderError::InvalidTarget(
                "custom post-process requires linear Rgba16Float input and output",
            ));
        }
        let state = self.state.get_mut();
        let (Some(gpu), Some(active)) = (&mut state.gpu, &state.active) else {
            return Err(WgpuRenderError::InvalidTarget(
                "missing planned custom post-process effect",
            ));
        };
        let Some(scene) = scene::bindings(active.scene_inputs, context, pass)? else {
            return Ok(());
        };
        if let Some(bytes) = &active.bytes {
            gpu.upload_parameters(context, bytes);
        }
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let binding = gpu.bind_source(context.device, source.view, &sampler, scene, self.frame);
        let mut pass =
            context.begin_color_pass(LABEL, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
        pass.set_pipeline(&active.pipeline);
        pass.set_bind_group(0, binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        *self.state.get_mut() = CustomState::default();
    }
}

struct Parameters {
    layout: MaterialParameterLayout,
    bytes: Arc<[u8]>,
}

struct ActiveEffect {
    key: PipelineKey,
    pipeline: wgpu::RenderPipeline,
    scene_inputs: PostProcessSceneInputs,
    parameter_layout: Option<MaterialParameterLayout>,
    bytes: Option<Arc<[u8]>>,
}

#[derive(Default)]
struct CustomState {
    revision: Option<AssetSlotRevision>,
    gpu: Option<CustomGpu>,
    pending: Option<CustomGpu>,
    active: Option<ActiveEffect>,
    rejected: Option<RejectedEffect>,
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
    }

    fn clear_candidate(&mut self) {
        self.pending = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.validation = None;
        }
    }

    fn reuse_active(
        &mut self,
        parameters: Option<&Parameters>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        if let (Some(gpu), Some(active)) = (&mut self.gpu, &mut self.active) {
            gpu.reuse_pipeline(active, frame)?;
            if let (Some(expected), Some(parameters)) = (&active.parameter_layout, parameters)
                && layouts_match(expected, &parameters.layout)
            {
                active.bytes = Some(Arc::clone(&parameters.bytes));
            }
        }
        Ok(())
    }

    fn admit(
        &mut self,
        device: &wgpu::Device,
        shader: &PostProcessShaderAsset,
        parameters: Option<&Parameters>,
        frame: u64,
        target: crate::RenderTarget,
        callbacks: Option<&GpuCallbackHub>,
    ) -> Result<bool, WgpuRenderError> {
        let size = parameters.map(|parameters| parameters.layout.byte_size());
        let scene_inputs = shader.scene_inputs();
        let key = pipeline_key(shader);
        if self.active.as_ref().is_some_and(|active| active.key == key) {
            self.clear_candidate();
            self.reuse_active(parameters, frame)?;
            return Ok(true);
        }
        let destination = (target, callbacks, self.active.is_some());
        let pipeline = if let Some(gpu) = self
            .gpu
            .as_mut()
            .filter(|gpu| gpu.matches(size, scene_inputs))
        {
            self.pending = None;
            gpu.plan_pipeline(device, shader, frame, destination)?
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
            let pipeline = gpu.plan_pipeline(device, shader, frame, destination)?;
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
            bytes: parameters.map(|parameters| Arc::clone(&parameters.bytes)),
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

fn pipeline_key(shader: &PostProcessShaderAsset) -> PipelineKey {
    (shader.content_hash(), SceneComposite::FORMAT)
}

struct CustomGpu {
    pipelines: RenderPipelineCache<PipelineKey>,
    validation: Option<PipelineValidation>,
    stock_vertex: Option<wgpu::ShaderModule>,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    parameter_size: Option<u32>,
    scene_inputs: PostProcessSceneInputs,
    uniform: Option<(wgpu::Buffer, Arc<[u8]>)>,
    bindings: BindingCache<(wgpu::TextureView, SceneBindings), wgpu::BindGroup>,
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
            uniform: None,
            bindings: BindingCache(Default::default()),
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
        frame: u64,
        (_, callbacks, replacement): (crate::RenderTarget, Option<&GpuCallbackHub>, bool),
    ) -> Result<Option<wgpu::RenderPipeline>, WgpuRenderError> {
        use std::task::Poll;

        let key = pipeline_key(shader);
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
                    create_pipeline(&device, &shader, &layout, &mut stock_vertex)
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
        frame: u64,
        (target, callbacks, _): (crate::RenderTarget, Option<&GpuCallbackHub>, bool),
    ) -> Result<Option<wgpu::RenderPipeline>, WgpuRenderError> {
        use std::task::{Context, Poll, Waker};

        let key = pipeline_key(shader);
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

    fn upload_parameters(&mut self, context: &mut RenderPassContext<'_>, bytes: &Arc<[u8]>) {
        if let Some((buffer, uploaded)) = &mut self.uniform {
            if !Arc::ptr_eq(uploaded, bytes) {
                context.write_buffer(buffer, 0, bytes);
                *uploaded = Arc::clone(bytes);
            }
        } else {
            let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            context.write_buffer(&buffer, 0, bytes);
            self.uniform = Some((buffer, Arc::clone(bytes)));
        }
    }

    fn bind_source(
        &mut self,
        device: &wgpu::Device,
        source: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        scene: SceneBindings,
        frame: u64,
    ) -> &wgpu::BindGroup {
        let key = (source.clone(), scene);
        self.bindings.get_or_create(&key, frame, || {
            let mut entries = vec![
                binding(0, wgpu::BindingResource::TextureView(source)),
                binding(1, wgpu::BindingResource::Sampler(sampler)),
            ];
            if let Some((uniform, _)) = &self.uniform {
                entries.push(binding(2, uniform.as_entire_binding()));
            }
            key.1.append_entries(&mut entries);
            bind_group(device, LABEL, &self.layout, &entries)
        })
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
        SceneComposite::FORMAT.into(),
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/post_process/custom.rs"]
mod tests;
