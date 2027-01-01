use super::*;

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

    pub(super) fn typed<M: FullscreenMaterial>() -> Result<Self, WgpuRenderError> {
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

    pub(super) fn key(
        &self,
        view: &ExtractedView,
        shader: ShaderSource,
        invocation: usize,
    ) -> ProgramKey {
        ProgramKey {
            shader,
            camera: Some(view.id),
            invocation,
        }
    }

    pub(super) fn restore_uniform(&mut self, key: ProgramKey, expected_size: usize) -> bool {
        let Some(saved) = self
            .last_uniform
            .get(&key)
            .filter(|bytes| bytes.len() == expected_size)
        else {
            return false;
        };
        self.bytes.extend_from_slice(saved);
        true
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
        } else {
            let expected_size = active.uniform_size();
            if !self.restore_uniform(key, expected_size) {
                // No compatible parameters for the retained shader. Skip this invocation only.
                return;
            }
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
        if self.bytes.len() != active.uniform_size() {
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
