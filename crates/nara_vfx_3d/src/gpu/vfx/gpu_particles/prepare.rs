use super::*;

impl GpuParticles {
    pub(super) fn prepare_particles(
        &mut self,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.device.draws.clear();
        self.masks.remove(&view.view.id);
        self.device.dispatches.clear();
        let Some(layers) = self.layers.get(&view.view.id) else {
            return Ok(());
        };
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "GPU particles require resolved opaque depth",
        ))?;
        let device = context.device();
        let epoch = context.gpu_context().epoch();
        if self
            .device
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device_state.stale(device, Some(epoch)))
        {
            self.device.gpu = None;
            self.device.resolved_meshes.clear();
        }
        let limits = device.limits();
        let lit_layout = context.scene_lighting_layout().cloned();
        let lighting = view.scene_lighting_group.zip(lit_layout.as_ref());
        self.admission.clear();
        for (index, emitter) in self.emitters.iter().enumerate() {
            if !layers.sees(emitter.entity, emitter.layers) {
                continue;
            }
            let geometry = match emitter.geometry {
                ParticleGeometry::Billboard => DrawGeometry::Billboard,
                ParticleGeometry::Atlas(_) => DrawGeometry::Atlas,
                ParticleGeometry::Mesh(_) => DrawGeometry::Mesh,
            };
            let key = DrawKey {
                format: view.color_format,
                depth: view.depth_format,
                samples: view.sample_count,
                blend: emitter.settings.blend,
                geometry,
                lit: emitter.options.lit && lighting.is_some(),
                mask: false,
            };
            self.admission
                .push(EmitterPlan::checked(index, emitter, key, &limits)?);
        }
        if self.admission.is_empty() {
            return Ok(());
        }
        if !matches!(view.sample_count, 1 | 4) {
            return Err(WgpuRenderError::InvalidTarget(
                "unsupported GPU particle MSAA sample count",
            ));
        }
        check_storage_size(interactions::FieldsGpu::BUFFER_BYTES, &limits)?;
        if size_of::<Params>() as u64
            > limits
                .max_uniform_buffer_binding_size
                .min(limits.max_buffer_size)
        {
            return Err(WgpuRenderError::Capacity(
                "particle uniform buffer exceeds device limit",
            ));
        }
        // A later visible emitter can require a layout the first emitter never uses.
        // Check the complete view before initializing any shared GPU resources.
        let pipeline_device = context.gpu_context().into();
        DeviceParticles::admit_visible(self.device.gpu.as_ref(), pipeline_device, &self.admission)?;

        let gpu = self.device.gpu.get_or_insert_with(|| {
            DeviceParticles::new(device, context.pipeline_cache(), self.gpu_limit)
        });
        if let Some((saved_epoch, budget)) = self.saved_budget.take()
            && saved_epoch == epoch
        {
            gpu.budget = budget;
            gpu.budget.set_limit(self.gpu_limit);
        }
        gpu.device_state.epoch = Some(epoch);
        if gpu.fields.is_none() && gpu.available() < interactions::FieldsGpu::MIN_BYTES {
            if let Some(d) = &self.diagnostics {
                self.degraded
                    .extend(self.admission.iter().map(|p| self.emitters[p.index].entity));
                d.records().degraded_particle_pools = self.degraded.len();
            }
            return Ok(());
        }
        gpu.ensure_base(pipeline_device)?;
        if gpu.fields.is_none() {
            gpu.fields = Some(interactions::FieldsGpu::new(context, &gpu.budget)?);
        }
        let mut required = gpu.base_demand(&self.emitters, &self.layers)?;
        gpu.make_room(required, &self.live_streams, self.capture);
        gpu.fields
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("particle fields"))?
            .upload(
                context,
                &self.interactions,
                self.capture,
                &gpu.budget,
                required,
            )?;
        let fog = board.optional_read(nara_render_3d::AtmosphereLut::TEXTURE)?;

        let wind = board.get::<WindField3d>();
        let atmosphere = board
            .get::<nara_render_3d::AtmosphereLut>()
            .filter(|_| fog.is_some())
            .copied()
            .unwrap_or_default();
        let camera = ParticleCamera::new(view);
        let global_origin = view.temporal.world_origin_offset;

        // A family shares a single event pair across views and targets. Detect any sibling
        // reset or rewind across all active emitters before the first sibling consumes or emits.
        gpu.resetting.clear();
        for emitter in &self.emitters {
            if let Some(family) = emitter.options.family
                && let Some(state) = gpu.emitters.get(&emitter.entity)
                && (state.capacity != emitter.settings.capacity()
                    || !Arc::ptr_eq(&state.identity, &emitter.identity)
                    || state.pending_reset.is_some()
                    || state.previous.is_some()
                    || state.needs_rewind_reset(&emitter.clock))
            {
                gpu.resetting.insert(family.stream);
            }
        }
        let mut draws = 0;
        // Give nearer visible pools first choice of any spare trail capacity.
        let origin = view.raster_origin().as_dvec3();
        self.admission.sort_unstable_by(|a, b| {
            let (a, b) = (&self.emitters[a.index], &self.emitters[b.index]);
            let distance =
                |e: &Emitter| (e.transform.translation().as_dvec3() - origin).length_squared();
            distance(a)
                .total_cmp(&distance(b))
                .then(a.entity.to_bits().cmp(&b.entity.to_bits()))
        });
        for plan in &self.admission {
            let index = plan.index;
            let emitter = &self.emitters[index];
            let capacity = emitter.settings.capacity();
            let groups = plan.groups;
            let family = emitter.options.family;
            let stream_id = emitter.options.stream(emitter.entity);
            let capacity_events = plan.events;
            if gpu.events.get(&stream_id).is_some_and(|queue| {
                queue.capacity != capacity_events && !queue.resizable_by(view.temporal.target)
            }) {
                self.degraded.insert(emitter.entity);
                continue;
            }
            let base = gpu.incremental_bytes(emitter, [view.view.id], true)?;
            let available = gpu.available();
            if base > available {
                gpu.retire_for_retry(emitter, plan, view.temporal.target);
                self.degraded.insert(emitter.entity);
                continue;
            }
            required = required.saturating_sub(base);
            let spare = available.saturating_sub(base).saturating_sub(required);
            let current = gpu.emitters.get(&emitter.entity);
            let replacement = current.is_none_or(|pool| pool.capacity != capacity);
            let requested = plan.trail;
            let old = current
                .filter(|_| !replacement)
                .and_then(|pool| pool.trail.as_ref().map(|t| t.size));
            let trail_size = if current.is_some_and(|p| p.last_used == self.capture) {
                old
            } else {
                requested.and_then(|size| size.admit(old, spare))
            };
            if trail_size != requested {
                self.degraded.insert(emitter.entity);
            }
            if trail_size.is_some() {
                gpu.ensure_draw_group(context.gpu_context().into(), true)?;
                for &i in trails::stages(emitter.settings.blend) {
                    gpu.ensure_compute(i, context.gpu_context().into())?;
                }
            }
            let fields = gpu
                .fields
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget("particle fields"))?;
            let state = EmitterGpu::stage_storage(
                gpu.emitters.entry(emitter.entity),
                context,
                emitter,
                trail_size,
                &gpu.budget,
                self.capture,
            )?;
            // Only the first eligible reader can claim a step per emitter. Sibling emitters in
            // the same family on another target may still step and append into the shared queue.
            let sim_dt = state.clock.stage(
                &emitter.clock,
                self.time.frame as u32,
                view.temporal.target,
                emitter.playing,
                state.pending_reset.is_some(),
            );
            let simulate = sim_dt > 0.0;
            if simulate {
                state.pending_total = emitter.clock.total;
            } else if state.rewind_reset && state.clock.pending.is_none() {
                state.pending_total = emitter.clock.total.wrapping_sub(emitter.clock.current);
            }
            let baseline = if state.rewind_reset {
                emitter.clock.total.wrapping_sub(emitter.clock.current)
            } else if state.previous_indirect.is_none() && state.clock.committed.is_none() {
                let stored = self.world.map_or(0, |id| {
                    self.cursors.baseline(id, emitter.entity, &emitter.identity)
                });
                if emitter.clock.total.wrapping_sub(stored) > u32::MAX / 2 {
                    emitter.clock.total.wrapping_sub(emitter.clock.current)
                } else {
                    stored
                }
            } else {
                0
            };
            let queue = EventQueue::stage_storage(
                gpu.events.entry(stream_id),
                context,
                capacity_events,
                &gpu.budget,
            )?;
            queue.stage(
                context,
                view.temporal.target,
                state.pending_reset.is_some()
                    || state.previous.is_some()
                    || queue.previous.is_some()
                    || family.is_some_and(|f| gpu.resetting.contains(&f.stream)),
                simulate,
            );
            let stream = queue.stream(family.map_or(0, |f| f.index));
            let old_view = state.views.recording(&view.view.id);
            let collision_cost = if old_view.is_some_and(|v| v.collision_uniform.is_some()) {
                0
            } else {
                size_of::<Params>() as u64
            };
            let uniform_cost = if old_view.is_some() {
                0
            } else {
                size_of::<Params>() as u64
            };
            let collision = simulate
                .then(|| {
                    self.collision
                        .previous(&gpu.collision, emitter, global_origin)
                })
                .flatten()
                .filter(|_| {
                    fits(
                        &gpu.budget,
                        required.saturating_add(uniform_cost + collision_cost),
                    )
                });
            if let Some((sample, _)) = collision {
                context.uploads().retain_charge(&sample.texture.allocation);
            }
            let (image, atlas_id) = match &emitter.geometry {
                ParticleGeometry::Atlas(Some(image)) => {
                    let (view, id, _) = context.sampled_image_with_residency(image)?;
                    (Some(view), Some(id))
                }
                _ => (None, None),
            };
            let particle_fields = fields;
            let fields = Fields::read(board, emitter.entity, emitter.layers)?;
            let world = emitter.settings.world_interaction;
            let terrain = fields
                .terrain
                .filter(|(_, field)| emitter.layers.intersects(field.render_layers))
                .filter(|_| world.collide_terrain_field || world.float_on_hydrology);
            let water = fields
                .hydrology
                .filter(|(_, field)| emitter.layers.intersects(field.render_layers))
                .filter(|_| world.float_on_hydrology);
            let accum = fields.accumulation.filter(|(_, field)| {
                emitter.layers.intersects(field.render_layers)
                    && (terrain.is_some() || world.melt_on_warm_surface && water.is_some())
            });
            let inputs = [
                terrain.map(|(input, _)| input),
                water.map(|(input, _)| input),
                accum.map(|(input, _)| input),
            ];
            let wind_texture =
                wind.filter(|wind| wind.authored && emitter.settings.wind_influence > 0.0);
            let textures = [
                depth,
                fog.map_or(&particle_fields.empty_froxel_lut, |(texture, _)| texture),
                inputs[0].map_or(&particle_fields.empty_field, |(texture, _)| texture),
                inputs[1].map_or(&particle_fields.empty_field, |(texture, _)| texture),
                inputs[2].map_or(&particle_fields.empty_accumulation, |(texture, _)| texture),
                wind_texture.map_or(&particle_fields.empty_field, |wind| &wind.noise),
                image.as_ref().unwrap_or(&particle_fields.empty_field),
                collision.map_or(depth, |(sample, _)| &sample.texture.view),
            ];
            let residency = [
                view.opaque_depth_residency,
                fog.map(|(_, id)| id),
                inputs[0].map(|(_, id)| id),
                inputs[1].map(|(_, id)| id),
                inputs[2].map(|(_, id)| id),
                wind_texture.map(|wind| wind.noise_residency),
                atlas_id,
                collision.map(|(sample, _)| sample.texture.allocation.id()),
                Some(particle_fields.sdf_residency()),
                queue.buffers[0].0.allocation_id(),
                state.storage.particles.0.allocation_id(),
                state
                    .trail
                    .as_ref()
                    .and_then(|trail| trail.indirect.0.allocation_id()),
            ];
            let stamp = context.frame_packet().presentation_stamp();
            gpu.pending_views
                .push((emitter.entity, view.view.id, stamp, view.temporal.target));
            let view_state = state.views.try_prepare(
                view.view.id,
                stamp,
                |_| true,
                || {
                    Ok::<_, WgpuRenderError>(EmitterViewState {
                        uniform: PoolBuffer::new(
                            context,
                            size_of::<Params>() as u64,
                            wgpu::BufferUsages::UNIFORM,
                            &gpu.budget,
                        )?,
                        collision_uniform: None,
                        used: self.capture,
                        bindings: ResidencyBindGroupCache::new(16, 120),
                    })
                },
            )?;
            view_state.used = self.capture;
            // A cut or reset invalidates depth temporarily. Camera loss retires even a paused view's buffer.
            if !self.collision.has_active_camera(emitter)
                && view_state.collision_uniform.take().is_some()
            {
                debug_assert!(collision.is_none());
                view_state.bindings.clear();
            }
            if collision.is_some() && view_state.collision_uniform.is_none() {
                view_state.collision_uniform = Some(PoolBuffer::new(
                    context,
                    size_of::<Params>() as u64,
                    wgpu::BufferUsages::UNIFORM,
                    &gpu.budget,
                )?);
            }
            view_state.uniform.retain(context);
            if let Some(u) = &view_state.collision_uniform {
                u.retain(context);
            }
            let uses_collision = collision.is_some();
            let binding = view_state.bindings.optional(
                (uses_collision, textures.map(Clone::clone), queue.parity),
                residency,
                || {
                    ViewBinding::new(
                        device,
                        [
                            gpu.compute_layout
                                .as_ref()
                                .expect("admitted compute layout"),
                            gpu.draw_layout.as_ref().expect("admitted draw layout"),
                            gpu.fog_layout.as_ref().expect("admitted fog layout"),
                            gpu.expansion_layout
                                .as_ref()
                                .expect("admitted expansion layout"),
                        ],
                        (
                            &view_state.uniform,
                            uses_collision
                                .then_some(view_state.collision_uniform.as_deref())
                                .flatten(),
                        ),
                        &state.storage,
                        textures,
                        (particle_fields, queue),
                        state.trail.as_ref().map(|t| {
                            (
                                t,
                                gpu.trail_layout.as_ref().expect("admitted trail layout"),
                                gpu.ribbon_layout.as_ref().expect("admitted ribbon layout"),
                            )
                        }),
                    )
                },
            );
            let field_origin = view
                .temporal
                .world_position_f64(emitter.transform.translation())
                .to_array();
            let params = |camera: ParticleCamera, collide: bool| {
                let mut params = Params::new(
                    view,
                    emitter,
                    self.time,
                    sim_dt,
                    atmosphere,
                    camera,
                    field_origin,
                );
                if let Some(image) = &image {
                    params.atlas[0] = params.atlas[0].min(image.texture().width());
                    params.atlas[1] = params.atlas[1].min(image.texture().height());
                }
                params.world_fields(
                    terrain.map(|(_, field)| field.bounds),
                    water.map(|(_, field)| field.bounds),
                    accum.map(|(_, metadata)| metadata),
                    field_origin,
                );
                if let Some(wind) = wind {
                    params.globals = wind.globals(field_origin);
                }
                if let (Some(t), Some(size)) = (emitter.options.trail, trail_size) {
                    params.trail_counts = [size.count, size.samples, size.groups, 0];
                    params.trail = [
                        nonnegative(t.lifetime),
                        nonnegative(t.width),
                        nonnegative(t.min_distance),
                        0.,
                    ];
                }
                params.counts[2] = baseline;
                params.stream = stream;
                params.set_interaction_origin(&self.interactions, emitter.transform.translation());
                params.interaction = [
                    self.interactions.records.len() as u32,
                    emitter.options.rule_count,
                    family.map_or(4, |f| f.budgets.max_event_depth),
                    u32::from(particle_fields.sdf().is_some()),
                ];
                if particle_fields.sdf().is_some() {
                    params.sdf_from_relative = self
                        .interactions
                        .sdf_basis
                        .relative(emitter.transform.translation())
                        .to_cols_array_2d();
                }
                if let Some(f) = family {
                    if let Some(cone) = f.cone {
                        params.control[0] = 4;
                        params.shape = [
                            cone.x.min(1.0e5),
                            cone.y.min(std::f32::consts::FRAC_PI_2),
                            0.,
                            0.,
                        ];
                    }
                    if !f.analytical {
                        params.interaction[3] |= 2;
                    }
                    params.control[1] = f.seed as u32 ^ (f.seed >> 32) as u32 ^ f.index;
                }
                params.world_control[3] = u32::from(wind_texture.is_some());
                params.collision[0] = f32::from(collide);
                params
            };
            context.write_buffer(
                &view_state.uniform,
                0,
                bytemuck::bytes_of(&params(camera, false)),
            );
            if simulate {
                if let Some(((_, pose), uniform)) =
                    collision.zip(view_state.collision_uniform.as_ref())
                {
                    context.write_buffer(uniform, 0, bytemuck::bytes_of(&params(pose, true)));
                }
                if let Some(previous) = &state.previous_indirect
                    && state.pending_reset.is_none()
                {
                    previous.retain(context);
                    context.encoder().copy_buffer_to_buffer(
                        previous,
                        EMITTED_OFFSET,
                        &state.storage.indirect,
                        EMITTED_OFFSET,
                        size_of::<u32>() as u64,
                    );
                }
                self.device.dispatches.push(SimulationDispatch {
                    groups,
                    compute: binding.compute.clone(),
                    expansion: (family.is_some() || emitter.options.rule_count > 0)
                        .then(|| binding.expansion.clone()),
                    trail: state.trail.as_ref().zip(binding.trail.as_ref()).map(
                        |(pool, (group, _))| (group.clone(), pool.size, emitter.settings.blend),
                    ),
                });
            }
            let (scene_group, scene_layout) = lighting.filter(|_| plan.key.lit).unwrap_or((
                &binding.fog,
                gpu.fog_layout.as_ref().expect("admitted fog layout"),
            ));
            let reactive = plan.reactive;
            if let (Some(pool), Some((_, ribbon))) = (&state.trail, &binding.trail) {
                let key = plan.ribbon_key();
                let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                    key.pipeline(
                        device,
                        gpu.shader.get().expect("admitted particle shader"),
                        gpu.ribbon_layout.as_ref().expect("admitted ribbon layout"),
                        scene_layout,
                        gpu.device_state.value.as_ref(),
                    )
                });
                self.device.draws.push(Draw {
                    order: DrawOrder::new(view, emitter, index, false),
                    key,
                    reactive,
                    scene: scene_group.clone(),
                    fog: binding.fog.clone(),
                    pipeline: pipeline.clone(),
                    binding: ribbon.clone(),
                    indirect: pool.indirect.clone(),
                    mesh: None,
                });
                draws += 1;
            }
            // Ribbon-only emitters still simulate and send events when the trail
            // does not fit. They never fall through to a billboard draw.
            if !plan.draw_particles {
                continue;
            }
            let mut key = plan.key;
            let draw_mesh = match &emitter.geometry {
                ParticleGeometry::Mesh(Some(mesh)) => {
                    // Resolve mesh/compact-index admission and billboard fallback once per
                    // submission so every view shares the exact geometry path and indirect[0].
                    let resolved = match self.device.resolved_meshes.get(&emitter.entity) {
                        Some(resolved) => {
                            if let ResolvedMesh::Mesh {
                                compact_key: Some(compact_key),
                                ..
                            } = resolved
                                && let Some(copy) = gpu.compact_indices.get(compact_key)
                            {
                                context.uploads().retain_charge(&copy.allocation);
                            }
                            resolved.clone()
                        }
                        None => {
                            let resolved = DrawMesh::resolve(
                                context,
                                mesh,
                                &mut gpu.compact_indices,
                                &gpu.budget,
                                self.capture,
                                required,
                            )?;
                            self.device
                                .resolved_meshes
                                .insert(emitter.entity, resolved.clone());
                            resolved
                        }
                    };
                    match resolved {
                        ResolvedMesh::Empty => continue,
                        ResolvedMesh::Billboard => {
                            self.degraded.insert(emitter.entity);
                            key.geometry = DrawGeometry::Billboard;
                            key.admit(context.gpu_context().into())?;
                            if reactive {
                                key.mask_key().admit(context.gpu_context().into())?;
                            }
                            None
                        }
                        ResolvedMesh::Mesh { draw, .. } => Some(draw),
                    }
                }
                ParticleGeometry::Mesh(None) | ParticleGeometry::Atlas(None) => continue,
                ParticleGeometry::Atlas(Some(_)) | ParticleGeometry::Billboard => None,
            };
            let primitive_count = draw_mesh.as_ref().map_or(6, |mesh| mesh.indices.count);
            // Both indirect commands start with the primitive and live-instance counts. All
            // offsets are zero, including first_instance, for WebGPU Core indirect draws.
            if state.last_primitive_count != Some(primitive_count) {
                context.write_buffer(
                    &state.storage.indirect,
                    0,
                    bytemuck::bytes_of(&primitive_count),
                );
                state.last_primitive_count = Some(primitive_count);
            }
            let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                key.pipeline(
                    device,
                    gpu.shader.get().expect("admitted particle shader"),
                    gpu.draw_layout.as_ref().expect("admitted draw layout"),
                    scene_layout,
                    gpu.device_state.value.as_ref(),
                )
            });
            self.device.draws.push(Draw {
                order: DrawOrder::new(view, emitter, index, true),
                key,
                reactive,
                scene: scene_group.clone(),
                fog: binding.fog.clone(),
                pipeline: pipeline.clone(),
                binding: binding.draw.clone(),
                indirect: (**state.storage.indirect).clone(),
                mesh: draw_mesh,
            });
            draws += 1;
        }
        gpu.dispatch(context, &mut self.device.dispatches);
        // A history copy may outlive this submission. Protect the remaining views'
        // base allocations until the texture allocator has checked its exact cost.
        gpu.scratch.remaining_base = Some(required);
        let reservation = (required > 0)
            .then(|| gpu.budget.reserve(required))
            .flatten();
        if required == 0 || reservation.is_some() {
            self.collision.capture(
                &mut gpu.collision,
                context,
                view,
                depth,
                camera,
                &gpu.budget,
            )?;
        }
        drop(reservation);
        self.device
            .draws
            .sort_unstable_by(|a, b| a.order.compare(b.order));
        let masks: Vec<_> = self
            .device
            .draws
            .iter()
            .filter(|draw| draw.reactive)
            .map(|draw| gpu.mask_draw(draw))
            .collect();
        if !masks.is_empty() {
            self.masks.insert(view.view.id, masks);
        }
        if let Some(d) = &self.diagnostics {
            d.records().degraded_particle_pools = self.degraded.len();
        }
        context.record_draw_calls(draws);
        Ok(())
    }
}
