//! Select validated materials and choose resident fallback passes.

use super::*;

impl Pipelines {
    pub(in crate::gpu::pipeline) fn covers_draw(
        &self,
        entity: MaterialId,
        scene_color: bool,
        recorded: &HashSet<PassPipeline>,
    ) -> bool {
        self.promotions
            .get(&entity)
            .and_then(|s| s.promotion.active.as_ref())
            .is_some_and(|active| {
                active.material.options().uses_scene_color == scene_color
                    && active.pipelines.covers(
                        active.material.shader(),
                        recorded,
                        active.material.shader_asset().is_some(),
                        self,
                    )
            })
    }

    pub(in crate::gpu) fn select_groups(
        &mut self,
        requests: &MaterialRequests,
        selection: &mut Arc<MaterialSelection>,
        scene: &crate::gpu::scene::Scene,
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        frame: u64,
    ) -> HashSet<PipelineKey> {
        self.material_selection = None;
        let current = Arc::make_mut(selection);
        current.static_shadow_key = 0;
        let selected_materials = &mut current.materials;
        selected_materials.clear();
        let mut fallback = HashSet::new();
        let mut resources = ResourceResults::new();
        for (entity, request) in &requests.by_material {
            let mut state = self.promotions.remove(entity).unwrap_or_default();
            state.uses_tier2 = request.uses_tier2;
            let mut prepared = |material: &ShaderMaterial3d| {
                let key = Arc::new(PreparedResourceKey::new(material));
                resources
                    .entry(Arc::clone(&key))
                    .or_insert_with(|| {
                        PreparedResources::prepare(context, images, material, key, frame)
                            .map(Arc::new)
                    })
                    .clone()
            };
            state.waiting_resources = false;
            let candidate = match scene.instances.blocked_shader(entity) {
                Some(Some(error)) => Poll::Ready(Err(error.clone())),
                Some(None) => {
                    state.waiting_resources = true;
                    Poll::Pending
                }
                None => self.candidate(request, &mut state, &mut prepared, frame),
            };
            let mut previous_route = None;
            if let Poll::Ready(Ok(next)) = &candidate
                && let Some(active) = &state.promotion.active
                && next.material.options().uses_scene_color
                    != active.material.options().uses_scene_color
            {
                previous_route = Some(active.clone());
                self.wake_redraw();
            }
            state.promotion.apply(candidate);
            if let Some(mut selected) = state
                .promotion
                .active
                .iter()
                .chain(&previous_route)
                .find(|active| active.material.options().uses_scene_color == request.scene_color)
                .cloned()
            {
                match self.material_group(
                    GroupShader::for_material(&selected.material),
                    &request.recorded,
                    Some(&selected.pipelines),
                    frame,
                ) {
                    Poll::Ready(Ok(group)) => {
                        selected.pipelines = group;
                        if let Some(active) = &mut state.promotion.active
                            && active.material.material_gen() == selected.material.material_gen()
                        {
                            active.pipelines = Arc::clone(&selected.pipelines);
                        }
                        // Promotion retains the validated base. Replay this draw's current
                        // parameters even when a candidate was rejected or is still pending.
                        let material = scene.instances.materials.get(request.material_slot);
                        if let Some(animated) = material.apply_parameters(&selected.material) {
                            selected.material = animated;
                        }
                        selected
                            .resources
                            .keep_alive(context, images, &selected.material, frame);
                        // Only the validated choice reaches the shadow pass. Pending requests
                        // retain the last good silhouette, and stock fallback has no entry.
                        if request.static_shadow {
                            let mut key = DefaultHasher::new();
                            entity.hash(&mut key);
                            selected.material.digest().hash(&mut key);
                            selected.material.uniform_data().hash(&mut key);
                            selected.resources.hash_shadow_resources(&mut key);
                            current.static_shadow_key ^= key.finish();
                        }
                        selected_materials.insert(entity.clone(), selected);
                    }
                    Poll::Ready(Err(error)) => {
                        state.promotion.rejection.get_or_insert(error);
                    }
                    Poll::Pending => {}
                }
            }
            if !selected_materials.contains_key(entity) {
                if let Some(active) = &state.promotion.active {
                    active
                        .resources
                        .keep_alive(context, images, &active.material, frame);
                }
                // Resource uploads and live parameter validation can still reject an otherwise
                // resident group. Only prepare the recorded route when no last-good covers it.
                let stock = MaterialPipelineKey::stock(
                    request.material.options().tier,
                    true,
                    request.uses_tier2,
                );
                for &pass in &request.recorded {
                    let key = stock.clone().physical(pass);
                    fallback.insert(key);
                }
            }
            self.promotions.insert(entity.clone(), state);
        }
        self.material_selection = Some(Arc::clone(selection));
        fallback
    }

    pub(super) fn selected_material(&self, entity: &MaterialId) -> Option<&ValidatedMaterial> {
        self.material_selection.as_ref()?.materials.get(entity)
    }

    pub(super) fn candidate(
        &mut self,
        request: &MaterialRequest,
        state: &mut MaterialState,
        prepare: &mut impl FnMut(&ShaderMaterial3d) -> GpuResult<Arc<PreparedResources>>,
        frame: u64,
    ) -> Poll<GpuResult<ValidatedMaterial>> {
        let requested = &request.material;
        let active = state.promotion.active.as_ref();
        let last_good = active.filter(|_| request.reload_failed);
        let generation = (requested.material_gen(), last_good.is_some());
        if let Some((rejected, error)) = &state.resource_error
            && *rejected == generation
        {
            return Poll::Ready(Err(error.clone()));
        }
        state.resource_error = None;
        let mut remember = |error: WgpuRenderError| {
            state.resource_error = Some((generation, error.clone()));
            error
        };
        let mut invalid = |message| remember(WgpuRenderError::Validation(message));
        let rebound;
        let material = if let Some(last_good) = last_good {
            rebound = last_good
                .material
                .with_resources_from(requested)
                .map_err(|e| invalid(e.to_string()))?;
            if last_good
                .resources
                .matches(rebound.resource_layout(), &rebound)
                && last_good.material.uniform_data() == rebound.uniform_data()
            {
                return Poll::Pending;
            }
            &rebound
        } else {
            requested
        };
        material
            .validate_live_parameters()
            .map_err(|e| invalid(e.to_string()))?;
        let shader = GroupShader::for_material(material);
        #[cfg(not(target_family = "wasm"))]
        let shader = if last_good.is_none()
            && (request.shader_reloaded
                || material.shader_asset().is_some()
                    && active.is_some_and(|active| active.material.digest() != material.digest()))
        {
            GroupShader::NativeReplacement(material.shared_shader())
        } else {
            shader
        };
        let passes = if last_good.is_some() {
            &request.recorded
        } else {
            &request.candidate
        };
        let pipelines = std::task::ready!(self.material_group(
            shader,
            passes,
            active.map(|active| &active.pipelines),
            frame
        ))?;
        let resources = match active.filter(|active| {
            active
                .resources
                .matches(material.resource_layout(), material)
        }) {
            Some(active) => Arc::clone(&active.resources),
            None => match resource_readiness(prepare(material)) {
                Poll::Ready(Ok(resources)) => resources,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(remember(error))),
                Poll::Pending => {
                    state.waiting_resources = true;
                    self.wake_redraw();
                    return Poll::Pending;
                }
            },
        };
        Poll::Ready(Ok(ValidatedMaterial {
            material: material.clone(),
            resources,
            pipelines,
        }))
    }

    pub(in crate::gpu) fn rejections(
        &self,
    ) -> impl Iterator<Item = (Entity, &WgpuRenderError)> + '_ {
        self.promotions
            .iter()
            .filter_map(|(entity, state)| Some((entity.0, state.promotion.rejection.as_ref()?)))
    }

    pub(in crate::gpu) fn rejection(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.rejections()
            .find_map(|(id, e)| (id == entity).then_some(e))
    }

    pub(in crate::gpu) fn selected_resources(
        &self,
        entity: &MaterialId,
    ) -> Option<&PreparedResources> {
        Some(&self.selected_material(entity)?.resources)
    }

    pub(in crate::gpu) fn selected_parameters(&self, entity: &MaterialId) -> Option<&Arc<[u8]>> {
        self.selected_material(entity)?.material.uniform_data()
    }

    pub(in crate::gpu) fn motion_material(&self, entity: &MaterialId) -> Option<MotionMaterial> {
        let selected = self.selected_material(entity)?;
        selected
            .material
            .shader()
            .hooks()
            .vertex_displace
            .then(|| MotionMaterial {
                shader: selected.material.digest(),
                resources: Arc::clone(selected.resources.key()),
                parameters: selected
                    .material
                    .shader()
                    .previous_parameters_binding()
                    .and_then(|_| selected.material.uniform_data().cloned()),
            })
    }

    pub(in crate::gpu) fn lod_material_ready(
        &self,
        id: &MaterialId,
        requested: &ShaderMaterial3d,
    ) -> bool {
        self.selected_material(id).is_some_and(|active| {
            active.material.digest() == requested.digest()
                && active.material.resource_digest() == requested.resource_digest()
                && active.material.uniform_data() == requested.uniform_data()
        })
    }

    pub(in crate::gpu) fn frame_material(
        &self,
        entity: &MaterialId,
        requested: &ShaderMaterial3d,
    ) -> FrameMaterial {
        self.selected_material(entity).map_or(
            FrameMaterial::Fallback(self.fallback_tier(entity, requested.options().tier)),
            |active| FrameMaterial::requested(entity, &active.material),
        )
    }

    pub(super) fn fallback_tier(
        &self,
        entity: &MaterialId,
        tier: MaterialLayoutTier,
    ) -> MaterialLayoutTier {
        if tier == MaterialLayoutTier::FullPbr
            && self
                .promotions
                .get(entity)
                .is_some_and(|state| !state.uses_tier2)
        {
            MaterialLayoutTier::LeanPbr
        } else {
            tier
        }
    }

    pub(in crate::gpu) fn draw(
        &mut self,
        kind: PassPipeline,
        entity: &MaterialId,
        (requested_tier, custom, bindless): (MaterialLayoutTier, bool, bool),
        frame: u64,
    ) -> GpuResult<DrawPipeline> {
        let mut tier = requested_tier;
        let uses_tier2 = if custom {
            self.promotions
                .get(entity)
                .is_some_and(|state| state.uses_tier2)
        } else {
            tier == MaterialLayoutTier::FullPbr
        };
        let kind = kind.specialized(self.view_specialization.for_mesh(uses_tier2));
        if custom && let Some(active) = self.selected_material(entity) {
            tier = active.material.options().tier;
            if kind.uses_hooks(active.material.shader()) {
                let (pipeline, layout) = active
                    .pipelines
                    .passes
                    .get(&kind.for_tier(tier))
                    .required("a 3D draw pass was missing from its validated material group")?;
                return Ok(DrawPipeline {
                    pipeline: pipeline.clone(),
                    layout: layout.clone(),
                    tier,
                    view: kind.view_key(tier, active.material.shader().view_resources(), false),
                    previous_parameters: previous_parameters(kind, active.material.shader()),
                });
            }
        }
        if custom
            && self.selected_material(entity).is_none()
            && self
                .promotions
                .get(entity)
                .is_none_or(|s| s.promotion.rejection.is_none())
            && !self
                .promotions
                .get(entity)
                .is_some_and(|s| s.waiting_resources)
        {
            self.stats.unexpected_fallback_draws += 1;
        }
        let mut stock = MaterialPipelineKey::stock(tier, custom, uses_tier2);
        stock.bindless = bindless;
        self.stock_draw(kind, stock, frame)
    }

    pub(in crate::gpu) fn transmission(
        &mut self,
        kind: PassPipeline,
        frame: u64,
    ) -> GpuResult<DrawPipeline> {
        let tier = MaterialLayoutTier::FullPbr;
        let kind = kind.specialized(self.view_specialization.for_mesh(true));
        let mut stock = MaterialPipelineKey::stock(tier, false, true);
        stock.transmission = true;
        self.stock_draw(kind, stock, frame)
    }

    pub(super) fn stock_draw(
        &mut self,
        kind: PassPipeline,
        stock: MaterialPipelineKey,
        frame: u64,
    ) -> GpuResult<DrawPipeline> {
        let tier = stock.tier;
        let view = kind.view_key(tier, Default::default(), stock.transmission);
        let (pipeline, layout) = self.stock_pipeline(kind, stock, frame)?;
        Ok(DrawPipeline {
            pipeline,
            layout,
            tier,
            view,
            previous_parameters: None,
        })
    }

    pub(super) fn material_group(
        &mut self,
        source: GroupShader<'_>,
        passes: &HashSet<PassPipeline>,
        active: Option<&Arc<PipelineGroup>>,
        frame: u64,
    ) -> Poll<GpuResult<Arc<PipelineGroup>>> {
        let shader = source.compiled().expect("material group requires a shader");
        let live = !matches!(source, GroupShader::Custom(_));
        if let Some(active) = active.filter(|active| active.covers(shader, passes, live, self)) {
            return Poll::Ready(Ok(Arc::clone(active)));
        }
        let material = MaterialPipelineKey::custom(shader);
        let passes = passes
            .iter()
            .copied()
            .filter(|pass| pass.uses_hooks(shader))
            .map(|pass| pass.for_tier(shader.options().tier))
            .filter(|pass| {
                !pass.speculative() || self.check(*pass, &material, Some(shader)).is_ok()
            });
        // A live group must stay drawable across output changes while a replacement validates.
        let passes = if live {
            let pipelines = &*self;
            passes
                .flat_map(|pass| {
                    pass.mrt_variants().filter(move |&variant| {
                        variant == pass
                            || pipelines
                                .check(variant, &MaterialPipelineKey::custom(shader), Some(shader))
                                .is_ok()
                    })
                })
                .collect()
        } else {
            passes.collect()
        };
        self.ensure_group(
            MaterialPipelineKey::custom(shader),
            source,
            passes,
            active,
            (frame, false),
        )
    }
}
