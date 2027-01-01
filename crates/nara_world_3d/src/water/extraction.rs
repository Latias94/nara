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
        self.surfaces.extend(
            self.extraction
                .surfaces
                .drain(..)
                .map(|surface| ExtractedWater {
                    surface,
                    is_river: false,
                }),
        );
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        if self.world_id != Some(world.id()) {
            self.exclusion_query = None;
            self.river_query = None;
            self.rivers.clear();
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
                    })
                }));
        }
        self.hooks.clear();
        self.exclusions.active.clear();
        self.exclusions.stats = WorldBudgetCount3d::default();
        self.exclusion_stats = WorldBudgetCount3d::default();
        if !self.surfaces.is_empty() {
            if self.exclusion_query.is_none() {
                self.exclusion_query = QueryState::try_new(world);
            }
            if let Some(query) = &mut self.exclusion_query {
                query.update_archetypes(world);
                self.exclusions.capture_all(
                    query.iter_manual(world),
                    world.get_resource::<nara_render_data::CameraPresentationPoses>(),
                );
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
        }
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
                .filter(|(_, ExtractedWater { surface, is_river })| {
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
                            water_visible(frustum, surface, self.environment, wakes)
                        })
                })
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
                let needs_history = wakes != 0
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
                let foam_layers = if needs_history {
                    surfaces
                        .iter()
                        .take_while(|(_, surface)| !surface.is_river)
                        .count()
                        .min(gpu::FOAM_LAYERS_PER_VIEW as usize) as u32
                } else {
                    0
                };
                self.visible.insert(
                    view.id,
                    VisibleWater {
                        surfaces: surfaces.into_iter().map(|(index, _)| index).collect(),
                        foam_layers,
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
                water.foam_layers = water.foam_layers.min(remaining);
                remaining -= water.foam_layers;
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
            }
        }
        self.world_id = Some(world.id());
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
    let water = &surface.component;
    if water.infinite_ocean {
        return true;
    }
    let half = displaced_half_extents(surface, environment);
    // Kelvin wake amplitude is bounded by 0.3 * 4 per interactor in world units.
    let wake_margin = 1.2 * wakes as f32;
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
    Vec3::new(water.size.x * 0.5, 0.0, water.size.y * 0.5)
        + Vec3::new(
            (amplitude * 0.5).max(fft),
            amplitude.max(fft),
            (amplitude * 0.5).max(fft),
        )
}
