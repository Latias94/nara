//! Transparent feature layers, weighted OIT and ordered transmission.

use super::*;

impl ViewPlanner<'_> {
    fn feature_layer(
        &self,
        graph: &mut ViewGraph<'_>,
        (step, name): (ViewStepId, &'static str),
        surfaces: &mut attachments::SurfaceLayers,
        needs: StageNeeds,
        stage_scene_color: Option<GraphTextureHandle>,
        (color, depth): (GraphTextureHandle, GraphTextureHandle),
    ) -> (GraphTextureHandle, GraphTextureHandle, GraphTextureHandle) {
        let Self {
            renderer,
            view,
            batches,
            topology,
            shared_plan,
            shared,
            prior_scene,
            lighting_inputs,
            ..
        } = *self;
        let has_csm = batches.shadows.cascades.is_some();
        let feature_stages = renderer.feature_stages();
        let multisampled = self.multisampled();
        let extent = graph.extent();
        let stage = feature_stage(step).expect("feature step");
        let read_only = step == OPAQUE_COMPOSITE;
        let mut inputs = vec![depth, color];
        if !read_only {
            inputs.extend(stage_scene_color.filter(|_| needs.scene_color));
            let mut prior_depth = None;
            if needs.opaque_depth {
                // Reconcile the preceding layer before taking another depth snapshot.
                // The two copies now have disjoint lifetimes even with fused surfaces.
                surfaces.finish_features(renderer, topology.mrt, graph, depth);
                let (resolve, copy) = if step == BEFORE_TRANSPARENT {
                    (
                        "3d.before_transparent_depth_resolve",
                        "3d.before_transparent_depth_copy",
                    )
                } else {
                    ("3d.feature_depth_resolve", "3d.feature_depth_copy")
                };
                let snapshot = graph.transient(
                    texture::DEPTH_SNAPSHOT,
                    depth_descriptor(extent, MsaaSamples::Off, true),
                );
                let (name, step) = if multisampled {
                    renderer.plan_step(Auxiliary::DepthResolve);
                    (resolve, DEPTH_RESOLVE)
                } else {
                    (copy, DEPTH_COPY)
                };
                graph.add_pass(
                    PassId(name),
                    step,
                    &[depth],
                    &[snapshot.with_key(texture::DEPTH)],
                );
                inputs.push(snapshot);
                prior_depth = Some(snapshot);
            }
            surfaces.before_feature(graph, depth, prior_depth);
        }
        let color = graph.next_version(color);
        let resolved = topology
            .feature_resolves(step)
            .then(|| graph.next_version(prior_scene));
        let next_depth = if read_only {
            depth
        } else {
            graph.next_version(depth)
        };
        if needs.scene_lighting {
            inputs.extend(lighting_inputs.into_iter().flatten());
        }
        let (shared_reads, mut writes) = shared_plan.bindings(step, shared);
        inputs.extend(shared_reads);
        let reads = with_feature_scratch(
            graph,
            view,
            feature_stages[stage as usize],
            has_csm,
            &inputs,
        );
        // A busy cloud history uses the compact march as its composite source.
        // Retain that transient through the mask pass to prevent slot reuse.
        if step == AFTER_TRANSPARENT
            && shared_plan
                .surface_writes
                .contains(FeatureFlags::WRITE_REACTIVE_MASK)
        {
            self.reactive_scratch
                .borrow_mut()
                .extend_from_slice(&reads[inputs.len()..]);
        }
        writes.push(color.with_key(texture::COLOR));
        writes.extend(resolved.map(|target| target.with_key(texture::RESOLVE_COLOR)));
        if !read_only {
            writes.push(next_depth);
        }
        graph.add_pass(PassId(name), step, &reads, &writes);
        (color, next_depth, resolved.unwrap_or(color))
    }
    pub(super) fn transparent(
        &self,
        graph: &mut ViewGraph<'_>,
        layers: RasterLayers,
        depth: GraphTextureHandle,
        mut resolved_depth: GraphTextureHandle,
        mut resolve_final: bool,
        mut transparent_scene_color: Option<GraphTextureHandle>,
    ) -> GpuResult<(GraphTextureHandle, GraphTextureHandle, bool)> {
        let Self {
            renderer,
            view,
            batches,
            topology,
            shared_plan,
            prior_scene,
            ..
        } = *self;
        let chains::ViewPlan3d {
            steps,
            mrt,
            color: color_chain,
            ..
        } = topology;
        let samples = color_chain.samples;
        let multisampled = self.multisampled();
        let preserves_outside = view.load.preserves_outside();
        let extent = graph.extent();

        let [_, before, composite, after] = shared_plan.stages;
        let RasterLayers {
            mut mesh_color,
            mut raster_depth,
            mut scene_color,
            scene_color_copy,
            mut feature_scene_color,
            mut surfaces,
        } = layers;
        let resolve_early = topology.depth.resolve_early;
        let surface_depth = self.surface_depth;
        let publish_depth = self.publish_depth;
        for (stage, needs) in [
            ((BEFORE_TRANSPARENT, "3d.before_transparent"), before),
            ((OPAQUE_COMPOSITE, "3d.opaque_composite"), composite),
        ] {
            if needs.active {
                (mesh_color, raster_depth, scene_color) = self.feature_layer(
                    graph,
                    stage,
                    &mut surfaces,
                    needs,
                    feature_scene_color,
                    (mesh_color, raster_depth),
                );
            }
        }
        if steps.has_transparent_z_write {
            let later = topology.later_transparent || steps.after_transparent;
            let post_z_write_copy = (((steps.has_pre_oit_transparent || steps.sorted)
                && batches.uses_scene_color)
                || after.scene_color)
                .then(|| self.snapshot(graph));
            surfaces.before_feature(graph, raster_depth, None);
            let Layer {
                color,
                depth: next_depth,
                scene,
                reads: inputs,
                writes: outputs,
            } = self.layer(
                graph,
                TRANSPARENT,
                (mesh_color, raster_depth),
                later,
                post_z_write_copy,
            );
            scene_color = scene;
            graph.add_pass(
                PassId("3d.transparent_z_write"),
                TRANSPARENT_Z_WRITE,
                &inputs,
                &outputs,
            );
            mesh_color = color;
            raster_depth = next_depth;
            if let Some(post_copy) = post_z_write_copy {
                self.copy_snapshot(
                    graph,
                    "3d.post_z_write_scene_color_copy",
                    mesh_color,
                    post_copy,
                );
                transparent_scene_color = Some(post_copy);
                if after.scene_color {
                    feature_scene_color = Some(post_copy);
                }
            }
        }
        if steps.has_pre_oit_transparent {
            let color = graph.next_version(mesh_color);
            let inputs = self.lit_inputs(
                TRANSPARENT,
                raster_depth,
                mesh_color,
                transparent_scene_color,
            );
            graph.add_pass(
                PassId("3d.transparent_pre_oit"),
                TRANSPARENT_PRE_OIT,
                &inputs,
                &[color.with_key(texture::COLOR)],
            );
            mesh_color = color;
        }
        if steps.weighted {
            // Accumulate against the latest single-sample reverse-Z depth. Reuse this
            // resolve for overlays and post effects when no later stage can write depth.
            if multisampled && (!resolve_early || raster_depth != depth) {
                let final_here = !steps.transmission_depth && !steps.after_transparent;
                resolved_depth = plan_depth_resolve(
                    renderer,
                    graph,
                    raster_depth,
                    final_here && surface_depth,
                    final_here && publish_depth,
                    preserves_outside,
                )?;
                resolve_final &= !final_here;
            }
            let oit_depth = if multisampled {
                resolved_depth
            } else {
                raster_depth
            };
            let accum = graph.transient(
                texture::OIT_ACCUM,
                PooledTextureDescriptor::target(extent, oit::ACCUM_FORMAT),
            );
            let reveal = graph.transient(
                texture::OIT_REVEAL,
                PooledTextureDescriptor::target(extent, oit::REVEAL_FORMAT),
            );
            let inputs = self.lit_inputs(TRANSPARENT, oit_depth, mesh_color, None);
            graph.add_pass(PassId("3d.oit_accum"), OIT_ACCUM, &inputs, &[accum, reveal]);

            if graph.has_shared_transient_consumer(REACTIVE.1)
                || crate::gpu::scene::temporal_kernel(graph.resolved_view_plan())
            {
                let write = graph.reactive_mask_write()?;
                let mut inputs = vec![accum, reveal];
                inputs.extend(write.previous().map(|m| m.texture));
                renderer.plan_step(Auxiliary::OitComposite(REACTIVE.2, 1));
                graph.add_pass(
                    PassId("3d.oit_reactive"),
                    OIT_REACTIVE,
                    &inputs,
                    &[write.output().texture],
                );
            }
            // Blend into the current raster attachment so refraction sees the composite
            // and subsequent features retain their original multisample color and depth.
            renderer.plan_step(Auxiliary::OitComposite(graph.format(), samples.count()));
            let color = graph.next_version(mesh_color);
            let resolve = (multisampled && !steps.sorted && !steps.after_transparent)
                .then(|| graph.next_version(prior_scene));
            let mut outputs = vec![color.with_key(texture::COLOR)];
            outputs.extend(resolve.map(|target| target.with_key(texture::RESOLVE_COLOR)));
            graph.add_pass(
                PassId("3d.oit_composite"),
                OIT_COMPOSITE,
                &[mesh_color, accum, reveal],
                &outputs,
            );
            mesh_color = color;
            scene_color = resolve.unwrap_or(color);
        }
        if steps.sorted {
            let color = graph.next_version(mesh_color);
            let resolves = topology.sorted_resolves();
            scene_color = if resolves {
                graph.next_version(prior_scene)
            } else {
                color
            };
            let mut inputs = self.lit_inputs(
                TRANSPARENT,
                raster_depth,
                mesh_color,
                transparent_scene_color,
            );
            let mut outputs = vec![color.with_key(texture::COLOR)];
            outputs.extend(resolves.then_some(scene_color.with_key(texture::RESOLVE_COLOR)));
            if steps.transmission_depth {
                surfaces.finish_features(renderer, mrt, graph, raster_depth);
                raster_depth = graph.next_version(raster_depth);
                outputs.push(raster_depth);
                extend_surfaces(graph, &mut surfaces.handles, &mut inputs, &mut outputs);
            }
            let label = if batches.stock_transmission {
                // One pair of scratch textures is reused between all ordered refraction layers.
                if multisampled {
                    outputs.push(graph.transient(
                        texture::TRANSMISSION_RESOLVE,
                        PooledTextureDescriptor::target(extent, graph.format()),
                    ));
                }
                outputs.push(graph.transient(
                    texture::SCENE_COLOR_MIPS,
                    SceneColorMips::descriptor(graph.render_region().allocation, graph.format()),
                ));
                "3d.scene_color_mips"
            } else {
                "3d.transparent"
            };
            graph.add_pass(PassId(label), TRANSPARENT, &inputs, &outputs);
            mesh_color = color;
        }
        if steps.transmission_depth {
            self.outlines(graph, raster_depth, scene_color_copy)?;
        }
        if steps.after_transparent {
            // VFX reads the attached depth as a texture. Close that read-only pass before
            // granting writable depth to features.
            (_, raster_depth, scene_color) = self.feature_layer(
                graph,
                (AFTER_TRANSPARENT, "3d.after_transparent"),
                &mut surfaces,
                after,
                feature_scene_color,
                (mesh_color, raster_depth),
            );
        }
        surfaces.finish_features(renderer, mrt, graph, raster_depth);
        graph.set_scene_color(scene_color);

        Ok((raster_depth, resolved_depth, resolve_final))
    }
}
