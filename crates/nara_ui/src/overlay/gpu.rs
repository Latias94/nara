use super::*;
use fret_render::ColorTransfer;

#[derive(Clone, Copy)]
pub(super) struct RenderAdmission {
    pub(super) key: PassTargetKey,
    pub(super) budget: super::FretBudget,
    pub(super) settings: crate::UiTextRenderSettings,
    pub(super) attachment_size: [u32; 2],
    pub(super) viewport: [f32; 6],
    pub(super) surface: UiSurface,
    pub(super) metrics: ViewportMetrics,
    pub(super) custom_projection: bool,
    pub(super) stamp: RenderPresentationStamp,
    pub(super) elapsed: f32,
}

impl RenderAdmission {
    // Warmup takes the run mode but has no PrepareConfig. World Auto runs
    // always use the distance field selected for this prepare.
    pub(super) fn prewarm_mode(
        self,
        mode: fret_render::TextRenderMode,
    ) -> fret_render::TextRenderMode {
        use fret_render::TextRenderMode;
        if mode == TextRenderMode::Auto && matches!(self.surface, UiSurface::WorldSpace3D { .. }) {
            match self.settings.distance_field {
                crate::DistanceFieldMode::Mtsdf => TextRenderMode::Mtsdf,
                _ => TextRenderMode::Sdf,
            }
        } else {
            mode
        }
    }

    pub(super) fn config(
        self,
        fonts: &dyn fret_render::FontResolver,
    ) -> fret_wgpu::PrepareConfig<'_> {
        fret_wgpu::PrepareConfig::new()
            .with_fonts(fonts)
            .with_budget_preset(self.budget.preset)
            .with_distance_field_mode(self.settings.distance_field)
            .with_attachment_extent(self.attachment_size)
    }

    pub(super) fn allows_backdrop(self, renderer: &WgpuUiRenderer) -> bool {
        let backdrop = renderer.backdrop_capabilities();
        backdrop.supports_pass(self.key, self.attachment_size, self.viewport)
            && (!self.custom_projection || backdrop.supports_custom_projection)
    }

    pub(super) fn configure_state(self, state: &mut UiPassState) {
        let (encoding, display, white) = output_transfers(
            self.surface,
            self.key.color_format(),
            self.settings.coverage,
        );
        state.set_target_encoding(encoding);
        state.set_glyph_display_transfer(display);
        state.set_hdr_white_scale(white);
    }
}

pub(super) fn output_transfers(
    surface: UiSurface,
    format: wgpu::TextureFormat,
    coverage: crate::UiGlyphCoveragePolicy,
) -> (ColorTransfer, ColorTransfer, f32) {
    let white = coverage.hdr_white_scale;
    let white = if white.is_finite() && white > 0.0 {
        white
    } else {
        1.0
    };
    match surface {
        // The consumer applies display compensation and HDR white on composition.
        UiSurface::Offscreen { .. } => (ColorTransfer::Linear, ColorTransfer::Linear, 1.0),
        UiSurface::WorldSpace3D { .. } => (
            ColorTransfer::Linear,
            coverage.world_display_transfer,
            white,
        ),
        UiSurface::ScreenOverlay { .. } => {
            let encoding = match format {
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => {
                    ColorTransfer::Srgb
                }
                _ => ColorTransfer::Linear,
            };
            (encoding, coverage.screen_display_transfer, white)
        }
    }
}

pub(super) fn release_peer_pins(
    states: &mut Vec<UiPassState>,
    wakes: &mut GlyphWakes,
    slot: usize,
) {
    states.truncate(slot + 1);
    wakes.retain_slots(states.len());
    // Earlier draws already transferred their recorded leases to the encoder.
    for peer in &mut states[..slot] {
        peer.purge_vram();
    }
}

impl SurfaceGpu {
    pub(super) fn sync_renderer(
        &mut self,
        context: &GpuContext,
        budget: FretBudget,
        settings: UiTextRenderSettings,
    ) -> Result<(), WgpuRenderError> {
        // wgpu handles can have equal local IDs across independent instances.
        if self.epoch != context.epoch() {
            *self = Self::new(context, budget, settings)?;
        } else {
            self.apply_settings(settings, budget);
        }
        Ok(())
    }

    pub(super) fn apply_settings(&mut self, settings: UiTextRenderSettings, budget: FretBudget) {
        let budget_changed = self.budget != budget;
        if budget_changed {
            self.budget = budget;
        }
        if self.applied_settings.world_density != settings.world_density {
            self.density = Default::default();
        }
        if budget_changed || self.applied_settings != settings {
            let shrinking = settings.atlas_budget.max_bytes
                < self.applied_settings.atlas_budget.max_bytes
                || settings.atlas_budget.max_pages < self.applied_settings.atlas_budget.max_pages;
            if shrinking || budget_changed {
                // Re-admit cached draws after a policy change. Recorded draws keep
                // their own leases when prepared pins are dropped before trimming.
                for state in &mut self.states {
                    state.purge_vram();
                }
            }
            apply_renderer_policy(&self.device, &mut self.renderer, settings, self.budget);
            if budget_changed
                || self.applied_settings.distance_field != settings.distance_field
                || self.applied_settings.atlas_budget != settings.atlas_budget
            {
                self.prewarm = None;
            }
            self.wakes.reset_stalls();
            self.applied_settings = settings;
            if shrinking {
                self.renderer.reclaim_unused_glyph_pages();
                self.residency_generation = glyphs::next_residency_generation();
            }
        }
    }

    pub(super) fn retire_unused_pass_states(&mut self, target: Option<RenderTarget>) {
        if let Some(target) = target {
            if self.prepared_targets == 0 {
                self.target_slots.retain(|(entry, _)| *entry != target);
            } else if let Some((_, slots)) = self
                .target_slots
                .iter_mut()
                .find(|(entry, _)| *entry == target)
            {
                *slots = self.prepared_targets;
            } else {
                self.target_slots.push((target, self.prepared_targets));
            }
        }
        self.trim_pass_states();
    }

    pub(super) fn trim_pass_states(&mut self) {
        let retained = self
            .target_slots
            .iter()
            .map(|&(_, slots)| slots)
            .max()
            .unwrap_or(0);
        if self.states.len() > retained {
            self.wakes.reset_stalls();
        }
        self.states.truncate(retained);
        self.residency.truncate(retained);
        self.wakes.retain_slots(retained);
    }

    pub(super) fn retire_target_pass_states(&mut self, target: RenderTarget) {
        self.target_slots.retain(|(entry, _)| *entry != target);
        self.trim_pass_states();
    }

    pub(super) fn new(
        context: &GpuContext,
        budget: FretBudget,
        settings: UiTextRenderSettings,
    ) -> Result<Self, WgpuRenderError> {
        let mut renderer = budget.create_renderer(context.device(), context.adapter())?;
        apply_renderer_policy(context.device(), &mut renderer, settings, budget);
        Ok(Self {
            epoch: context.epoch(),
            residency_generation: glyphs::next_residency_generation(),
            device: context.device().clone(),
            renderer,
            budget,
            applied_settings: settings,
            density: Default::default(),
            wakes: Default::default(),
            prewarm: None,
            states: Vec::new(),
            residency: Vec::new(),
            prepared_targets: 0,
            target_slots: Vec::new(),
            resources: RenderResources::default(),
            backdrop_fallback: BackdropFallback::default(),
            deferred: Default::default(),
        })
    }
}

#[derive(Default)]
pub(super) struct BackdropFallback {
    source: Option<DrawListCacheKey>,
    without_blur: Option<DrawList>,
}

impl BackdropFallback {
    pub(super) fn draw_list<'a>(
        &'a mut self,
        source: &'a DrawList,
        allow_backdrop: bool,
    ) -> &'a DrawList {
        if allow_backdrop {
            return source;
        }
        let key = source.cache_key();
        if self.source != Some(key) {
            self.source = Some(key);
            // Keep the source's side tables and draw order. A zero-opacity blur is skipped by Fret.
            self.without_blur = source.commands().iter().any(|command| {
                matches!(command, DrawCmd::BackdropBlur { opacity, .. } if *opacity > 0.0)
            }).then(|| {
                let mut list = source.clone();
                for command in list.commands_mut() {
                    if let DrawCmd::BackdropBlur { opacity, .. } = command {
                        *opacity = 0.0;
                    }
                }
                list
            });
        }
        self.without_blur.as_ref().unwrap_or(source)
    }
}

impl FretOverlay {
    pub(super) fn draw(
        &mut self,
        context: &mut RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let window = context.frame.presentation_window();
        let resolution = self.layout_resolution(context.frame);
        let stamp = context.frame.presentation_stamp();
        let view = context.active_view().copied();
        if matches!(self.kind, OverlayKind::World)
            && let Some(view) = view
            && !self.prepared_views.is_empty()
            && !self.prepared_views.contains(&view)
        {
            // A host may execute a later target without calling prepare for it.
            self.prepared_views.push(view);
        }
        let budget = self.render_budget(context.gpu_context());
        let mut redraw = false;
        let mut surfaces = self.surfaces.borrow_mut();
        self.kind
            .draw_order(&surfaces, view.as_ref(), &mut self.order);
        for entry in &self.order {
            let id = entry.ui;
            let Some(surface) = surfaces.get_mut(&id) else {
                continue;
            };
            let mut density = self
                .gpu
                .get(&id)
                .filter(|gpu| {
                    gpu.epoch == context.epoch
                        && gpu.applied_settings.world_density == surface.text_settings.world_density
                })
                .map(|gpu| gpu.density)
                .unwrap_or_default();
            let (mode, draw) = if let Some(view) = view
                && matches!(surface.mode, UiSurfaceMode::WorldSpace3d { .. })
            {
                let (raster_scale, wake) =
                    density.for_panel(surface, &self.prepared_views, context.frame);
                redraw |= wake;
                let key = WorldProjectionKey {
                    raster: OverlayKind::raster(context, &view),
                    raster_scale: raster_scale.to_bits(),
                    mode: surface.mode,
                    view,
                    #[cfg(feature = "world-ui")]
                    billboard: surface.world.billboard,
                    depth: context.view_depth().is_some(),
                };
                if let Some(cached) = self.projected.get(&id).filter(|c| c.key == key) {
                    (cached.mode, cached.draw)
                } else {
                    let mode = density::panel_mode(surface, &view);
                    let draw = self.kind.project(mode, context, raster_scale, None)?;
                    self.projected
                        .insert(id, WorldProjection { key, mode, draw });
                    (mode, draw)
                }
            } else {
                if !Self::targets_frame(surface, context.frame, self.primary) {
                    continue;
                }
                (
                    surface.mode,
                    self.kind.project(surface.mode, context, 1.0, resolution)?,
                )
            };
            let Some(draw) = draw else { continue };
            self.touched.push(id);
            let settings = surface.render_settings();
            let before = native_counts(context.device);
            let gpu = match self.gpu.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(SurfaceGpu::new(context.gpu_context(), budget, settings)?)
                }
            };
            gpu.sync_renderer(context.gpu_context(), budget, settings)?;
            gpu.density = density;
            if std::mem::take(&mut surface.reclaim_glyph_atlas) {
                gpu.prewarm = None;
                gpu.wakes.reset_stalls();
                gpu.renderer.reclaim_unused_glyph_pages();
                gpu.residency_generation = glyphs::next_residency_generation();
            }
            let elapsed = context
                .frame
                .captured_time()
                .map_or(0.0, |time| time.real().delta_seconds());
            let format = context.target.format;
            let depth_format = context
                .view_depth()
                .filter(|_| draw.depth)
                .map(|depth| depth.format);
            let mut key = PassTargetKey::new(format);
            if let Some(depth_format) = depth_format {
                key = key
                    .with_depth_format(depth_format)
                    .with_depth_compare(wgpu::CompareFunction::GreaterEqual);
            }
            let key = key
                .with_sample_count(context.target.view.texture().sample_count(), &gpu.renderer)
                .map_err(validation)?;
            let prepare_layout =
                gpu.prepared_targets == 0 || matches!(self.kind, OverlayKind::Screen);
            let attachment_size = [context.target.extent.width, context.target.extent.height];
            let scissor = draw.view.map_or(
                [0, 0, attachment_size[0], attachment_size[1]],
                |(viewport, _)| {
                    [
                        viewport.physical_x,
                        viewport.physical_y,
                        viewport.physical_width,
                        viewport.physical_height,
                    ]
                },
            );
            let [x, y, width, height] = scissor.map(|value| value as f32);
            let viewport = [x, y, width, height, 0.0, 1.0];
            let admission = RenderAdmission {
                settings,
                budget: gpu.budget,
                key,
                attachment_size,
                viewport,
                surface: draw.surface,
                metrics: draw.metrics(surface.safe_area_mode),
                custom_projection: draw.view.is_some(),
                stamp,
                elapsed,
            };
            gpu.update_resources(context, admission, surface, prepare_layout)?;
            gpu.bind_frames(context, &mut surface.document)?;
            if prepare_layout {
                surface
                    .document
                    .prepare_render_frame(
                        admission.metrics,
                        admission.surface,
                        admission.elapsed,
                        admission.stamp,
                    )
                    .map_err(validation)?;
            }
            // A submission can record several views of this layout before the queue submits.
            let slot = gpu.prepared_targets;
            if slot == gpu.states.len() {
                gpu.states.push(gpu.renderer.create_pass_state());
            }
            let state = &mut gpu.states[slot];
            admission.configure_state(state);
            let deferred = !atlas::drawable(settings);
            if !deferred
                && slot == 0
                && let Some(queue) = self.prewarm_queue.as_ref()
            {
                let has_more = queue.step_surface(
                    id,
                    gpu.residency_generation,
                    &mut surface.document,
                    &mut gpu.renderer,
                    context.queue,
                    admission,
                );
                redraw |= has_more;
            }
            let list = gpu.backdrop_fallback.draw_list(
                surface.document.draw_list(),
                admission.allows_backdrop(&gpu.renderer),
            );
            let fonts = surface.document.fonts();
            if !deferred
                && slot == 0
                && let Some(batch) = surface.prewarm_batch
            {
                let cursor = gpu.prewarm.get_or_insert_with(|| PrewarmCursor::new(list));
                let quota = glyphs::GlyphQuota::override_for(&mut gpu.renderer, settings, batch);
                let result = cursor.visit(list, batch, |matrix, mode, glyphs| {
                    let progress = quota
                        .renderer
                        .prewarm_glyphs(
                            context.queue,
                            fret_wgpu::GlyphPrewarmRequest::new(
                                list.font_scope(),
                                (draw.surface, matrix.to_cols_array_2d()),
                                glyphs,
                                fret_render::GlyphRunSource::Text {
                                    start: 0,
                                    count: glyphs.len() as u32,
                                },
                            )
                            .with_render_mode(admission.prewarm_mode(mode))
                            .with_budget({
                                let mut budget = fret_wgpu::GlyphPrewarmBudget::default();
                                budget.max_new_glyphs = batch.get();
                                budget
                            }),
                            fonts,
                        )
                        .map_err(validation)?;
                    if progress.pressure == GlyphAtlasPressure::BudgetExhausted {
                        return Err(validation(
                            "Glyph prewarm exhausted the surface atlas budget",
                        ));
                    }
                    Ok(())
                });
                match result {
                    Ok(true) => redraw = true,
                    done => {
                        if let Err(error) = done {
                            tracing::warn!(?id, %error, "Skipping optional glyph prewarm");
                        }
                        surface.prewarm_batch = None;
                        gpu.prewarm = None;
                    }
                }
            }
            let prepare =
                |renderer: &mut WgpuUiRenderer, state: &mut UiPassState, list: &DrawList| {
                    renderer.prepare_with(
                        state,
                        context.queue,
                        list,
                        key,
                        draw.surface,
                        admission.config(fonts),
                    )
                };
            // Overlay surfaces and views share the graph's remaining submission
            // budget. Restore the host limits even on a rejected preparation.
            let pass_budget = gpu.budget.for_pass(context.remaining_attachment_bytes());
            gpu.renderer
                .set_gpu_admission_limits(pass_budget.admission_limits(context.device));
            let stats = prepare(
                &mut gpu.renderer,
                state,
                if deferred {
                    gpu.deferred.without_text(list)
                } else {
                    list
                },
            );
            gpu.renderer
                .set_gpu_admission_limits(gpu.budget.admission_limits(context.device));
            let stats = stats.map_err(validation)?;
            let pressure = state.glyph_atlas_pressure();
            let has_deferred = state.has_deferred_glyphs() || state.has_budget_dropped_glyphs();
            if stats.draw_calls > 0 {
                let texture = context
                    .overlay_backdrop()
                    .unwrap_or(context.target)
                    .view
                    .texture();
                let backdrop = if state.backdrop_count() > 0
                    && texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
                    && texture.dimension() == wgpu::TextureDimension::D2
                    && texture.sample_count() == 1
                    && texture.size()
                        == (wgpu::Extent3d {
                            width: attachment_size[0],
                            height: attachment_size[1],
                            depth_or_array_layers: 1,
                        })
                    && texture.format().remove_srgb_suffix() == format.remove_srgb_suffix()
                {
                    BackdropSource::Copy(texture)
                } else {
                    BackdropSource::Clear(wgpu::Color::TRANSPARENT)
                };
                // Note: external `fret-wgpu` layer prepasses (backdrop blur, isolated layers)
                // encode directly onto the raw command encoder and are currently outside
                // `PassBoundary` timestamp attribution; the final composite pass below is timed.
                gpu.renderer
                    .prepare_layers_with(
                        state,
                        context.encoder,
                        fret_wgpu::LayerPrepassConfig::new(attachment_size, backdrop)
                            .with_viewport_and_scissor(viewport, scissor),
                    )
                    .map_err(validation)?;
                context
                    .charge_attachment_bytes(state.last_stats().peak_offscreen_attachment_bytes)?;
                let mut pass = if draw.depth {
                    context
                        .begin_color_pass_with_view_depth("fret.world", wgpu::LoadOp::Load)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "Fret world UI requires view depth",
                        ))?
                } else {
                    context.begin_color_pass("fret.ui", wgpu::LoadOp::Load)
                };
                pass.insert_debug_marker(if draw.depth {
                    "fret.ui.world"
                } else {
                    "fret.ui.screen"
                });
                if let Some((_, projection)) = draw.view {
                    pass.set_viewport(x, y, width, height, 0.0, 1.0);
                    let [left, top, width, height] = scissor;
                    pass.set_scissor_rect(left, top, width, height);
                    let mut pass = UiRenderPass::new(&mut pass, attachment_size)
                        .with_viewport(viewport)
                        .with_scissor(scissor);
                    gpu.renderer
                        .render_with_projection(state, &mut pass, projection)
                        .map_err(validation)?;
                } else {
                    let mut pass = UiRenderPass::new(&mut pass, attachment_size);
                    gpu.renderer
                        .render_screen(state, &mut pass)
                        .map_err(validation)?;
                }
            }
            let final_stats = if stats.draw_calls > 0 {
                state.last_stats()
            } else {
                stats
            };
            let bytes = final_stats
                .peak_offscreen_attachment_bytes
                .saturating_add(final_stats.private_atlas_bytes)
                .saturating_add(if slot == 0 {
                    final_stats.atlas_bytes
                } else {
                    0
                });
            let ledger = context.gpu_context().callbacks();
            if slot == gpu.residency.len() {
                gpu.residency.push(ledger.track_residency(bytes));
            } else if gpu.residency[slot].bytes() != bytes {
                gpu.residency[slot] = ledger.track_residency(bytes);
            }
            context.retain_for_submission(gpu.residency[slot].clone());
            // Recreating the same peer slots each frame is not forward progress.
            let retry = gpu.wakes.retry(
                slot,
                gpu.states.len() - 1,
                list.cache_key(),
                pressure,
                final_stats,
            );
            if pressure == GlyphAtlasPressure::PinnedByPeer {
                release_peer_pins(&mut gpu.states, &mut gpu.wakes, slot);
            }
            if pressure == GlyphAtlasPressure::AwaitingSubmit
                || (pressure == GlyphAtlasPressure::PinnedByPeer && slot > 0 && retry)
            {
                gpu.wakes.after_submit(context);
            } else {
                redraw |= retry;
            }
            context.record_ui_draws(final_stats.draw_calls as usize);
            let after = native_counts(context.device);
            let view_work = UiFrameWork {
                new_buffers: (after.0 - before.0).max(0),
                new_textures: (after.1 - before.1).max(0),
                instance_upload_bytes: final_stats.instance_upload_bytes,
                atlas_upload_bytes: final_stats.atlas_upload_bytes,
                draw_calls: final_stats.draw_calls,
                glyphs: list.glyphs().len(),
                atlas_rasterizations: final_stats.atlas_rasterizations,
                atlas_pages: final_stats.atlas_pages + final_stats.private_atlas_pages,
                atlas_bytes: final_stats.atlas_bytes + final_stats.private_atlas_bytes,
                glyph_evictions: final_stats.glyph_evictions,
                reclaimed_tiles: final_stats.reclaimed_tiles,
                deferred_glyph_rasters: final_stats.deferred_glyph_rasters,
                has_deferred_glyphs: deferred || has_deferred,
                glyph_atlas_pressure: if deferred {
                    crate::UiGlyphAtlasPressure::BudgetExhausted
                } else {
                    pressure.into()
                },
            };
            if slot == 0 {
                surface.work = view_work;
            } else {
                surface.work.accumulate(view_work);
            }
            gpu.prepared_targets += 1;
            if view.is_some() || window.is_some() || cfg!(feature = "ui-inspect") {
                self.recorded.push(RecordedSurface {
                    binding_generation: surface.binding_generation,
                    layout_revision: surface.document.settled_layout_revision(),
                    id,
                    target: window.map_or_else(
                        || context.frame.target().logical_id(),
                        |window| RenderTarget::Window(window.id),
                    ),
                    stamp,
                    work: view_work,
                    world: view.map(|view| WorldUiPresentation {
                        painter_depth: entry.distance,
                        view,
                        mode,
                        work: view_work,
                        layout_revision: surface.document.settled_layout_revision(),
                    }),
                    world_input_revision: surface.world_input_revision,
                });
            }
        }
        drop(surfaces);
        if redraw && let Some(waker) = context.gpu_context().callbacks().redraw_waker() {
            waker.wake();
        }
        Ok(())
    }
}

fn native_counts(device: &wgpu::Device) -> (isize, isize) {
    let counters = device.get_internal_counters().hal;
    (counters.buffers.read(), counters.textures.read())
}
