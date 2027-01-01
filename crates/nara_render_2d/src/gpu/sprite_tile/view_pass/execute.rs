//! Record a planned view step and its presentation data.
use super::*;

impl SpriteTilePass {
    pub(super) fn execute_view(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        if ctx.target.view.texture().sample_count() != 1 {
            return Err(WgpuRenderError::InvalidTarget(
                "2D views require a single-sampled scene attachment",
            ));
        }
        if step == MSAA_PREFILL {
            let scene = pass.read(texture::SCENE)?;
            return self.msaa_pipelines.get(ctx).copy_color_with_allocation(
                ctx,
                (scene.target, scene.allocation_id),
                pass.write(texture::MSAA_COLOR)?.target,
                MSAA_SAMPLES,
                self.frame,
            );
        }
        if step == MSAA_RESOLVE {
            view_msaa::resolve(
                ctx,
                pass.read(texture::MSAA_COLOR)?.target,
                pass.write(texture::SCENE)?.target,
            );
            return Ok(());
        }
        let index = ctx
            .frame
            .views()
            .iter()
            .position(|candidate| candidate.id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D view does not belong to this frame",
            ))?;
        let target = ctx.frame.target().logical_id();
        let capture = self
            .captures
            .get_mut(&target)
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D capture"))?;
        let plan = capture.view_lighting[index]
            .color_plan
            .get()
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D color plan"))?;
        let view = &ExtractedView {
            load: plan.load,
            ..*view
        };
        if matches!(step, SPRITES | CANVAS | LIGHTING) {
            let lighting = &capture.view_lighting[index];
            let diagnostic = lighting
                .msaa
                .for_format(ctx.target.format)
                .diagnostic(lighting.lighting_tier());
            capture.raster.push((view.id, diagnostic));
        }
        validate_viewport(view.viewport, ctx.target.extent)?;
        if step == CLEAR_VIEWPORT {
            let ViewLoadOp::ClearViewport(clear_color) = view.load else {
                return Err(WgpuRenderError::InvalidTarget(
                    "2D viewport clear requires ViewLoadOp::ClearViewport",
                ));
            };
            let target = pass.write(texture::SCENE)?.target;
            let preserve_outside = pass.has_read(texture::SCENE);
            return self.msaa_pipelines.get(ctx).clear_viewport_color(
                ctx,
                target,
                view.viewport,
                clear_color,
                preserve_outside,
                self.frame,
            );
        }
        if step == LIGHTING {
            let lighting = &capture.view_lighting[index];
            let snapshot = lighting
                .snapshot
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D lighting was not captured",
                ))?;
            let unlit = lighting
                .is_mixed()
                .then(|| pass.read(texture::UNLIT))
                .transpose()?;
            let lit = pass.read(texture::LIT)?;
            let mut layers = LightingLayers {
                residency: [lit.allocation_id, unlit.and_then(|read| read.allocation_id)],
                lit: lit.target,
                unlit: unlit.map(|read| read.target),
                separate_alpha: lighting.has_additive,
                shadow: None,
            };
            let limits = ctx.device.limits();
            layers.shadow = shadow_views(lighting, view, Some(&limits), pass)?;
            return self.lighting.execute_layers(ctx, view, layers, snapshot);
        }
        let unlit_layer = match step {
            SPRITES | CANVAS => None,
            SPRITE_LAYER => Some(false),
            UNLIT_LAYER => Some(true),
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "unknown 2D render graph step",
                ));
            }
        };
        if !self.prepared_ready {
            // Custom pipelines have been staged. Choose completed candidates
            // and assemble each draw's bindings before opening the first sprite render pass.
            self.prepare_draws(ctx)?;
            self.prepared_ready = true;
        }
        let capture = &self.captures[&target];
        if matches!(step, SPRITES | CANVAS) && capture.view_lighting[index].forward() {
            let lighting = &capture.view_lighting[index];
            let snapshot = lighting
                .snapshot
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D forward lighting was not captured",
                ))?;
            let limits = ctx.device.limits();
            let prepared = self.lighting.prepare_view(
                ctx,
                view,
                snapshot,
                lighting.tier,
                shadow_views(lighting, view, Some(&limits), pass)?,
            )?;
            self.lighting.solve_gi(ctx, view, snapshot, &prepared)?;
            self.bind_draw_lighting(ctx, index, &prepared)?;
        }
        let capture = &self.captures[&target];
        let canvas = capture.canvas.get(index).filter(|_| step == CANVAS);
        let view_draws = self
            .prepared
            .get_mut(index)
            .ok_or(WgpuRenderError::InvalidTarget("2D view was not prepared"))?;
        let view = if unlit_layer.is_some() {
            ExtractedView {
                load: ViewLoadOp::Clear(Color::TRANSPARENT),
                ..*view
            }
        } else {
            *view
        };
        if let Some(canvas) = canvas {
            capture.canvas.build_commands(
                index,
                &view,
                &capture.sprites,
                capture.auxiliary.for_view(index),
                view_draws,
            );
            let native = NativeScene::get(&mut self.native, ctx.gpu_context(), self.frame);
            if !canvas.copies.is_empty() {
                let snapshot = pass.write(texture::BACK_BUFFER)?;
                for draw in view_draws.canvas_commands.color_draws() {
                    let Some(sampler) = capture.canvas.snapshot_sampler(
                        draw.source,
                        &capture.sprites,
                        capture.auxiliary.for_view(index),
                    ) else {
                        continue;
                    };
                    draw.texture = Some(
                        native
                            .textures
                            .bind_view(ctx, snapshot, sampler, self.frame),
                    );
                }
            }
            native
                .canvas
                .get_or_insert_with(|| {
                    CanvasComposite::new(
                        ctx.device,
                        self.frame,
                        &native.textures.layout,
                        native.backend,
                    )
                })
                .record(ctx, pass, &view, canvas, view_draws)?;
        } else {
            let clip = RasterClip {
                scissor: view.viewport.into(),
                stencil: None,
            };
            let native = self
                .native
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget("missing 2D device"))?;
            let msaa = plan.msaa;
            let key = match unlit_layer {
                Some(true) => texture::UNLIT,
                Some(false) => texture::LIT,
                None if msaa == MsaaPlan2d::Off => texture::SCENE,
                None => texture::MSAA_COLOR,
            };
            let resolve = if let MsaaPlan2d::InlineResolve { memoryless } = msaa {
                if memoryless != pass.attachment_eligible_for_memoryless(texture::MSAA_COLOR) {
                    return Err(WgpuRenderError::InvalidTarget(
                        "invalid 2D transient MSAA attachment",
                    ));
                }
                Some(pass.write(texture::SCENE)?.target.view)
            } else {
                None
            };
            draw_list(
                ctx,
                RasterTarget {
                    color: pass.write(key)?.target.view,
                    resolve,
                    backend: native.backend,
                },
                &view,
                view_draws,
                &view_draws.draws,
                unlit_layer,
                clip,
            )?;
            ctx.record_draw_calls(view_draws.draws.len());
            ctx.record_world_instances(
                view_draws
                    .draws
                    .iter()
                    .map(|draw| draw.instances.len())
                    .sum(),
            );
        }
        if capture.capture_picks && step != UNLIT_LAYER {
            if self
                .pick_epoch
                .as_ref()
                .is_none_or(|(epoch, _)| *epoch != ctx.epoch)
            {
                let gpu = ctx.gpu_context().clone();
                self.pick_epoch = Some((ctx.epoch, Arc::new(move || !gpu.is_lost())));
            }
            let (_, live) = self
                .pick_epoch
                .as_ref()
                .expect("recording has a pick epoch");
            let target = self
                .recorded_picks
                .entry(pick_key(ctx.frame))
                .or_insert_with(|| {
                    let mut target = PresentedTarget2d::capture(ctx.frame);
                    target.set_producer_live(Arc::downgrade(live));
                    target
                });
            if let Some(picks) = target.pick_list(view.id) {
                let append = |draws: &[Draw], picks: &mut Vec<PresentedPick2d>| {
                    capture_draw_picks(draws, &capture.sprites, &capture.auxiliary, index, picks);
                };
                if let Some(canvas) = canvas {
                    view_draws
                        .canvas_commands
                        .visit_draws(0, &mut |clip, draws| {
                            let start = picks.geometry.len();
                            append(draws, &mut picks.geometry);
                            if start != picks.geometry.len() {
                                picks.clipped_runs.push((start..picks.geometry.len(), clip));
                            }
                        });
                    if picks
                        .clipped_runs
                        .iter()
                        .any(|(_, clip)| clip.mask.is_some())
                    {
                        picks.masks.extend_from_slice(&canvas.masks);
                    }
                } else {
                    append(&view_draws.draws, &mut picks.geometry);
                }
            }
        }
        Ok(())
    }
}

fn shadow_views<'a>(
    lighting: &ViewLighting,
    view: &ExtractedView,
    limits: Option<&wgpu::Limits>,
    pass: ViewPassResources<'a>,
) -> Result<Option<[nara_render_core::gpu::GraphTexture<'a>; 2]>, WgpuRenderError> {
    if lighting.shadow_grid(view, limits).is_none() {
        return Ok(None);
    }
    Ok(Some([
        pass.write(texture::SHADOWS[0])?,
        pass.write(texture::SHADOWS[1])?,
    ]))
}

fn capture_draw_picks(
    draws: &[Draw],
    sprites: &SpriteBatches,
    meshes: &GeometryQueue,
    view: usize,
    picks: &mut Vec<PresentedPick2d>,
) {
    let mut quads = sprites.picks.as_ref();
    for draw in draws {
        match draw.source {
            DrawSource::Sprite(start) => {
                let end = DrawPosition(start.0, start.1 + draw.instances.len());
                quads = &quads[quads.partition_point(|quad| quad.position < start)..];
                let (visible, rest) =
                    quads.split_at(quads.partition_point(|quad| quad.position < end));
                picks.extend(visible.iter().cloned().map(PresentedPick2d::Quad));
                quads = rest;
            }
            DrawSource::Aux(index) => {
                if let Some(mesh) = meshes.pick(view, index) {
                    picks.push(PresentedPick2d::Mesh(mesh));
                }
            }
        }
    }
}
