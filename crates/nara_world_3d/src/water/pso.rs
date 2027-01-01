use super::*;

impl WaterFeature3d {
    fn recipes(
        &self,
        view: &EffectPsoView3d,
        out: &mut Vec<EffectPsoRecipeKey3d>,
        river: bool,
        fft: bool,
        hook: Option<&surface::Shader>,
    ) {
        if self.compute_unavailable || view.depth_format.is_none() {
            return;
        }
        // The low bit distinguishes the two vertex layouts. Zero digest denotes stock.
        let mut variant = u64::from(river);
        if let Some(shader) = hook {
            variant |= (u64::from_le_bytes(shader.digest[..8].try_into().unwrap()) << 2) | 2;
            let shader = shader.clone();
            let old = crate::gpu::cache_lock(&self.recipe_hooks).insert(variant, shader);
            drop(old);
        }
        let key = EffectPsoRecipeKey3d {
            owner: OWNER,
            pass: EffectPsoPassKind::OpaqueComposite,
            view: *view,
            variant,
        };
        if !out.contains(&key) {
            out.push(key);
        }
        // The mask replays persistent water geometry and sun glint; bit 1 encodes MSAA depth bias.
        let mask = EffectPsoRecipeKey3d {
            pass: EffectPsoPassKind::ReactiveMask,
            view: EffectPsoView3d {
                color_format: wgpu::TextureFormat::R8Unorm,
                depth_format: view.depth_format,
                sample_count: 1,
            },
            variant: u64::from(river) | (u64::from(view.sample_count > 1) << 1),
            ..key
        };
        if !out.contains(&mask) {
            out.push(mask);
        }
        let fixed = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: None,
            sample_count: 1,
        };
        let count = if fft && !self.fft_unavailable {
            ocean::OceanCompute::ENTRIES.len()
        } else {
            0
        };
        for variant in FOAM..=count as u64 {
            let key = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass: EffectPsoPassKind::Compute,
                view: fixed,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    pub(super) fn collect_recipes(
        &self,
        view: &EffectPsoView3d,
        out: &mut Vec<EffectPsoRecipeKey3d>,
    ) {
        for &index in self.visible.values().flat_map(|v| &v.surfaces) {
            let water = &self.surfaces[index];
            self.recipes(
                view,
                out,
                water.is_river,
                matches!(
                    water.surface.component.wave_model,
                    crate::WaterWaveModel::FftSpectrum(_)
                ),
                self.hooks.get(&water.surface.entity).map(|(s, _)| s),
            );
        }
    }
    pub(super) fn prewarm_pipeline(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        use PsoPrewarmOutcome::*;
        if key.owner != OWNER {
            return Unsupported;
        }
        let Some(layout) = ctx.scene_lighting_layout else {
            return Unsupported;
        };
        let river = key.variant & 1 != 0;
        let reactive = key.pass == EffectPsoPassKind::ReactiveMask;
        let msaa_depth_bias = reactive && (key.variant & 2 != 0);
        let mut hook = None;
        let target = match key.pass {
            EffectPsoPassKind::ReactiveMask
                if key.variant <= 3
                    && key.view.sample_count == 1
                    && key.view.color_format == wgpu::TextureFormat::R8Unorm
                    && key.view.depth_format.is_some() =>
            {
                crate::gpu::PipelineKey::effect(key.view)
            }
            EffectPsoPassKind::OpaqueComposite => {
                let Some(target) = crate::gpu::PipelineKey::effect(key.view) else {
                    return Unsupported;
                };
                if key.variant > 1 {
                    hook = crate::gpu::cache_lock(&self.recipe_hooks)
                        .get(&key.variant)
                        .cloned();
                    if hook.is_none() {
                        return Unsupported;
                    }
                }
                Some(target)
            }
            EffectPsoPassKind::Compute
                if key.variant <= ocean::OceanCompute::ENTRIES.len() as u64 =>
            {
                None
            }
            _ => return Unsupported,
        };
        let live = self.device.gpu.is_some();
        let current = self
            .device
            .gpu
            .as_ref()
            .map(|gpu| &gpu.cache)
            .or(self.device.prepared.as_ref());
        if let Some(cache) = current {
            if cache.device != *ctx.device {
                self.reset_device_state();
            } else if match target {
                Some(target) => {
                    cache.resident(target, river, reactive, msaa_depth_bias, hook.as_ref())
                }
                None if key.variant == FOAM => live || cache.foam.is_some(),
                None => cache
                    .ocean_compute
                    .as_ref()
                    .is_some_and(|o| o.resident((key.variant - FFT_START) as usize)),
            } {
                return Resident { cache_hit: true };
            }
        }
        if !ctx.allow_dispatch {
            return Pending;
        }
        let device = ctx.device.into();
        // Compute prewarming also constructs the shared surface pipeline layout.
        let admitted = if reactive {
            target
                .map(|target| gpu::admit_reactive(device, target, river))
                .unwrap_or(Ok(()))
        } else {
            gpu::admit_surface(device, target, river)
        };
        if admitted.is_err()
            || target.is_none()
                && (if key.variant == FOAM {
                    foam::admit(device)
                } else {
                    ocean::admit(device)
                })
                .is_err()
        {
            return Unsupported;
        }
        let cache = match &mut self.device.gpu {
            Some(gpu) => &mut gpu.cache,
            None => self.device.prepared.get_or_insert_with(|| {
                gpu::WaterPipelineCache::new(ctx.device, ctx.pipeline_cache, layout)
            }),
        };
        match target {
            Some(_) => {
                cache.pipeline(
                    ctx.device,
                    key.view,
                    river,
                    reactive,
                    msaa_depth_bias,
                    hook.as_ref(),
                );
            }
            None if key.variant == FOAM => {
                cache.foam = Some(foam::FoamCompute::new(ctx.device, ctx.pipeline_cache))
            }
            None => cache
                .ocean_compute
                .get_or_insert_with(|| ocean::OceanCompute::new(ctx.device))
                .ensure(
                    ctx.device,
                    ctx.pipeline_cache,
                    (key.variant - FFT_START) as usize,
                ),
        }
        Resident { cache_hit: false }
    }
}
