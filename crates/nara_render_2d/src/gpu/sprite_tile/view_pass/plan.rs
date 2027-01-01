//! Declare the resources and pass order for one captured view.
use super::*;

impl SpriteTilePass {
    pub(super) fn plan_view(
        &self,
        graph: &mut ViewGraph<'_>,
        view: &ExtractedView,
    ) -> Result<(), WgpuRenderError> {
        let target = self
            .active_target
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D target"))?;
        let capture = self
            .captures
            .get(&target)
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D capture"))?;
        if let Some(error) = &capture.geometry_error {
            return Err(error.clone());
        }
        let native = self
            .native
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D device"))?;
        let index = graph.pipeline_view_index();
        let lighting = &capture.view_lighting[index];
        if let Some(canvas) = capture.canvas.get(index) {
            canvas.admit(&native.gpu, graph.format(), lighting.stencil)?;
        } else if lighting.composited() {
            crate::gpu::lighting::Pipelines::admit_composite(
                &native.gpu,
                graph.format(),
                lighting.tier,
                lighting.has_additive,
            )?;
        }
        let plan = lighting.plan_color(graph.format(), view.load, graph.is_isolated(), native);
        let msaa = plan.msaa;
        let previous = graph.scene_color();
        let (load, base_color) = if matches!(view.load, ViewLoadOp::ClearViewport(_)) {
            let cleared = graph.next_version(previous);
            // Isolated cameras rejoin the stack at composition. Their own layer
            // can clear outside the viewport instead of loading a transparent seed.
            let reads = (!graph.is_isolated() && graph.view_index() > 0).then_some(previous);
            graph.add_pass(
                PassId("nara.2d.clear_viewport"),
                CLEAR_VIEWPORT,
                reads.as_slice(),
                &[cleared],
            );
            (true, cleared)
        } else {
            (matches!(plan.load, ViewLoadOp::Load), previous)
        };
        let color = graph.next_version(base_color);
        if !capture.custom_batches[index].is_empty()
            || capture.auxiliary.custom_meshes(index).next().is_some()
        {
            self.planned_pipelines
                .try_borrow_mut()
                .map_err(|_| WgpuRenderError::InvalidTarget("reentrant 2D pipeline planning"))?
                .push((target, index, *view, graph.format()));
        }
        let (draw_color, prior) =
            if let Some((descriptor, intent)) = msaa.scratch(graph.extent(), SOURCE_FORMAT) {
                let scratch = graph.transient(texture::MSAA_COLOR, descriptor);
                if let Some(intent) = intent {
                    graph.set_attachment_intent(scratch, intent)?;
                }
                if let Some(id) = msaa.prefill_pass() {
                    graph.add_pass(id, MSAA_PREFILL, &[base_color], &[scratch]);
                    (graph.next_version(scratch), Some(scratch))
                } else {
                    (scratch, None)
                }
            } else {
                (color, load.then_some(base_color))
            };
        let mut shadows = Vec::new();
        if lighting
            .shadow_grid(view, Some(&graph.device().limits()))
            .is_some()
            && let Some(extent) = capture.shadow_extent
        {
            for (key, descriptor) in texture::SHADOWS
                .into_iter()
                .zip(ShadowGrid::descriptors(extent).into_iter().skip(1))
            {
                let (resource, first) = graph.shared_transient(key.name, key, descriptor)?;
                shadows.push(if first {
                    resource
                } else {
                    graph.next_version(resource)
                });
            }
        }
        if let Some(canvas) = capture.canvas.get(graph.pipeline_view_index()) {
            if canvas.depth > MAX_CANVAS_GROUP_DEPTH {
                return Err(WgpuRenderError::Capacity(
                    "2D canvas subtree exceeds the offscreen depth limit",
                ));
            }
            let descriptor = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(graph.extent(), graph.format())
            };
            let mut writes = vec![draw_color.with_key(texture::SCENE)];
            writes
                .extend((0..canvas.depth).map(|layer| {
                    graph.transient(texture::CANVAS_GROUP.indexed(layer), descriptor)
                }));
            if !canvas.copies.is_empty() {
                writes.push(graph.transient(
                    texture::BACK_BUFFER,
                    PooledTextureDescriptor {
                        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                        ..PooledTextureDescriptor::target(view.viewport.extent(), graph.format())
                    },
                ));
            }
            if let Some(format) = lighting.stencil {
                let stencil = crate::msaa_plan::stencil_descriptor(graph.extent(), format);
                writes.push(graph.transient(texture::STENCIL, stencil));
            }
            writes.extend(shadows);
            graph.add_pass(PassId("nara.2d.canvas"), CANVAS, prior.as_slice(), &writes);
        } else if lighting.composited() {
            let descriptor = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(graph.extent(), SOURCE_FORMAT)
            };
            let layer = graph.transient(texture::LIT, descriptor);
            let mut writes = vec![color];
            writes.extend(shadows);
            graph.add_pass(PassId("nara.2d.sprites"), SPRITE_LAYER, &[], &[layer]);
            let mut reads = vec![layer];
            if lighting.is_mixed() {
                let unlit = graph.transient(texture::UNLIT, descriptor);
                graph.add_pass(PassId("nara.2d.unlit"), UNLIT_LAYER, &[], &[unlit]);
                reads.push(unlit);
            }
            reads.extend(prior);
            graph.add_pass(PassId("nara.2d.lighting"), LIGHTING, &reads, &writes);
        } else {
            let mut writes = vec![draw_color];
            if matches!(msaa, MsaaPlan2d::InlineResolve { .. }) {
                writes.push(color);
            }
            writes.extend(shadows);
            graph.add_pass(
                PassId("nara.2d.sprites"),
                SPRITES,
                prior.as_slice(),
                &writes,
            );
        }
        if let Some(id) = msaa.resolve_pass() {
            graph.add_pass(id, MSAA_RESOLVE, &[draw_color], &[color]);
        }
        graph.set_scene_color(color);
        Ok(())
    }
}
