use super::*;

impl WaterFeature3d {
    pub(super) fn prepare_water(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.sync_device_epoch(gpu);
        let view = board.attachments();
        self.device.draws.clear();
        self.device.reactive_views.remove(&view.view.id);
        self.device.lighting = None;
        self.device.pending.clear();
        let Some(view_vis) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let mask = view_vis.layers();
        let origin = view.raster_origin();
        let wind_field = crate::gpu::required_wind(board.get::<nara_render_3d::WindField3d>())?;
        let globals = wind_field.globals(view.wind_origin(origin));
        let field = board.submission_field(WorldFieldShared::HYDROLOGY)?;
        let terrain_field = board.submission_field(WorldFieldShared::TERRAIN_HEIGHT)?;
        let absolute_origin = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .to_array();
        let (hydrology, hydrology_height) = field
            .as_ref()
            .and_then(|_| board.get::<WorldHydrologyFieldMetadata>())
            .map_or(([0.0; 4], 0.0), |metadata| {
                (
                    metadata.bounds.camera_relative_uv_params(absolute_origin),
                    metadata
                        .bounds
                        .camera_relative_height_offset(absolute_origin),
                )
            });
        let (terrain_height_uv, terrain_height_offset, has_terrain_height) = terrain_field
            .as_ref()
            .and_then(|_| board.get::<nara_render_3d::WorldTerrainHeightFieldMetadata>())
            .map_or(([0.0; 4], 0.0, 0.0), |metadata| {
                (
                    metadata.bounds.camera_relative_uv_params(absolute_origin),
                    metadata
                        .bounds
                        .camera_relative_height_offset(absolute_origin),
                    1.0,
                )
            });
        let frost = nara_render_data_3d::freeze_potential(self.environment.current(self.elapsed));
        let world_normal_to_view = padded_mat3(view_normal_matrix(view));
        let (cloud_shadow_bounds, cloud_shadow_direction) = board
            .get::<nara_render_3d::ProjectedLightMask>()
            .copied()
            .map_or(([0.0; 4], [0.0; 4]), |cloud| {
                (
                    cloud.relative_to(origin).uniform(),
                    (-cloud.light_direction).extend(0.0).to_array(),
                )
            });
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        let (seconds, delta) = water_clock(view.temporal.time_seconds, view.temporal.delta_seconds);
        let packet = gpu.frame_packet();
        let target_key = (packet.target().logical_id(), packet.presentation_stamp());
        let Some(visible) = self.visible.get(&view.view.id) else {
            return Ok(());
        };
        let visible_foam_layers = visible.foam_layers;
        let visible_wake_layers = visible.wake_layers;
        let visible_foam_resolution = visible.foam_resolution;
        for &index in &visible.surfaces {
            let ExtractedWater {
                surface,
                is_river,
                wake_field,
            } = &self.surfaces[index];
            let is_river = *is_river;
            let wake_field = *wake_field;
            let foam_pose = self.foam_poses[index];
            let water = surface.component;
            let mut retain_reflection = None;
            let mut stage_reflection = None;
            let reflection = self
                .reflections
                .get(&surface.entity)
                .filter(|(handle, _)| {
                    let source = RenderTarget::Image(*handle);
                    source != packet.logical_target() && source != packet.target().logical_id()
                })
                .and_then(|(handle, reflection)| {
                    let (output, exposure) =
                        reflection.sample(packet, *handle, view.view.id, gpu.device())?;
                    if reflection.retains_published_output() {
                        retain_reflection = Some(output.clone());
                    }
                    if reflection.caches_history() {
                        stage_reflection = Some((
                            *handle,
                            CachedReflectionOutput::new(
                                view.view.id,
                                gpu.device().clone(),
                                output.clone(),
                                exposure,
                            ),
                        ));
                    }
                    Some((
                        output.native_view()?.clone(),
                        exposure,
                        output.allocation_id(),
                        output.extent(),
                    ))
                });
            if let Some(output) = retain_reflection {
                gpu.retain_for_submission(output);
            }
            if let Some((handle, cached)) = stage_reflection
                && !self.device.staged_reflections.iter().any(|staged| {
                    staged.target == target_key
                        && staged.image == handle
                        && staged.transaction == view.plan.transaction.map(|t| t.id())
                })
            {
                self.device.staged_reflections.push(StagedReflection {
                    target: target_key,
                    transaction: view.plan.transaction.map(|t| t.id()),
                    image: handle,
                    output: cached,
                });
            }
            let grid = GridKey::new(water);
            let (elapsed, wind) = water.environment_inputs(self.environment, self.elapsed);
            let time = ocean_time(wave_speed(&water), elapsed);
            let waves = Gerstner::new(&water, elapsed);
            let reflection_mode = if reflection.is_some() {
                if water.planar_reflection_flip_x {
                    -1.0
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let spectrum = water.effective_spectrum(surface.world_from_local, wind);
            let patches = spectrum.map_or(Vec3::ZERO, |config| {
                Vec3::from_array(config.bands().map(|[patch, _, _, _]| patch.recip()))
            });
            let local_wind_dir = if let Some(config) = spectrum {
                config.wind_direction
            } else if let Some(wind) = wind {
                OceanSpectrumConfig::default()
                    .with_world_wind(wind, surface.local_from_world)
                    .wind_direction
            } else {
                Vec2::ZERO
            };
            let drift = if let Some(config) = spectrum {
                config.wind_direction * config.wind_speed
            } else if let Some(wind) = wind {
                let wind =
                    OceanSpectrumConfig::default().with_world_wind(wind, surface.local_from_world);
                wind.wind_direction * wind.wind_speed
            } else {
                Vec2::ZERO
            } * 0.035;
            let toward_sun_local = surface
                .local_from_world
                .transform_vector3(-view.lighting.sun_direction)
                .normalize_or(Vec3::Y);
            // The authored water surface is the phase anchor in absolute world space.
            // Keep its eye-relative lattice in f64 until each periodic GPU phase is reduced.
            let [x, _, z] = surface.local_eye(origin);
            let eye = [x, z].map(|axis| if axis.is_finite() { axis } else { 0.0 });
            let anchor = if grid.clipmap { eye } else { [0.0; 2] };
            let [x, z] = anchor;
            let phase_at = |a: f32, b: f32| x * f64::from(a) + z * f64::from(b);
            let mut band_phase = spectrum.map_or([[0.0; 4]; 3], |config| {
                config.bands().map(|[patch, _, _, _]| {
                    let patch = f64::from(patch);
                    let cycle = |axis: f64| (axis.rem_euclid(patch) / patch) as f32;
                    [cycle(x), cycle(z), 0.0, 0.0]
                })
            });
            // Anchor the periodic caustic lattice when the ocean clipmap recenters, and
            // pack local wind and sun directions into the unused `.zw` slots (+0 B ABI).
            band_phase[0][2] = (x * 2.9).rem_euclid(256.0) as f32;
            band_phase[0][3] = (z * 2.9).rem_euclid(256.0) as f32;
            band_phase[1][2] = local_wind_dir.x;
            band_phase[1][3] = local_wind_dir.y;
            band_phase[2][2] = toward_sun_local.x;
            band_phase[2][3] = toward_sun_local.z;
            let step = CLIPMAP_DIAMETER / grid.resolution as f32;
            let reach = CLIPMAP_DIAMETER * 0.5 * (1 << (CLIPMAP_RINGS - 1)) as f32;
            let mut anchored = Mat4::from(surface.world_from_local).as_dmat4();
            anchored.w_axis -= origin.as_dvec3().extend(0.0);
            anchored.w_axis += anchored.x_axis * x + anchored.z_axis * z;
            let relative_from_local = anchored.as_mat4().to_cols_array_2d();
            let mut absolute_anchor = anchored.w_axis.to_array();
            for (axis, world) in absolute_anchor.iter_mut().zip(absolute_origin) {
                *axis += world;
            }
            absolute_anchor[3] = 0.0;
            let normal_from_local = Mat3::from(surface.local_from_world.matrix3).transpose();
            let up = normal_from_local.y_axis.normalize_or(Vec3::Y);
            let wakes = select_layered_interactors(
                view.view,
                mask,
                &self.interactors,
                None,
                WAKE_MARGIN,
                |row| wake_affects_surface(row, surface, up),
            )
            .relative_to(origin);
            let interactor_count = wakes.rows().len() as u32;
            let absolute_foam_region = foam_region(water, eye);
            let region = relative_region(absolute_foam_region, anchor);
            let threshold = spectrum.map_or(0.0, |config| config.foam_threshold);
            let fft = u32::from(spectrum.is_some());
            let has_fft_waves = spectrum.is_some_and(|c| {
                c.amplitude_scale > 0.0 && (c.wind_speed > 0.0 || c.swell_strength > 0.0)
            });
            let control_flags =
                fft | (u32::from(has_fft_waves && water.wave_self_shadow && !is_river) << 1);
            // World-stable 32 m periodic phase keeps procedural foam rings anchored during clipmap pans.
            let foam_anchor_x = x.rem_euclid(32.0) as f32;
            let foam_anchor_z = z.rem_euclid(32.0) as f32;
            let layer = self.device.pending.len() as u32;
            let size = if grid.clipmap {
                Vec2::splat(CLIPMAP_DIAMETER)
            } else {
                water.size
            };
            let hook = self.hooks.get(&surface.entity);
            let dominant_k = spectrum.map_or(waves.frequency.max(0.08), |config| {
                let (peak, _) = config.peak_and_alpha();
                (peak * peak / 9.81).clamp(0.04, 4.0)
            });
            let mut uniform = WaterUniform {
                wind_tile: if water.use_world_wind && wind_field.authored {
                    let mut tile = globals.wind_tile;
                    tile[3] *= (globals.wind[2] / 6.0).min(1.0);
                    tile
                } else {
                    [0.; 4]
                },
                wake_region: [0.0; 4],
                terrain_height_uv,
                terrain_height_meta: [
                    terrain_height_offset,
                    if is_river { 0.0 } else { has_terrain_height },
                    dominant_k,
                    0.0,
                ],
                relative_from_local,
                normal_from_local: padded_mat3(normal_from_local),
                world_normal_to_view,
                region: view.render_region(),
                attachment: [width, height, width.recip(), height.recip()],
                geometry: [size.x, size.y, grid.resolution as f32, waves.amplitude],
                phase: [
                    periodic_phase(
                        f64::from(waves.phase[0]) - f64::from(waves.frequency) * phase_at(0.8, 0.6),
                    ),
                    periodic_phase(
                        f64::from(waves.phase[1])
                            - f64::from(waves.frequency * 1.91) * phase_at(-0.6, 0.8),
                    ),
                    periodic_phase(
                        f64::from(waves.phase[2])
                            - f64::from(waves.frequency * 3.23) * phase_at(0.28, -0.96),
                    ),
                    waves.frequency,
                ],
                band_phase,
                ring_anchors: std::array::from_fn(|ring| {
                    let step = f64::from(step) * f64::from(1_u32 << ring);
                    let [fx, fz] = eye.map(|axis| (axis / step).floor());
                    [
                        (fx * step - x) as f32,
                        (fz * step - z) as f32,
                        fx.rem_euclid(2.0) as f32,
                        fz.rem_euclid(2.0) as f32,
                    ]
                }),
                shore_phase: [
                    phase_at(0.72, 0.51),
                    phase_at(8.1, 5.3),
                    phase_at(0.0, 6.7),
                    phase_at(13.4, -9.7),
                ]
                .map(periodic_phase),
                caustic_phase: [
                    periodic_phase(self.phase.flow),
                    periodic_phase(self.phase.ripple),
                    frost,
                    if is_river { 1.0 } else { 0.0 },
                ],
                detail_phase: [
                    periodic_phase(phase_at(4.6, 0.0)),
                    periodic_phase(4.0 * phase_at(0.62, -0.74)),
                    waves.phase[0],
                    toward_sun_local.y,
                ],
                shallow: rgb(water.shallow_color)
                    .min(Vec3::ONE)
                    .extend(foam_anchor_x)
                    .to_array(),
                deep: rgb(water.deep_color)
                    .min(Vec3::ONE)
                    .extend(foam_anchor_z)
                    .to_array(),
                absorption: water
                    .absorption
                    .map(|value| finite(value, 0.0).max(0.0))
                    .extend(0.0)
                    .to_array(),
                foam: rgb(water.foam_color)
                    .min(Vec3::ONE)
                    .extend(finite(water.foam_depth, 0.35).max(0.0))
                    .to_array(),
                optical: [
                    finite(water.refraction_strength, 0.025).clamp(0.0, 1.0),
                    finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
                    finite(water.roughness, 0.16).clamp(0.045, 1.0),
                    reflection_mode,
                ],
                subsurface: rgb(water.subsurface_color).extend(0.0).to_array(),
                ocean: patches
                    .extend(spectrum.map_or(0.0, |config| config.foam_strength))
                    .to_array(),
                wave: [
                    threshold,
                    seconds,
                    spectrum.map_or(0.65, |config| config.caustic_strength),
                    spectrum.map_or(0.0, |config| config.resolution as f32),
                ],
                clipmap: [(eye[0] - x) as f32, (eye[1] - z) as f32, step, reach],
                foam_region: region,
                control: [
                    control_flags,
                    layer,
                    interactor_count,
                    if grid.clipmap { CLIPMAP_RINGS } else { 0 },
                ],
                reflection: [
                    finite(water.ssr_strength, Water3d::default().ssr_strength).clamp(0.0, 1.0),
                    reflection
                        .as_ref()
                        .map_or(1.0, |(_, exposure, _, _)| *exposure),
                    hydrology_height,
                    0.0,
                ],
                sky_horizon: view.lighting.sky_horizon.to_vec3().extend(0.0).to_array(),
                sky_zenith: view.lighting.sky_zenith.to_vec3().extend(0.0).to_array(),
                cloud_shadow_bounds,
                cloud_shadow_direction,
                hydrology,
                origin_count: absolute_anchor.map(|axis| axis as f32),
                custom_params: hook.map_or([0.0; 4], |(_, params)| {
                    params.custom_params.to_array().map(|v| finite(v, 0.0))
                }),
                pixel: PixelWater::new(water, absolute_origin),
                exclusions: Default::default(),
                // Reflection history retains the reconstructed display output. Its
                // published extent is independent of this view's raster scale.
                jitter_pixels: [view.jitter_pixels.x, view.jitter_pixels.y, 0., 0.],
                planar_region: reflection.as_ref().map_or_else(
                    nara_render_core::gpu::RegionUniform::zeroed,
                    |(_, _, _, size)| nara_render_core::gpu::RegionUniform {
                        active_rect: [0, 0, size.width, size.height],
                        allocation: [size.width, size.height, 0, 0],
                    },
                ),
            };
            let exclusion_stats = uniform.pack_exclusions(
                &self.exclusions,
                origin,
                water.render_layers,
                &mut self.exclusion_scratch,
            );
            self.exclusion_stats
                .record(exclusion_stats.submitted, exclusion_stats.applied);
            let foam = FoamUniform {
                relative_from_local,
                up: up.extend(threshold).to_array(),
                region,
                previous_region: [0.0; 4],
                patch_inv: patches
                    .extend(finite(water.foam_decay_rate, 0.85).clamp(0.0, 32.0))
                    .to_array(),
                band_phase,
                drift_time: [drift.x, drift.y, delta, seconds],
                layers: [layer, 0, fft, interactor_count],
            };
            let water_y_abs =
                absolute_origin[1] + f64::from(surface.world_from_local.translation.y - origin.y);
            let entity_abs_xz = [
                absolute_origin[0] + f64::from(surface.world_from_local.translation.x - origin.x),
                absolute_origin[2] + f64::from(surface.world_from_local.translation.z - origin.z),
            ];
            self.device.pending.push(PendingWater {
                entity: surface.entity,
                render_layers: water.render_layers,
                is_river,
                grid,
                uniform,
                foam,
                wake_lifetime: foam::wake_lifetime(&foam, 0.0),
                anchor,
                water_y_abs,
                entity_abs_xz,
                absolute_foam_region,
                foam_pose,
                wakes,
                wake_field,
                assigned_wake_layer: None,
                reflection: reflection.map(|(view, _, residency, _)| (view, residency)),
                spectrum,
                time,
            });
        }
        if self.device.pending.is_empty() {
            return Ok(());
        }
        self.water_bearing_targets.insert(target_key);
        let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
            return Err(WgpuRenderError::InvalidTarget(
                "Water3d requires opaque color and depth snapshots",
            ));
        };
        let scene_lighting =
            gpu.scene_lighting_layout()
                .cloned()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "Water3d requires the scene lighting layout",
                ))?;
        let target = crate::gpu::PipelineKey::from(view);
        let ocean_limit = self
            .device
            .pending
            .first()
            .map(|draw| draw.foam_pose.ocean_budget_bytes);
        let preset = self
            .device
            .pending
            .first()
            .map(|draw| draw.foam_pose.preset);
        let has_grid = self.device.pending.iter().any(|draw| !draw.is_river);
        let has_river = self.device.pending.iter().any(|draw| draw.is_river);
        self.ensure_device_gpu(gpu, &scene_lighting, ocean_limit, preset)?;
        let state = self.device.gpu.as_mut().expect("water GPU state");
        // 10B-8: decouple surface admission from `self.device.gpu.is_none()` so Frame 0 FFT
        // construction inside `compute()` never bypasses surface admission in `prepare_water`.
        for (present, is_river) in [(has_grid, false), (has_river, true)] {
            if present && !state.admitted_surfaces.contains(&(target, is_river)) {
                gpu::admit_surface(gpu.gpu_context().into(), Some(target), is_river)?;
                state.admitted_surfaces.insert((target, is_river));
            }
        }
        for draw in &mut self.device.pending {
            if let Some(config) = draw.spectrum
                && !state.admit_ocean(gpu, draw.entity, config)
            {
                // Preserve geometry and shading with the configured Gerstner waves.
                draw.spectrum = None;
                draw.uniform.control[0] &= !3;
                draw.foam.layers[2] = 0;
            }
        }
        let targets = state.foam_targets(
            gpu,
            (
                view.view.id,
                mask,
                visible_foam_layers,
                visible_wake_layers,
                visible_foam_resolution,
            ),
            &mut self.device.pending,
            view.temporal.reset_geometry,
        )?;
        // Water-2B Pillar A: Step 2D SWE dynamic vessel wakes & pack into dedicated wake_layers
        // BEFORE packing WaterUniform bytes and BEFORE FoamCompute::update (zero aliasing).
        if targets.writable && visible_wake_layers > 0 {
            let view_vis = &self.extraction.view_layers[&view.view.id];
            let mut wake_ordinal = 0u32;
            for draw in &mut self.device.pending {
                if wake_ordinal >= visible_wake_layers {
                    break;
                }
                let Some(cfg) = draw.wake_field else {
                    continue;
                };
                if draw.is_river {
                    continue;
                }
                let caps = wake::wake_preset_caps(draw.foam_pose.preset);
                let sim_res = cfg.resolved_resolution(caps.max_wake_resolution);
                let wake_layer = visible_foam_layers + wake_ordinal;
                let anchor_abs_xz = match cfg.anchor {
                    crate::WaterWakeAnchor3d::Camera => [absolute_origin[0], absolute_origin[2]],
                    crate::WaterWakeAnchor3d::Entity => draw.entity_abs_xz,
                };
                let sanitized = cfg.sanitized();
                let dx = f64::from(sanitized.domain_size_m) / f64::from(sim_res);
                let target_origin = wake::toroidal_origin_texel(anchor_abs_xz, dx, sim_res);
                let domain_min_abs = [target_origin[0] as f64 * dx, target_origin[1] as f64 * dx];
                // 10B-7: sort vessels deterministically by (dist_sq, entity) before max_vessels cap.
                let surface_layers = draw.render_layers;
                wake::select_domain_vessels(
                    &self.wake_sources,
                    anchor_abs_xz,
                    domain_min_abs,
                    draw.water_y_abs,
                    f64::from(sanitized.domain_size_m),
                    caps.max_vessels,
                    |src| {
                        wake::wake_vessel_accepted(
                            sanitized.anchor,
                            view_vis,
                            surface_layers,
                            src.entity,
                            src.render_layers,
                        )
                    },
                    &mut self.wake_vessel_candidates,
                    &mut self.wake_vessel_scratch,
                );
                let wake_key =
                    wake::WakeDomainKey::for_surface(sanitized.anchor, view.view.id, draw.entity);
                if let Some(dom) =
                    state
                        .wake_pool
                        .get_or_create(gpu, &state.wake, wake_key, sim_res, state.frame)
                {
                    let abs_region = dom.step_and_pack(
                        gpu,
                        &state.wake,
                        wake::WakeStepInput {
                            cfg: &sanitized,
                            anchor_abs_xz,
                            dt_frame: delta,
                            reset_geometry: view.temporal.reset_geometry,
                            vessels: &self.wake_vessel_scratch,
                            readout_view: &targets.current,
                            readout_id: targets.current_residency,
                            readout_res: visible_foam_resolution,
                            readout_layer: wake_layer,
                        },
                    )?;
                    draw.uniform.wake_region = [
                        (abs_region[0] - absolute_origin[0]) as f32,
                        (abs_region[1] - absolute_origin[2]) as f32,
                        abs_region[2] as f32,
                        abs_region[3] as f32,
                    ];
                    // Pack wake_layer + 1 into bits [8..16], preserving bit 0 strictly for FFT (P0-4).
                    draw.uniform.control[0] =
                        (draw.uniform.control[0] & !(0xff << 8)) | ((wake_layer + 1) << 8);
                    draw.assigned_wake_layer = Some(wake_layer);
                    wake_ordinal += 1;
                }
            }
        }
        for draw in &mut self.device.pending {
            let prev = if draw.foam.layers[1] != 0 {
                self.device
                    .foam_history_tracker
                    .current((view.view.id, draw.entity))
            } else {
                foam::FoamChannelHistory::default()
            };
            let (cap_step, air_step, next_cap_accum, next_air_accum) =
                prev.advance_decay(draw.foam.patch_inv[3], draw.foam.drift_time[2]);
            draw.foam.band_phase[0][2] = draw.spectrum.map_or(0.0, |c| c.foam_strength);
            draw.foam.band_phase[1][2] = cap_step;
            draw.foam.band_phase[1][3] = air_step;
            draw.foam.band_phase[2][2] = if prev.had_fft_crests { 1.0 } else { 0.0 };
            let next_had_fft_crests = if let Some(cfg) = draw.spectrum {
                let wrote_crests = cfg.foam_strength > 0.0
                    && cfg.amplitude_scale > 0.0
                    && (cfg.wind_speed > 0.0 || cfg.swell_strength > 0.0);
                wrote_crests || (prev.had_fft_crests && draw.foam.layers[1] != 0)
            } else {
                false
            };
            self.device.foam_history_tracker.stage(
                target_key,
                (view.view.id, draw.entity),
                foam::FoamChannelHistory {
                    cap_decay_accum: next_cap_accum,
                    air_decay_accum: next_air_accum,
                    had_fft_crests: next_had_fft_crests,
                },
            );
        }
        let limits = gpu.device().limits();
        let layout = WaterUploadLayout::new(&limits);
        let size = layout
            .stride
            .checked_mul(self.device.pending.len())
            .filter(|&bytes| bytes <= u32::MAX as usize && bytes as u64 <= limits.max_buffer_size)
            .ok_or(WgpuRenderError::Capacity("water parameters"))?;
        self.bytes.clear();
        self.bytes
            .try_reserve(size)
            .map_err(|_| WgpuRenderError::Capacity("water parameters"))?;
        self.bytes.resize(size, 0);
        for (draw, bytes) in self
            .device
            .pending
            .iter()
            .zip(self.bytes.chunks_exact_mut(layout.stride))
        {
            layout.pack(draw, bytes);
        }
        let (source, parameters) = state.upload_parameters(gpu, &self.bytes)?;
        self.device.lighting = Some(state.cache.lighting.prepare(gpu, view, board)?);
        state.begin_bindings();
        let mut reactive_draws = Vec::with_capacity(self.device.pending.len());
        for (ordinal, draw) in self.device.pending.drain(..).enumerate() {
            let offset = ordinal * layout.stride;
            let (index, count, ring_start, vertices) = if draw.is_river {
                let Some(river) = self.rivers.get_mut(&draw.entity) else {
                    continue;
                };
                let buffers = river.buffers(gpu)?;
                (buffers.indices, buffers.count, 0, Some(buffers.vertices))
            } else {
                let grid = state.grid(gpu, draw.grid)?;
                (grid.indices.clone(), grid.count, grid.ring_start, None)
            };
            let hook = self.hooks.get(&draw.entity).map(|(shader, _)| shader);
            if !state
                .cache
                .resident(target, draw.is_river, false, false, hook)
            {
                gpu::admit_surface(gpu.gpu_context().into(), Some(target), draw.is_river)?;
            }
            let pipeline = state.cache.pipeline(
                gpu.device(),
                EffectPsoView3d {
                    color_format: view.color_format,
                    depth_format: Some(view.depth_format),
                    sample_count: view.sample_count,
                },
                draw.is_river,
                false,
                false,
                hook,
            );
            let (displacement, normal, ocean_id) = if let Some(config) = draw.spectrum {
                let maps = state.ocean(
                    gpu,
                    draw.entity,
                    ocean::OceanUniform::new(config, draw.time),
                    (&source, (offset + layout.ocean) as u64),
                );
                (
                    maps.displacement.clone(),
                    maps.normal.clone(),
                    Some(maps.allocation.id()),
                )
            } else {
                (state.flat_ocean.clone(), state.flat_ocean.clone(), None)
            };
            let use_foam = targets.writable
                && (draw.spectrum.is_some() || draw.wake_lifetime > 0.0)
                && draw.foam.layers[0] < visible_foam_layers;
            let use_foam_tex = use_foam || draw.assigned_wake_layer.is_some();
            let foam = if use_foam_tex {
                &targets.current
            } else {
                &state.flat_ocean
            }
            .clone();
            let hydrology_view = field.as_ref().map_or_else(
                || state.flat_hydrology.clone(),
                |field| field.texture.target.view.clone(),
            );
            let hydrology_residency = field.as_ref().and_then(|field| field.texture.allocation_id);
            let terrain_height_view = terrain_field.as_ref().map_or_else(
                || state.flat_hydrology.clone(),
                |field| field.texture.target.view.clone(),
            );
            let terrain_height_residency = terrain_field
                .as_ref()
                .and_then(|field| field.texture.allocation_id);
            let reactive_binding_key = gpu::WaterReactiveBindingKey {
                textures: [
                    displacement.clone(),
                    normal.clone(),
                    foam.clone(),
                    hydrology_view.clone(),
                    wind_field.noise.clone(),
                    terrain_height_view.clone(),
                ],
                residency: [
                    ocean_id,
                    use_foam_tex.then_some(targets.current_residency),
                    hydrology_residency,
                    Some(wind_field.noise_residency),
                    terrain_height_residency,
                ],
            };
            let (reflection, reflection_residency) = draw
                .reflection
                .map_or_else(|| (color.clone(), None), |(view, id)| (view, Some(id)));
            let textures = [
                color.clone(),
                depth.clone(),
                reflection,
                displacement,
                normal,
                foam.clone(),
                targets.previous.clone(),
                hydrology_view,
                wind_field.noise.clone(),
                terrain_height_view,
            ];
            let residency = [
                view.opaque_scene_color_residency,
                view.opaque_depth_residency,
                reflection_residency,
                ocean_id,
                use_foam_tex.then_some(targets.current_residency),
                targets.previous_residency,
                hydrology_residency,
                Some(wind_field.noise_residency),
                terrain_height_residency,
            ];
            let binding = state.bind(
                gpu.device(),
                &parameters,
                WaterBindingKey {
                    textures,
                    residency,
                },
            );
            let wake_offset = (offset + layout.wakes) as u32;
            if use_foam {
                state.foam_jobs.push((
                    binding.foam,
                    [(offset + layout.foam) as u32, wake_offset],
                    visible_foam_resolution,
                ));
            }
            let bindings = binding.group;
            let offsets = [offset as u32, wake_offset];
            reactive_draws.push(WaterReactiveDraw {
                pipeline: None,
                bindings: None,
                parameters: parameters.clone(),
                binding_key: reactive_binding_key,
                index: index.clone(),
                vertices: vertices.clone(),
                count,
                ring_start,
                ring_count: draw.uniform.control[3],
                offsets,
            });
            self.device.draws.push(WaterDraw {
                pipeline,
                entity: draw.entity,
                foam,
                foam_layer: (use_foam && draw.uniform.control[1] > 0)
                    .then(|| draw.uniform.control[1] - 1),
                wake_layer: draw.assigned_wake_layer,
                bindings,
                index,
                vertices,
                count,
                ring_start,
                ring_count: draw.uniform.control[3],
                offsets,
            });
        }
        if !reactive_draws.is_empty() {
            self.device.reactive_views.insert(
                view.view.id,
                WaterReactiveView {
                    raster_sample_count: view.sample_count,
                    draws: reactive_draws,
                },
            );
        }
        state.foam.update(gpu, &state.foam_jobs);
        state.foam_jobs.clear();
        gpu.record_draw_calls(
            self.device
                .draws
                .iter()
                .map(|d| 1 + usize::from(d.ring_count > 1))
                .sum(),
        );
        if targets.writable {
            gpu.mark_history_written(view.view.id, foam::FOAM_LABEL);
        }
        Ok(())
    }
}
pub(super) fn periodic_phase(radians: f64) -> f32 {
    radians.rem_euclid(std::f64::consts::TAU) as f32
}

fn view_normal_matrix(view: &RenderFeature3dView<'_>) -> Mat3 {
    if let Some(matrix) = view
        .view
        .mapping_3d()
        .and_then(|mapping| mapping.world_to_view_normal_matrix())
    {
        return matrix;
    }
    let clip_to_relative = view.raster_relative_world_to_clip.inverse();
    let near = clip_to_relative.project_point3(Vec3::Z);
    let right = (clip_to_relative.project_point3(Vec3::X + Vec3::Z) - near).normalize_or(Vec3::X);
    let up = (clip_to_relative.project_point3(Vec3::Y + Vec3::Z) - near).normalize_or(Vec3::Y);
    Mat3::from_cols(right, up, right.cross(up)).transpose()
}

fn water_clock(time: f64, delta: f32) -> (f32, f32) {
    (
        crate::gpu::finite(time as f32, 0.),
        crate::gpu::finite(delta, 0.).clamp(0., 3600.),
    )
}
#[test]
fn water_clock_stays_finite_and_continuous() {
    assert_eq!(water_clock(2048.25, 0.25), (2048.25, 0.25));
    assert_eq!(water_clock(f64::INFINITY, f32::NAN), (0., 0.));
}
