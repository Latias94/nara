//! Opaque attachments, surface seeds, history, decals and scene-color snapshots.

use super::*;

impl ViewPlanner<'_> {
    pub(super) fn opaque(
        &self,
        graph: &mut ViewGraph<'_>,
        depth: GraphTextureHandle,
        resolved_depth: GraphTextureHandle,
        opaque_history: bool,
        feature_needs_scene_color: bool,
    ) -> GpuResult<RasterLayers> {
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

        let has_csm = batches.shadows.cascades.is_some();
        let feature_stages = renderer.feature_stages();
        let continues_after_opaque = color_chain.continues_after_opaque;
        let resolve_early = topology.depth.resolve_early;
        let ao = lighting_inputs[1];
        let chains::OpaqueColor {
            output: opaque_color,
            input: color_input,
            snapshot: scene_color_copy,
        } = color_chain.plan(graph, prior_scene, || {
            renderer.plan_step(Auxiliary::Color(color_chain.raster.format, 4, None))
        });
        let snapshot_resolve = scene_color_copy.filter(|_| multisampled);
        let opaque_resolves_final = color_chain.opaque_resolves_final;
        let snapshot_from_opaque = snapshot_resolve.is_some()
            && !steps.needs_decals
            && !steps.has_mtoon_outline
            && !steps.opaque_project;
        let mut scene_color = if opaque_resolves_final {
            graph.next_version(prior_scene)
        } else {
            opaque_color
        };
        let mut raster_depth = depth;
        if steps.after_opaque {
            raster_depth = graph.next_version(depth);
        }
        let opaque_resolve = if snapshot_from_opaque {
            snapshot_resolve
        } else {
            opaque_resolves_final.then_some(scene_color).or_else(|| {
                (multisampled && opaque_history).then(|| {
                    graph.transient(
                        texture::OPAQUE_COLOR,
                        PooledTextureDescriptor::target(extent, graph.format()),
                    )
                })
            })
        };

        if matches!(view.load, ViewLoadOp::ClearViewport(_)) {
            renderer.plan_step(if mrt.count() > 1 {
                Auxiliary::MrtClear(graph.format(), mrt)
            } else {
                Auxiliary::Color(graph.format(), samples.count(), Some(true))
            });
        }
        if steps.motion {
            if multisampled {
                renderer.plan_step(Auxiliary::Motion(Fullscreen::SurfaceMsaa));
                renderer.plan_step(Auxiliary::Motion(Fullscreen::Resolve));
            } else {
                renderer.plan_step(Auxiliary::Motion(Fullscreen::Surface));
            }
        }

        let (mut opaque_inputs, mut opaque_writes) = shared_plan.bindings(OPAQUE, shared);
        let mut surfaces = attachments::SurfaceLayers::default();
        if mrt.normal {
            // Depth-only features need geometric normals. A viewport must also clear just its own pixels.
            let normal = if steps.feature_depth || preserves_outside {
                let seed = plan_normals(renderer, graph, depth, preserves_outside)?;
                opaque_inputs.push(seed);
                graph.next_version(seed)
            } else {
                plan_attachment(
                    graph,
                    Render3dShared::NORMAL_LABEL,
                    texture::NORMAL,
                    gtao::normal_descriptor(extent),
                    true,
                    false,
                )?
                .0
            };
            surfaces.handles.push(normal);
        }
        if mrt.velocity {
            let (seed, prior) = plan_attachment(
                graph,
                Render3dShared::VELOCITY_LABEL,
                texture::VELOCITY,
                PooledTextureDescriptor::target(extent, crate::gpu::motion::FORMAT),
                true,
                preserves_outside,
            )?;
            let reads: Vec<_> = std::iter::once(depth).chain(prior).collect();
            graph.add_pass(
                PassId(Render3dShared::VELOCITY_LABEL),
                MOTION_SEED,
                &reads,
                &[seed],
            );
            opaque_inputs.push(seed);
            surfaces.handles.push(graph.next_version(seed));
        }
        if steps.after_opaque {
            surfaces.before_feature(graph, depth, None);
        }
        opaque_writes.extend_from_slice(&surfaces.handles);
        opaque_inputs.extend(
            [depth]
                .into_iter()
                .chain(lighting_inputs.into_iter().flatten()),
        );
        opaque_inputs.extend(color_input);
        opaque_writes.push(opaque_color.with_key(texture::COLOR));
        opaque_writes.extend(opaque_resolve.map(|target| target.with_key(texture::RESOLVE_COLOR)));
        opaque_writes.extend(steps.after_opaque.then_some(raster_depth));
        let opaque_reads = with_feature_scratch_filtered(
            graph,
            view,
            feature_stages[0],
            has_csm,
            &opaque_inputs,
            Some(false),
        );
        graph.add_pass(
            PassId("3d.opaque_sky"),
            OPAQUE,
            &opaque_reads,
            &opaque_writes,
        );
        graph.set_attachment_intent(opaque_color, color_chain.opaque_intent())?;
        if opaque_history {
            graph.history_textures(gtao::history_descriptors(extent), true);
            let history_color = opaque_resolve
                .unwrap_or(opaque_color)
                .with_key(texture::OPAQUE_COLOR);
            // The history color includes the AfterOpaque draws. Sample the matching depth version.
            let history_depth = if !multisampled {
                raster_depth
            } else if steps.after_opaque || !resolve_early {
                plan_depth_resolve(renderer, graph, raster_depth, true, false, false)?
            } else {
                resolved_depth
            };
            let mut reads = vec![history_color, history_depth];
            reads.extend(ao);
            graph.add_pass(PassId("3d.opaque_history"), OPAQUE_HISTORY, &reads, &[]);
        }
        let mut mesh_color = opaque_color;
        if steps.needs_decals {
            let excluded = steps.decal_exclusions.then(|| {
                let mask = graph.transient(
                    texture::DECAL_EXCLUSIONS,
                    depth_descriptor(extent, samples, true),
                );
                graph.add_pass(
                    PassId("3d.decal_exclusions"),
                    DECAL_EXCLUSIONS,
                    &[],
                    &[mask],
                );
                mask
            });
            mesh_color = graph.next_version(opaque_color);
            let decal_resolves_final = color_chain.decal_resolves_final;
            scene_color = if decal_resolves_final {
                graph.next_version(prior_scene)
            } else {
                mesh_color
            };
            let decal_resolve = decal_resolves_final
                .then_some(scene_color)
                .or(snapshot_resolve.filter(|_| !steps.has_mtoon_outline && !steps.opaque_project));
            graph.add_pass(
                PassId("3d.decals"),
                DECALS,
                &[raster_depth, opaque_color, excluded.unwrap_or(raster_depth)]
                    [..2 + usize::from(excluded.is_some())],
                &[
                    mesh_color.with_key(texture::COLOR),
                    decal_resolve
                        .unwrap_or(mesh_color)
                        .with_key(texture::RESOLVE_COLOR),
                ][..1 + usize::from(decal_resolve.is_some())],
            );
        }
        if steps.has_mtoon_outline {
            surfaces.before_feature(graph, raster_depth, None);
            let later = steps.opaque_project
                || steps.scene_color_opaque
                || steps.has_xray_silhouette
                || steps.reflectance
                || continues_after_opaque;
            let Layer {
                color,
                depth: next_depth,
                scene,
                reads: inputs,
                writes,
            } = self.layer(
                graph,
                MTOON_OUTLINE,
                (mesh_color, raster_depth),
                later,
                snapshot_resolve.filter(|_| !steps.opaque_project),
            );
            scene_color = scene;
            graph.add_pass(PassId("3d.mtoon_outline"), MTOON_OUTLINE, &inputs, &writes);
            mesh_color = color;
            raster_depth = next_depth;
        }
        if steps.opaque_project {
            // Water-2A: Project pre-water depth-reading features (e.g. wave-coupled caustics)
            // onto opaque seabed color BEFORE 3d.scene_color_copy so refractive water automatically
            // refracts, Beer-Lambert attenuates, and masks them.
            let snapshot_depth = graph.transient(
                texture::DEPTH_SNAPSHOT,
                depth_descriptor(extent, MsaaSamples::Off, true),
            );
            let (d_name, d_step) = if multisampled {
                renderer.plan_step(Auxiliary::DepthResolve);
                ("3d.opaque_project_depth_resolve", DEPTH_RESOLVE)
            } else {
                ("3d.opaque_project_depth_copy", DEPTH_COPY)
            };
            graph.add_pass(
                PassId(d_name),
                d_step,
                &[raster_depth],
                &[snapshot_depth.with_key(texture::DEPTH)],
            );
            let next_color = graph.next_version(mesh_color);
            let later = steps.scene_color_opaque
                || steps.has_xray_silhouette
                || steps.reflectance
                || continues_after_opaque;
            let resolve = if multisampled && !later {
                scene_color = graph.next_version(prior_scene);
                Some(scene_color)
            } else if multisampled {
                snapshot_resolve
            } else {
                None
            };
            let (shared_reads, mut writes) = shared_plan.bindings(OPAQUE_PROJECT, shared);
            let mut inputs = vec![raster_depth, mesh_color, snapshot_depth];
            inputs.extend(lighting_inputs.into_iter().flatten());
            inputs.extend(shared_reads);
            let reads = with_feature_scratch_filtered(
                graph,
                view,
                feature_stages[0],
                has_csm,
                &inputs,
                Some(true),
            );
            writes.push(next_color.with_key(texture::COLOR));
            writes.extend(resolve.map(|t| t.with_key(texture::RESOLVE_COLOR)));
            graph.add_pass(
                PassId("3d.after_opaque_project"),
                OPAQUE_PROJECT,
                &reads,
                &writes,
            );
            mesh_color = next_color;
            if !multisampled {
                scene_color = next_color;
            }
        }
        if let Some(copy) = scene_color_copy {
            self.copy_snapshot(graph, "3d.scene_color_copy", mesh_color, copy);
        }
        let mut feature_scene_color = scene_color_copy;
        if steps.scene_color_opaque {
            let copy = scene_color_copy
                .required("3D scene-color opaque pass requires a color snapshot")?;
            let post_opaque_copy = ((continues_after_opaque && feature_needs_scene_color)
                || (multisampled && (steps.reflectance || continues_after_opaque)))
                .then(|| self.snapshot(graph));
            let Layer {
                color,
                depth: next_depth,
                scene,
                reads: mut inputs,
                mut writes,
            } = self.layer(
                graph,
                SCENE_COLOR_OPAQUE,
                (mesh_color, raster_depth),
                steps.has_xray_silhouette || steps.reflectance || continues_after_opaque,
                post_opaque_copy,
            );
            scene_color = scene;
            inputs.push(copy);
            surfaces.finish_features(renderer, mrt, graph, raster_depth);
            extend_surfaces(graph, &mut surfaces.handles, &mut inputs, &mut writes);
            graph.add_pass(
                PassId("3d.scene_color_opaque"),
                SCENE_COLOR_OPAQUE,
                &inputs,
                &writes,
            );
            mesh_color = color;
            raster_depth = next_depth;
            if let Some(post_copy) = post_opaque_copy {
                self.copy_snapshot(
                    graph,
                    "3d.post_opaque_scene_color_copy",
                    mesh_color,
                    post_copy,
                );
                feature_scene_color = Some(post_copy);
            }
        }

        if steps.has_xray_silhouette {
            let mut xray_color_desc = if multisampled {
                multisampled_color_descriptor(extent, graph.format(), 4)
            } else {
                PooledTextureDescriptor::target(extent, graph.format())
            };
            xray_color_desc.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
            let xray_color = graph.transient(texture::XRAY_COLOR, xray_color_desc);
            let xray_depth =
                graph.transient(texture::XRAY_DEPTH, depth_descriptor(extent, samples, true));
            graph.add_pass(
                PassId("3d.xray_silhouette"),
                XRAY_SILHOUETTE,
                &[],
                &[
                    xray_color.with_key(texture::XRAY_COLOR),
                    xray_depth.with_key(texture::XRAY_DEPTH),
                ],
            );
            renderer.plan_step(Auxiliary::XRayComposite(graph.format(), samples.count()));
            let next_color = graph.next_version(mesh_color);
            let later = steps.reflectance || continues_after_opaque;
            let resolve = if multisampled && !later {
                scene_color = graph.next_version(prior_scene);
                Some(scene_color)
            } else if multisampled {
                let resolved = self.snapshot(graph);
                feature_scene_color = Some(resolved);
                Some(resolved)
            } else {
                None
            };
            let reads = [
                xray_color.with_key(texture::XRAY_COLOR),
                xray_depth.with_key(texture::XRAY_DEPTH),
                raster_depth.with_key(texture::DEPTH),
                mesh_color.with_key(texture::COLOR),
            ];
            let mut writes = vec![next_color.with_key(texture::COLOR)];
            writes.extend(resolve.map(|t| t.with_key(texture::RESOLVE_COLOR)));
            graph.add_pass(PassId("3d.xray_composite"), XRAY_COMPOSITE, &reads, &writes);
            mesh_color = next_color;
            if !multisampled {
                scene_color = next_color;
                if continues_after_opaque && feature_needs_scene_color {
                    let post_copy = self.snapshot(graph);
                    self.copy_snapshot(
                        graph,
                        "3d.post_xray_scene_color_copy",
                        mesh_color,
                        post_copy,
                    );
                    feature_scene_color = Some(post_copy);
                }
            }
        }

        Ok(RasterLayers {
            mesh_color,
            scene_color,
            raster_depth,
            scene_color_copy,
            feature_scene_color,
            surfaces,
        })
    }
}
