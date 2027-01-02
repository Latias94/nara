use super::*;

impl WaterFeature3d {
    pub(super) fn inspect_surfaces(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.visible.clear();
            self.surfaces.clear();
            return;
        }
        self.extraction.capture(world, frames);
        self.surfaces.clear();
        self.surfaces
            .extend(self.extraction.surfaces.drain(..).map(|surface| {
                let wake_field = world
                    .get::<crate::WaterWakeField3d>(surface.entity)
                    .copied()
                    .filter(|w| w.enabled);
                ExtractedWater {
                    surface,
                    is_river: false,
                    wake_field,
                }
            }));
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        if self.world_id != Some(world.id()) {
            self.exclusion_query = None;
            self.hull_exclusion_query = None;
            self.waterfall_query = None;
            self.river_query = None;
            self.rivers.clear();
            self.prev_vessel_positions.clear();
            self.staged_vessel_positions = None;
            self.water_bearing_targets.clear();
        }
        if self.river_query.is_none() {
            self.river_query = QueryState::try_new(world);
        }
        if let Some(query) = &mut self.river_query {
            query.update_archetypes(world);
            self.rivers
                .retain(|entity, _| query.get_manual(world, *entity).is_ok());
            for (entity, river) in query.iter_manual(world) {
                if river.hydrology_only
                    || world
                        .get::<nara_scene::spatial::InheritedVisibility>(entity)
                        .is_some_and(|v| !v.get())
                {
                    self.rivers.remove(&entity);
                    continue;
                }
                if self
                    .rivers
                    .get(&entity)
                    .is_none_or(|entry| entry.authored != *river)
                {
                    self.rivers.remove(&entity);
                    if let Some(ribbon) = river::RiverRibbon::new(river) {
                        self.rivers.insert(entity, ribbon);
                    }
                }
            }
            self.surfaces
                .extend(query.iter_manual(world).filter_map(|(entity, _)| {
                    let ribbon = self.rivers.get(&entity)?;
                    let anchor = origin.world_f64_to_local(ribbon.anchor);
                    Surface::new(
                        entity,
                        ribbon.material(),
                        Affine3A::from_translation(anchor),
                    )
                    .map(|surface| ExtractedWater {
                        surface,
                        is_river: true,
                        wake_field: None,
                    })
                }));
        }
        self.hooks.clear();
        self.exclusions.active.clear();
        self.exclusions.stats = WorldBudgetCount3d::default();
        self.exclusion_stats = WorldBudgetCount3d::default();
        self.wake_sources.clear();
        if !self.surfaces.is_empty() {
            if self.exclusion_query.is_none() {
                self.exclusion_query = QueryState::try_new(world);
            }
            if self.hull_exclusion_query.is_none() {
                self.hull_exclusion_query = QueryState::try_new(world);
            }
            if self.waterfall_query.is_none() {
                self.waterfall_query = QueryState::try_new(world);
            }
            let presentation = world.get_resource::<nara_render_data::CameraPresentationPoses>();
            if let Some(query) = &mut self.exclusion_query {
                query.update_archetypes(world);
                self.exclusions
                    .capture_all(query.iter_manual(world), presentation);
            }
            let now_s = water_elapsed_from_time(
                world,
                frames.first().and_then(|frame| frame.captured_time()),
            );
            if let Some(query) = &mut self.hull_exclusion_query {
                query.update_archetypes(world);
                self.exclusions
                    .extend_hulls(query.iter_manual(world), presentation);
                for (entity, hull, transform, inherited, visibility) in query.iter_manual(world) {
                    if !inherited.get()
                        || *visibility == nara_scene::spatial::Visibility::Hidden
                        || !hull.is_valid()
                    {
                        continue;
                    }
                    let entity_xform = presentation.map_or_else(
                        || transform.affine(),
                        |poses| poses.resolve(entity, transform),
                    );
                    let hull_world = hull.world_transform(entity_xform);
                    let resolver = crate::coordinates::WorldCoordResolver::entity(world, entity);
                    let abs_pos = resolver.absolute(hull_world.translation.into());
                    let right3 = hull_world.transform_vector3(Vec3::X);
                    let up3 = hull_world.transform_vector3(Vec3::Y);
                    let fwd3 = hull_world.transform_vector3(Vec3::Z);
                    let world_scale = Vec3::new(right3.length(), up3.length(), fwd3.length());
                    let fwd_xz = Vec2::new(fwd3.x, fwd3.z);
                    let (prev_abs_pos, velocity) = if let Some(&(prev_pos, prev_t)) =
                        self.prev_vessel_positions.get(&entity)
                    {
                        let dt = (now_s - prev_t) as f32;
                        let vel = if dt > 1.0e-4 && dt <= 0.5 {
                            Vec3::new(
                                ((abs_pos[0] - prev_pos[0]) as f32) / dt,
                                ((abs_pos[1] - prev_pos[1]) as f32) / dt,
                                ((abs_pos[2] - prev_pos[2]) as f32) / dt,
                            )
                        } else {
                            Vec3::ZERO
                        };
                        (prev_pos, vel)
                    } else {
                        (abs_pos, Vec3::ZERO)
                    };
                    self.wake_sources.push(wake::ExtractedWakeSource::from_hull(
                        entity,
                        hull,
                        prev_abs_pos,
                        abs_pos,
                        fwd_xz,
                        world_scale,
                        velocity,
                    ));
                }
            }
            if let Some(query) = &mut self.waterfall_query {
                query.update_archetypes(world);
                for (entity, waterfall) in query.iter_manual(world) {
                    if !waterfall.enabled || waterfall.plunge_strength <= 0.0 {
                        continue;
                    }
                    if world
                        .get::<nara_scene::spatial::InheritedVisibility>(entity)
                        .is_some_and(|v| !v.get())
                    {
                        continue;
                    }
                    for impact in waterfall.plunge_impacts(4) {
                        self.wake_sources.push(wake::ExtractedWakeSource {
                            entity,
                            prev_abs_pos: impact.world_position,
                            abs_pos: impact.world_position,
                            forward_xz: Vec2::new(impact.velocity.x, impact.velocity.z)
                                .try_normalize()
                                .unwrap_or(Vec2::Y),
                            velocity: impact.velocity,
                            half_length: impact.radius,
                            half_beam: impact.radius,
                            draft: impact.radius,
                            bow_power: 2.0,
                            stern_power: 2.0,
                            transom_ratio: 0.5,
                            wake_strength: impact.strength,
                            propeller_wash: 0.0,
                            kind: 2,
                            radius: impact.radius,
                            render_layers: waterfall.render_layers,
                        });
                    }
                }
            }
            for ExtractedWater { surface, .. } in &self.surfaces {
                let entity = surface.entity;
                if let Some(shader) = world
                    .get::<WaterSurfaceHook>(entity)
                    .and_then(WaterSurfaceHook::shader)
                {
                    let params = world
                        .get::<WaterSurfaceParams3d>(entity)
                        .copied()
                        .unwrap_or_default();
                    self.hooks.insert(entity, (shader.clone(), params));
                }
            }
        }
        // Keep queued custom recipes available across device resets, but release
        // shader sources when their last surface disappears or changes hooks.
        crate::gpu::cache_mut(&mut self.recipe_hooks).retain(|_, shader| {
            self.hooks
                .values()
                .any(|(live, _)| live.digest == shader.digest)
        });
        self.interactors.clear();
        if !self.surfaces.is_empty() {
            self.interactors.extend(world_interactor_samples(world));
            for sample in &self.interactors {
                if sample.row.params[1] <= 0.0 {
                    continue;
                }
                let p = Vec3::from_slice(&sample.row.position_radius);
                let resolver = crate::coordinates::WorldCoordResolver::entity(world, sample.entity);
                let abs_pos = resolver.absolute(p);
                let vel = Vec3::from_slice(&sample.row.velocity_strength);
                let radius = sample.row.position_radius[3].clamp(0.2, 20.0);
                let half_h = sample.row.axis_half_height[3].clamp(0.0, 24.0);
                self.wake_sources.push(wake::ExtractedWakeSource {
                    entity: sample.entity,
                    prev_abs_pos: abs_pos,
                    abs_pos,
                    forward_xz: Vec2::new(vel.x, vel.z).try_normalize().unwrap_or(Vec2::Y),
                    velocity: vel,
                    half_length: (radius + half_h).max(0.35),
                    half_beam: radius.max(0.25),
                    draft: radius.max(0.25),
                    bow_power: 2.0,
                    stern_power: 2.0,
                    transom_ratio: 0.4,
                    wake_strength: sample.row.params[1].clamp(0.0, 4.0),
                    propeller_wash: 0.0,
                    kind: 1,
                    radius,
                    render_layers: sample
                        .render_layers
                        .unwrap_or(nara_render_data::RenderLayers::ALL),
                });
            }
        }
        let preset = nara_render_core::gpu::RenderMemoryPressure::budget(world).preset;
        let wake_caps = wake::wake_preset_caps(preset);
        self.environment = EnvironmentSnapshot3d::capture(world);
        self.visible.clear();
        let wakes = wake_count(self.interactors.iter().copied());
        for view in frames.iter().flat_map(|frame| frame.views()) {
            let Some(mask) = self.extraction.view_layers.get(&view.id) else {
                continue;
            };

            let frustum = SurfaceFrustum::new(view);
            let mut surfaces = self
                .surfaces
                .iter()
                .enumerate()
                .filter(
                    |(
                        _,
                        ExtractedWater {
                            surface,
                            is_river,
                            wake_field,
                        },
                    )| {
                        mask.sees(surface.entity, surface.component.render_layers)
                            && surface.component.has_surface()
                            && frustum.as_ref().is_none_or(|frustum| {
                                if *is_river {
                                    let ribbon = &self.rivers[&surface.entity];
                                    return frustum.intersects(
                                        ribbon.bounds,
                                        surface.world_from_local,
                                        0.0,
                                    );
                                }
                                water_visible_with_wake(
                                    frustum,
                                    surface,
                                    self.environment,
                                    wakes,
                                    *wake_field,
                                )
                            })
                    },
                )
                .collect::<Vec<_>>();
            // Nearer surfaces get history first. Entity ID breaks equal-distance ties.
            let eye = view
                .mapping_3d()
                .and_then(|map| map.camera_world_position())
                .unwrap_or(Vec3::ZERO);
            surfaces.sort_unstable_by(|(_, a), (_, b)| {
                let distance = |surface: &Surface<Water3d>| {
                    if surface.component.infinite_ocean {
                        return 0.0;
                    }
                    Vec3::from(surface.world_from_local.translation)
                        .as_dvec3()
                        .distance_squared(eye.as_dvec3())
                };
                a.is_river.cmp(&b.is_river).then_with(|| {
                    distance(&a.surface)
                        .total_cmp(&distance(&b.surface))
                        .then_with(|| a.surface.entity.cmp(&b.surface.entity))
                })
            });
            if !surfaces.is_empty() {
                let active_wake_domains = surfaces
                    .iter()
                    .filter(|(_, entry)| !entry.is_river && entry.wake_field.is_some())
                    .count()
                    .min(wake_caps.max_domains) as u32;
                let needs_foam_history = wakes != 0
                    || surfaces.iter().any(|(_, entry)| {
                        matches!(
                            entry.surface.component.wave_model,
                            crate::WaterWaveModel::FftSpectrum(_)
                        )
                    })
                    || self
                        .device
                        .gpu
                        .as_ref()
                        .is_some_and(|gpu| gpu.has_wake_history(view.id));
                let max_foam = gpu::FOAM_LAYERS_PER_VIEW.saturating_sub(active_wake_domains);
                let foam_layers = if needs_foam_history {
                    surfaces
                        .iter()
                        .take_while(|(_, surface)| !surface.is_river)
                        .count()
                        .min(max_foam as usize) as u32
                } else {
                    0
                };
                let wake_layers =
                    active_wake_domains.min(gpu::FOAM_LAYERS_PER_VIEW.saturating_sub(foam_layers));
                self.visible.insert(
                    view.id,
                    VisibleWater {
                        surfaces: surfaces.into_iter().map(|(index, _)| index).collect(),
                        foam_layers,
                        wake_layers,
                        foam_resolution: wake_caps.foam_resolution,
                    },
                );
            }
        }
    }
    pub(super) fn capture_surfaces(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        // Allocate the shared history budget only to submitted views, in dependency order.
        let mut remaining = gpu::FOAM_LAYERS_PER_SUBMISSION;
        for view in frames.iter().flat_map(|frame| frame.views()) {
            if let Some(water) = self.visible.get_mut(&view.id) {
                let wake_alloc = water.wake_layers.min(remaining);
                remaining -= wake_alloc;
                let foam_alloc = water.foam_layers.min(remaining);
                remaining -= foam_alloc;
                water.wake_layers = wake_alloc;
                water.foam_layers = foam_alloc;
            }
        }
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.foam_poses.clear();
        self.foam_poses.extend(
            self.surfaces
                .iter()
                .map(|entry| self.foam_pose_path.capture(world, &entry.surface, origin)),
        );
        let elapsed = water_elapsed_from_time(
            world,
            frames.first().and_then(|frame| frame.captured_time()),
        );
        self.device.draws.clear();
        if self.world_id != Some(world.id()) {
            self.phase = WaterPhase3d::default();
            self.elapsed = 0.0;
            self.device.staged_reflections.clear();
        }
        if let Some(phase) = world.get_resource::<WaterPhase3d>() {
            self.phase = *phase;
        } else {
            self.phase.advance_environment(
                (elapsed - self.elapsed).max(0.0),
                self.environment.current(elapsed),
            );
        }
        self.elapsed = elapsed;
        if let Some(gpu) = &mut self.device.gpu {
            if self.world_id == Some(world.id()) {
                gpu.begin_frame(world);
            } else {
                gpu.bindings.clear();
                gpu.oceans.clear();
                gpu.foam_frames.clear();
                gpu.wake_pool.clear();
            }
        }
        self.world_id = Some(world.id());
        self.water_bearing_targets.clear();
        // Stage absolute f64 vessel positions; commit only when at least one water-bearing
        // target submits via finish_target(..., true) so TargetsBusy/aborts never erase the
        // last committed swept-wake endpoint.
        let mut staged = self.staged_vessel_positions.take().unwrap_or_default();
        staged.clear();
        for src in &self.wake_sources {
            if src.kind == 0 {
                staged.push((src.entity, src.abs_pos, self.elapsed));
            }
        }
        self.staged_vessel_positions = Some(staged);
        self.reflections.clear();
        self.reflection_history = world
            .get_resource::<WaterPlanarReflections>()
            .map(WaterPlanarReflections::history_handle);
        if let Some(reflections) = world.get_resource::<WaterPlanarReflections>() {
            for ExtractedWater { surface, .. } in &self.surfaces {
                if let Some(&WaterPlanarReflection(handle)) =
                    world.get::<WaterPlanarReflection>(surface.entity)
                    && let Some(reflection) = reflections.0.get(&handle)
                {
                    self.reflections
                        .entry(surface.entity)
                        .or_insert_with(|| (handle, reflection.clone()));
                }
            }
        }
    }
}
/// Returns the fixed-step interpolated clock so rendered water waves remain phase-locked with
/// fixed-step buoyancy even when `DiscardExcess` drops catch-up steps during frame hitches.
/// Falls back to virtual time only when the fixed clock has not been driven (headless render tests).
pub(super) fn water_elapsed_from_time(
    world: &World,
    captured: Option<nara_render_core::CapturedRenderTime>,
) -> f64 {
    if let Some(render) = captured
        .map(|time| time.render())
        .or_else(|| world.get_resource::<nara_app::RenderTime>().copied())
    {
        let fixed = render.fixed().elapsed();
        let remainder = render.remainder();
        if !fixed.is_zero() || !remainder.is_zero() {
            return fixed.as_secs_f64() + remainder.as_secs_f64();
        }
    } else if let Some(fixed) = world.get_resource::<nara_app::FixedTime>()
        && !fixed.elapsed().is_zero()
    {
        return fixed.elapsed().as_secs_f64();
    }
    captured
        .map(|time| time.virtual_time())
        .or_else(|| world.get_resource::<VirtualTime>().copied())
        .map_or(0.0, |time| time.elapsed_seconds())
}

pub(super) fn wake_count(samples: impl Iterator<Item = WorldInteractorSample>) -> usize {
    samples
        .filter(|sample| sample.row.params[1] > 0.0)
        .take(crate::interactors::MAX_WORLD_INTERACTORS)
        .count()
}

pub(super) fn water_visible(
    frustum: &SurfaceFrustum,
    surface: &Surface<Water3d>,
    environment: EnvironmentSnapshot3d,
    wakes: usize,
) -> bool {
    water_visible_with_wake(frustum, surface, environment, wakes, None)
}

pub(super) fn water_visible_with_wake(
    frustum: &SurfaceFrustum,
    surface: &Surface<Water3d>,
    environment: EnvironmentSnapshot3d,
    wakes: usize,
    wake_field: Option<crate::WaterWakeField3d>,
) -> bool {
    let water = &surface.component;
    if water.infinite_ocean {
        return true;
    }
    let half = displaced_half_extents(surface, environment);
    // Kelvin wake amplitude is bounded by 0.3 * 4 per interactor in world units; also include
    // active 2D SWE wake max_displacement and shoaling amplification headroom (P2-7).
    let swe_margin = wake_field.map_or(0.0, |cfg| cfg.sanitized().max_displacement);
    let wake_margin = 1.2 * wakes as f32 + swe_margin;
    Aabb3d::new(-half, half)
        .is_none_or(|bounds| frustum.intersects(bounds, surface.world_from_local, wake_margin))
}

/// Conservatively bound the displaced lattice before preparing the swell modes.
pub(crate) fn displaced_half_extents(
    surface: &Surface<Water3d>,
    environment: EnvironmentSnapshot3d,
) -> Vec3 {
    let water = &surface.component;
    let amplitude = Gerstner::new(water, 0.0).amplitude;
    let fft = water
        .effective_spectrum(surface.world_from_local, environment.authored_wind())
        .map_or(0.0, |config| {
            // Leave room for outward rounding when the displacement is stored in RGBA16F.
            ocean::displacement_limit(config).mul_add(1.001, 0.000_001)
                * nara_render_data_3d::world3d::CASCADE_COUNT as f32
        });
    // Include up to 1.6x coastal bathymetry shoaling amplification headroom (P2-7).
    let vertical = amplitude.max(fft) * 1.6;
    let horizontal = (amplitude * 0.5).max(fft) * 1.25;
    Vec3::new(water.size.x * 0.5, 0.0, water.size.y * 0.5)
        + Vec3::new(horizontal, vertical, horizontal)
}
