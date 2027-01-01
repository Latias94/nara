//! Compile and validate pipeline groups, then publish their resident passes.

use super::*;

impl TrackedGroup {
    fn new(
        batch: crate::gpu::pipeline::telemetry::Batch,
        validation: ValidationState<Arc<PipelineGroup>>,
        frame: u64,
        prewarm: bool,
    ) -> Self {
        Self {
            batch,
            validation,
            #[cfg(not(target_family = "wasm"))]
            native_replacement: false,
            used: frame,
            prewarm,
            draw_requested: !prewarm,
        }
    }
}
impl Pipelines {
    pub(in crate::gpu) fn failed_singleton(&self, key: &PipelineKey) -> Option<WgpuRenderError> {
        self.groups.iter().find_map(|(group, state)| {
            if state.prewarm
                && group.passes.0.len() == 1
                && group.material == key.1
                && group.passes.0.contains(&key.0)
                && let ValidationState::Ready(Err(error)) = &state.validation
            {
                return Some(error.clone());
            }
            None
        })
    }

    pub(in crate::gpu::pipeline) fn tracked_prewarm_passes(
        &mut self,
        material: &MaterialPipelineKey,
        remaining: &mut HashSet<PassPipeline>,
        frame: u64,
    ) -> (usize, usize) {
        let mut remove_passes = |matches: fn(&TrackedGroup) -> bool| {
            let before = remaining.len();
            for (key, group) in &mut self.groups {
                if key.material != *material
                    || (!group.validation.is_pending() && key.passes.0.len() != 1)
                    || !matches(group)
                {
                    continue;
                }
                let unclaimed = remaining.len();
                remaining.retain(|pass| !key.passes.0.contains(pass));
                if remaining.len() != unclaimed {
                    group.used = frame;
                    group.prewarm |= group.validation.is_pending();
                }
            }
            before - remaining.len()
        };
        let failed = remove_passes(|group| {
            let prewarm_failure = group.prewarm;
            #[cfg(not(target_family = "wasm"))]
            let prewarm_failure = prewarm_failure || group.native_replacement;
            prewarm_failure && matches!(group.validation, ValidationState::Ready(Err(_)))
        });
        let pending = remove_passes(|group| group.validation.is_pending());
        (failed, pending)
    }

    pub(in crate::gpu::pipeline) fn ensure_group(
        &mut self,
        material: MaterialPipelineKey,
        shader: GroupShader<'_>,
        passes: HashSet<PassPipeline>,
        active: Option<&Arc<PipelineGroup>>,
        (frame, prewarm): (u64, bool),
    ) -> Poll<GpuResult<Arc<PipelineGroup>>> {
        let key = GroupKey {
            material,
            passes: PassSet(passes),
        };
        if let Some(group) = self.groups.get_mut(&key) {
            group.used = frame;
            group.draw_requested |= !prewarm;
            group.prewarm |= prewarm && !matches!(group.validation, ValidationState::Ready(Ok(_)));
            #[cfg(not(target_family = "wasm"))]
            if group.native_replacement && !group.validation.is_pending() {
                group.prewarm = false;
            }
            return group.validation.result();
        }
        let mut group = PipelineGroup {
            material: key.material.clone(),
            passes: HashMap::new(),
        };
        let mut missing = Vec::new();
        for &pass in &key.passes.0 {
            let resident = active
                .filter(|active| active.material == key.material)
                .and_then(|active| active.passes.get(&pass).cloned())
                .or_else(|| {
                    let pipeline = self
                        .cache(pass)
                        .resident(&PipelineKey(pass, key.material.clone()), frame);
                    if pipeline.is_some() {
                        self.telemetry.hit(pass, key.material.digest());
                    }
                    pipeline
                });
            if let Some(pipeline) = resident {
                group.passes.insert(pass, pipeline);
            } else {
                self.admit(pass, &key.material, shader.compiled())?;
                missing.push(pass);
            }
        }
        if !prewarm && key.material.custom.is_some() {
            self.stats.custom_missing_keys += missing.len();
            self.stats.replay_missing_keys += missing
                .iter()
                .filter(|pass| matches!(pass, PassPipeline::SurfaceReplay(..)))
                .count();
        }
        if missing.is_empty() {
            return Poll::Ready(Ok(Arc::new(group)));
        }
        #[cfg(not(target_family = "wasm"))]
        let mut native_replacement = false;
        let mut waiting = false;
        for (other, group) in &mut self.groups {
            if other.material != key.material {
                continue;
            }
            #[cfg(not(target_family = "wasm"))]
            {
                // Additional passes can still need a job after shared passes finish.
                native_replacement |= group.native_replacement;
            }
            if !prewarm
                && group.prewarm
                && other.passes.0.len() == 1
                && let ValidationState::Ready(Err(error)) = &group.validation
                && missing.iter().any(|pass| other.passes.0.contains(pass))
            {
                // A failed singleton prewarm also rejects larger draw groups containing it.
                return Poll::Ready(Err(error.clone()));
            }
            if !prewarm
                && group.validation.is_pending()
                // A changed MRT demand must not promote a candidate while the
                // previous draw request for the same shader is still validating.
                && (group.draw_requested || missing.iter().any(|pass| other.passes.0.contains(pass)))
            {
                group.used = frame;
                group.draw_requested = true;
                waiting = true;
            }
        }
        if waiting {
            return Poll::Pending;
        }
        let batch = self.telemetry.batch(
            prewarm && !matches!(shader, GroupShader::IncrementalStock),
            key.material.digest(),
        );
        #[cfg(not(target_family = "wasm"))]
        if let Some(shader) = match shader {
            GroupShader::NativeReplacement(shader) => Some(Arc::clone(shader)),
            GroupShader::Custom(shader) | GroupShader::Live(shader) if native_replacement => {
                Some(Arc::new(shader.clone()))
            }
            _ => None,
        } {
            let Some(validation) = self.compile_replacement(group, shader, missing, frame, &batch)
            else {
                return Poll::Pending;
            };
            if let ValidationState::Ready(Err(err)) = validation {
                return Poll::Ready(Err(err));
            }

            let mut tracked = TrackedGroup::new(batch, validation, frame, prewarm);
            tracked.native_replacement = true;
            self.groups.insert(key, tracked);
            return Poll::Pending;
        }
        let synchronous = cfg!(target_family = "wasm") && shader.synchronous_web_stock(prewarm);
        let shader = shader.compiled();
        let device = self.device.clone();
        let create = || {
            self.compile_group(&mut group, shader, missing, frame, &batch)?;
            Ok(Arc::new(group))
        };
        let state = if synchronous {
            ValidationState::Ready(create())
        } else {
            ValidationState::start(&device, create)
        };
        #[cfg(test)]
        let state = match state {
            ValidationState::Ready(Ok(group)) => {
                let validation = if shader.is_some() {
                    self.test_validation.take()
                } else {
                    self.test_stock_validation.take()
                };
                match validation {
                    Some(validation) => ValidationState::pending(group, validation),
                    None => ValidationState::Ready(Ok(group)),
                }
            }
            state => state,
        };

        let tracked = TrackedGroup::new(batch, state, frame, prewarm);
        self.advance_group(key, tracked, frame, synchronous)
    }

    /// Only newly created or pending jobs enter here. Settle telemetry and publish
    /// the complete pass set once, then retain only results a caller still needs.
    fn advance_group(
        &mut self,
        key: GroupKey,
        mut group: TrackedGroup,
        frame: u64,
        synchronous: bool,
    ) -> Poll<GpuResult<Arc<PipelineGroup>>> {
        let _ = group.validation.poll(frame, self.redraw_waker.as_ref());
        let result = group.validation.result();
        if let Poll::Ready(outcome) = &result {
            if !synchronous {
                group.batch.settle(outcome.is_ok());
            }
            #[cfg(not(target_family = "wasm"))]
            if group.native_replacement {
                group.prewarm = false;
                group.used = frame;
            }
            if let Ok(ready) = outcome {
                self.publish_group(ready, frame);
                if !group.draw_requested {
                    return result;
                }
                group.prewarm = false;
            }
        }
        self.groups.insert(key, group);
        result
    }

    pub(in crate::gpu) fn poll_groups(&mut self, frame: u64) {
        self.groups
            .retain(|_, group| group.prewarm || frame.saturating_sub(group.used) <= 3);
        self.pending_groups.extend(
            self.groups
                .iter()
                .filter(|(_, group)| group.validation.is_pending())
                .map(|(key, _)| key.clone()),
        );
        while let Some(key) = self.pending_groups.pop() {
            let Some(group) = self.groups.remove(&key) else {
                continue;
            };

            let _ = self.advance_group(key, group, frame, false);
        }
    }

    pub(in crate::gpu) fn clear_prewarming(&mut self) {
        self.groups.retain(|_, group| {
            group.prewarm = false;
            group.draw_requested
        });
    }

    pub(super) fn compile_group(
        &mut self,
        group: &mut PipelineGroup,
        shader: Option<&CompiledMaterial3d>,
        missing: Vec<PassPipeline>,
        frame: u64,
        batch: &crate::gpu::pipeline::telemetry::Batch,
    ) -> GpuResult {
        if let Some(shader) = shader {
            let layout = self.custom_layout(shader.resource_layout(), frame)?;
            let views = self.custom_views(&missing, shader);

            #[cfg(test)]
            self.creations.set(self.creations.get() + missing.len());
            self.pipeline_compiler(&group.material, batch, &missing)
                .compile_custom(
                    group,
                    shader,
                    views,
                    layout,
                    &mut self.custom_shaders,
                    frame,
                )?;
        } else {
            for pass in missing {
                let prepared = self.create_stock_pipeline(pass, &group.material, batch);
                group.passes.insert(pass, prepared);
            }
        }
        Ok(())
    }

    fn custom_views(
        &self,
        passes: &[PassPipeline],
        shader: &CompiledMaterial3d,
    ) -> Vec<CustomView> {
        passes
            .iter()
            .map(|&pass| {
                let key = pass.view_key(shader.options().tier, shader.view_resources(), false);
                (pass, key, self.view_layout(key).clone())
            })
            .collect()
    }

    #[cfg(not(target_family = "wasm"))]
    fn compile_replacement(
        &mut self,
        mut group: PipelineGroup,
        shader: Arc<CompiledMaterial3d>,
        missing: Vec<PassPipeline>,
        frame: u64,
        batch: &crate::gpu::pipeline::telemetry::Batch,
    ) -> Option<ValidationState<Arc<PipelineGroup>>> {
        let views = self.custom_views(&missing, &shader);
        let compiler = self.pipeline_compiler(&group.material, batch, &missing);
        let cached_layout = self.cached_custom_layout(shader.resource_layout(), frame);
        ValidationState::queue(frame, self.redraw_waker.as_ref(), move || {
            validate_custom_pipeline(&compiler.device, || {
                let layout = match cached_layout {
                    Some(layout) => Some(layout),
                    None => create_custom_layout(&compiler.device, shader.resource_layout())?,
                };
                compiler.compile_custom(
                    &mut group,
                    &shader,
                    views,
                    layout,
                    &mut HashMap::new(),
                    frame,
                )?;
                Ok(Arc::new(group))
            })?
        })
    }
    pub(super) fn publish_group(&mut self, group: &PipelineGroup, frame: u64) {
        for (&pass, prepared) in &group.passes {
            if !pass.uses_motion()
                && let Some(layout) = &prepared.1
                && let Some(custom) = &group.material.custom
                && self.custom_layouts.len() < 1024
                && let Entry::Vacant(entry) = self.custom_layouts.entry(custom.layout.clone())
            {
                entry.insert((layout.clone(), frame));
            }
            let key = PipelineKey(pass, group.material.clone());
            let _ = self
                .cache(pass)
                .get_or_try_create(key, frame, |_| Ok(prepared.clone()));
        }
    }

    pub(super) fn wake_redraw(&self) {
        if let Some(waker) = &self.redraw_waker {
            waker.wake_by_ref();
        }
    }
}
impl PipelineCompiler {
    pub(super) fn compile_custom(
        &self,
        group: &mut PipelineGroup,
        shader: &CompiledMaterial3d,
        views: Vec<CustomView>,
        layout: Option<wgpu::BindGroupLayout>,
        variants: &mut HashMap<([u8; 32], bool), CustomShaderEntry>,
        frame: u64,
    ) -> GpuResult {
        #[cfg(feature = "shader-reflect")]
        let mut motion_layout = None;
        for (pass, key, view) in views {
            let CustomShaderEntry {
                source,
                module,
                replays,
                used,
            } = variants
                .entry((shader.digest(), key.cloud_shadow))
                .or_insert_with(|| {
                    let source = shader.gpu_source(key.cloud_shadow);
                    let module = crate::gpu::bindings::shader(
                        &self.device,
                        "nara_custom_material_3d",
                        source.as_str(),
                    );
                    CustomShaderEntry {
                        source,
                        module,
                        replays: ReplayShaders::for_material(shader),
                        used: frame,
                    }
                });
            *used = frame;
            let (replay, layout) = match previous_parameters(pass, shader) {
                #[cfg(feature = "shader-reflect")]
                Some(binding) => {
                    if motion_layout.is_none() {
                        motion_layout = Some(self.create_motion_layout(shader, binding)?);
                    }
                    let replay = replays.parameter_motion(&self.device, shader, source, pass)?;
                    (Some(replay), motion_layout.as_ref())
                }
                #[cfg(not(feature = "shader-reflect"))]
                Some(_) => {
                    return Err(WgpuRenderError::Pass(Arc::new(
                        ShaderCompileError::RequiresShaderReflect,
                    )));
                }
                None => (
                    replays.for_pass(&self.device, pass, group.material.tier, source, false),
                    layout.as_ref(),
                ),
            };
            let pipeline = self.create(pass, &view, module, layout, replay);
            group.passes.insert(pass, (pipeline, layout.cloned()));
        }
        Ok(())
    }

    #[cfg(feature = "shader-reflect")]
    fn create_motion_layout(
        &self,
        shader: &CompiledMaterial3d,
        binding: u32,
    ) -> GpuResult<wgpu::BindGroupLayout> {
        let resources = shader.resource_layout();
        if binding >= self.device.limits().max_bindings_per_bind_group {
            return Err(WgpuRenderError::Capacity(
                "3D motion material bind group layout",
            ));
        }
        let min_size = resources
            .uniform_size()
            .expect("motion parameters have a uniform");
        let mut entries = crate::gpu::pipeline::custom_entries(resources);
        entries.push(wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::VERTEX,
            ..custom_entry(binding, Material3dBindingKind::Uniform { min_size })
        });
        Ok(crate::gpu::bindings::layout(
            &self.device,
            "nara_3d_material_motion",
            &entries,
        ))
    }
}
