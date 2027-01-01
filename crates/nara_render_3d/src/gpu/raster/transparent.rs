//! Ordered transparency, refraction snapshots and interleaved VFX.

use super::*;

struct SortedLayer<'a> {
    vfx: Option<&'a mut (dyn SortedTransparency3d + 'static)>,
    until: f32,
    scene_color: SceneColorViews<'a>,
}

impl DeviceData {
    pub(super) fn transparent_bindings(
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
    ) -> GpuResult<ColorBindings> {
        let mut bindings = Self::take_color(record)?;
        if !graph.has_read(AtmosphereLut::TEXTURE) {
            return Ok(bindings);
        }
        let fog = graph.read(AtmosphereLut::TEXTURE)?;
        bindings.set_fog(fog);
        Ok(bindings)
    }

    pub(in crate::gpu) fn record_transparent(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        vfx: Option<&mut (dyn SortedTransparency3d + 'static)>,
    ) -> GpuResult {
        let mut scratch = std::mem::take(&mut self.transmission);
        let result = self.record_transparent_with(context, record, graph, vfx, &mut scratch);
        self.transmission = scratch;
        result
    }

    fn draw_sorted(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        attachments: ColorAttachments<'_>,
        bindings: &mut ColorBindings,
        batches: &[DrawBatch],
        layer: SortedLayer<'_>,
    ) -> GpuResult {
        self.record_color(
            context,
            record,
            attachments,
            bindings,
            ColorLayer::Transparent {
                batches,
                vfx: layer.vfx,
                until: layer.until,
                scene_color: layer.scene_color,
            },
            None,
        )
    }
    fn record_transparent_with(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        mut vfx: Option<&mut (dyn SortedTransparency3d + 'static)>,
        scratch: &mut crate::gpu::batch::TransmissionScratch,
    ) -> GpuResult {
        let mut bindings = Self::transparent_bindings(record, graph)?;
        vfx = vfx.filter(|v| v.instance_count() != 0);
        let multisampled = record.samples == MsaaSamples::X4;
        let resolves = record.plan.sorted_resolves();
        let writes_depth = record.plan.steps.transmission_depth;
        let glass_targets = ColorAttachments::new(
            graph,
            resolves,
            wgpu::LoadOp::Load,
            writes_depth,
            if writes_depth {
                record.plan.mrt
            } else {
                OpaqueMrt::COLOR
            },
        )?;
        let attachments = glass_targets.read_only_depth();
        let snapshot = opaque_scene_color(graph, record.batches.uses_scene_color)?;
        let mut batches = record.batches.sorted_transparent();
        let ordered = &mut scratch.ordered;
        ordered.clear();
        let sort_key = |batch: &DrawBatch| {
            let draw = &record.scene.instances.draws[batch.draw];
            let queue = record
                .scene
                .instances
                .materials
                .get(draw.material)
                .render_queue_offset();
            (
                queue,
                record.batches.camera.distance(draw.center),
                draw.order,
            )
        };
        if writes_depth {
            let transmission = record.batches.transmission_opaque();
            // Both partitions are still needed for opaque replays. Merge them only for color.
            ordered
                .try_reserve(transmission.len() + batches.len())
                .map_err(|_| WgpuRenderError::Capacity("3D transmission order"))?;
            ordered.extend_from_slice(transmission);
            ordered.extend_from_slice(batches);
            ordered.sort_unstable_by(|first, second| {
                let (first_queue, first_depth, first_order) = sort_key(first);
                let (second_queue, second_depth, second_order) = sort_key(second);
                first_queue
                    .cmp(&second_queue)
                    .then_with(|| second_depth.total_cmp(&first_depth))
                    .then_with(|| first_order.cmp(&second_order))
            });
            batches = ordered;
        }
        let mut finished = false;
        if record.batches.stock_transmission {
            let source = graph.write(if multisampled {
                texture::TRANSMISSION_RESOLVE
            } else {
                texture::COLOR
            })?;
            let mips = graph.write(texture::SCENE_COLOR_MIPS)?;
            let intermediate = ColorAttachments {
                resolve: None,
                ..attachments
            };
            let before_glass = ColorAttachments {
                resolve: multisampled.then_some(source.target.view),
                resolve_store: wgpu::StoreOp::Store,
                ..intermediate
            };

            let clustered_decals = record.batches.decals.borrow().has_clustered_decals();
            let max_level = mips
                .texture
                .ok_or(WgpuRenderError::DeviceLost)?
                .mip_level_count()
                - 1;
            while let Some(index) = batches.iter().position(|batch| {
                record.scene.instances.draws[batch.draw]
                    .route
                    .stock_transmission
            }) {
                let (before, remaining) = batches.split_at(index);
                let table = &record.scene.instances;
                let first = table.materials.get(table.draws[remaining[0].draw].material);
                let depth_write = first.alpha.blend().is_none();
                // Unknown custom sampling and interleaved VFX require their original layer boundaries.
                let isolated = first.custom.is_some() || vfx.is_some();
                let (count, last_level) = transmission_layer(
                    &mut scratch.footprints,
                    remaining
                        .iter()
                        .take(if isolated { 1 } else { remaining.len() })
                        .map_while(|batch| {
                            let draw = &table.draws[batch.draw];
                            let material = table.materials.get(draw.material);
                            if !draw.route.stock_transmission
                                || material.alpha.blend().is_none() != depth_write
                                || material.custom.is_some() != first.custom.is_some()
                            {
                                return None;
                            }
                            let viewport = record.view.viewport;
                            let indices = batch.slots(record.draw_indices);
                            let level = transmission_mip_level(
                                max_level,
                                table.materials.surfaces[draw.material].transmission_lod_fraction(),
                                material.custom.is_some(),
                                clustered_decals
                                    && indices
                                        .iter()
                                        .any(|&i| !table.draws[i as usize].no_decal_receiver),
                            );
                            let rect = crate::gpu::batch::refraction_footprint(
                                record.batches.cull.origin,
                                record.raster_clip,
                                viewport,
                                indices.iter().map(|&i| {
                                    let instance = &table.draws[i as usize];
                                    (instance.bounds, &instance.transform)
                                }),
                                level,
                                material.source.as_ref().map(|asset| asset.descriptor()),
                            );
                            Some((rect, level))
                        }),
                );
                let (glass, after) = remaining.split_at(count);
                finished = record
                    .plan
                    .glass_finishes_sorted(after.is_empty(), vfx.is_some());
                if !before.is_empty() || vfx.is_some() || multisampled {
                    self.draw_sorted(
                        context,
                        record,
                        before_glass,
                        &mut bindings,
                        before,
                        SortedLayer {
                            vfx: vfx.as_deref_mut(),
                            until: sort_key(&glass[0]).1,
                            scene_color: (snapshot, None),
                        },
                    )?;
                }
                self.pipelines.scene_color_mips.record_through(
                    context,
                    source,
                    mips,
                    record.view.viewport,
                    last_level,
                )?;
                let mips = Some(mips);
                let scene_color = if first.custom.is_some() {
                    (mips, None)
                } else {
                    (snapshot, mips)
                };
                let target = if depth_write {
                    glass_targets
                } else {
                    attachments
                };
                self.draw_sorted(
                    context,
                    record,
                    target.for_layer(finished),
                    &mut bindings,
                    glass,
                    SortedLayer {
                        vfx: None,
                        until: f32::NEG_INFINITY,
                        scene_color,
                    },
                )?;
                batches = after;
            }
        }
        if !finished {
            self.draw_sorted(
                context,
                record,
                attachments,
                &mut bindings,
                batches,
                SortedLayer {
                    vfx: vfx.as_deref_mut(),
                    until: f32::NEG_INFINITY,
                    scene_color: (snapshot, None),
                },
            )?;
        }
        if let Some(vfx) = vfx {
            context.record_world_instances(vfx.instance_count());
        }
        bindings.retain_for_replay(record, false);
        Ok(())
    }
}
pub(in crate::gpu) fn transparent_vfx_cursor(
    queue: i8,
    distance: f32,
    flushed: &mut bool,
) -> Option<f32> {
    if queue < 0 {
        None
    } else if queue == 0 {
        Some(distance)
    } else if !*flushed {
        *flushed = true;
        Some(f32::NEG_INFINITY)
    } else {
        None
    }
}

pub(super) fn transmission_mip_level(
    max: u32,
    fraction: f32,
    custom: bool,
    clustered_decals: bool,
) -> u32 {
    if custom || clustered_decals {
        max
    } else {
        (fraction * max as f32).ceil() as u32
    }
}

pub(super) fn transmission_layer(
    rects: &mut crate::gpu::batch::FootprintGrid,
    batches: impl Iterator<Item = (nara_render_core::ViewportRect, u32)>,
) -> (usize, u32) {
    rects.clear();
    let mut last_level = 0;
    for (rect, level) in batches {
        if !rects.insert_disjoint(rect) {
            break;
        }
        last_level = last_level.max(level);
    }
    (rects.len(), last_level)
}
