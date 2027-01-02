use super::*;

fn eligible_pose(
    world: &World,
    entity: EntityRef<'_>,
    settings: &GpuParticleEmitter3d,
    playback: &GpuParticlePlayback,
    transform: &GlobalTransform,
) -> Option<GlobalTransform> {
    if playback.mode() == GpuParticlePlaybackMode::Stopped
        || settings.capacity() == 0
        || entity
            .get::<InheritedVisibility>()
            .is_some_and(|v| !v.get())
    {
        return None;
    }
    let pose = world
        .get_resource::<nara_render_data::CameraPresentationPoses>()
        .map_or_else(
            || transform.affine(),
            |poses| poses.resolve(entity.id(), transform),
        );
    pose.is_finite().then(|| GlobalTransform::from_affine(pose))
}

// Particle positions live on the GPU. Culling by the emitter's current position
// would incorrectly hide particles that have travelled into the camera frustum.
pub(in crate::gpu::vfx) fn reactive_views(
    world: &World,
    frames: &[&RenderFramePacket],
    query: &mut CachedQuery<EmitterQuery>,
    sources: &mut Vec<(Entity, RenderLayers)>,
    views: &mut std::collections::HashSet<RenderViewId>,
) {
    sources.clear();
    sources.extend(
        query
            .iter(world)
            .filter_map(|(e, settings, _, playback, transform)| {
                if !e
                    .get::<crate::VfxLighting3d>()
                    .is_some_and(|style| style.reactive)
                {
                    return None;
                }
                eligible_pose(world, e, settings, playback, transform)?;
                Some((e.id(), e.get::<RenderLayers>().copied().unwrap_or_default()))
            }),
    );
    if sources.is_empty() {
        return;
    }
    for view in frames
        .iter()
        .flat_map(|f| f.views())
        .filter(|v| v.dimension() == ViewDimension::ThreeD)
    {
        let visible = nara_render_3d::ViewVisibility::capture(world, view);
        if sources.iter().any(|&(id, layers)| visible.sees(id, layers)) {
            views.insert(view.id);
        }
    }
}

impl GpuParticles {
    fn capture_layers(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.layers.clear();
        self.layers.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    (
                        view.id,
                        nara_render_3d::ViewVisibility::capture(world, view),
                    )
                }),
        );
    }
    pub(super) fn inspect_emitters(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        // Only capture visibility here. Inspection must never claim the simulation clock.
        self.capture_layers(world, frames);
        self.demand.clear();
        for (e, s, _, playback, transform) in self.query.iter(world) {
            if eligible_pose(world, e, s, playback, transform).is_some() {
                self.demand.push((
                    e.id(),
                    e.get::<RenderLayers>().copied().unwrap_or_default(),
                    e.get::<crate::VfxLighting3d>().is_some_and(|v| v.lit),
                ));
            }
        }
        self.demand
            .sort_unstable_by_key(|(entity, _, _)| (entity.index(), entity.to_bits()));
    }
    pub(super) fn capture_emitters(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.world.is_some_and(|id| id != world.id()) {
            self.clear_caches();
        }
        self.world = Some(world.id());
        let budget = nara_render_core::gpu::RenderMemoryPressure::budget(world);
        self.gpu_limit = budget.resolved_vfx_gpu_budget_bytes();
        self.capture = self.capture.wrapping_add(1);
        self.time = frames
            .first()
            .and_then(|frame| frame.captured_time())
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.capture_layers(world, frames);
        self.device.draws.clear();
        self.device.resolved_meshes.clear();
        self.masks.clear();
        self.degraded.clear();
        self.cursors.prune();
        self.emitters.clear();
        self.live_streams.clear();
        self.emitters.extend(self.query.iter(world).filter_map(
            |(entity, settings, clock, playback, transform)| {
                let transform = eligible_pose(world, entity, settings, playback, transform)?;
                let layers = entity.get::<RenderLayers>();
                let geometry = match settings.renderer {
                    GpuParticleRenderer3d::Billboard => ParticleGeometry::Billboard,
                    GpuParticleRenderer3d::Mesh => {
                        let slot = particle_slot(
                            entity.get::<GpuParticleMesh3d>().map(|m| &m.0),
                            settings.mesh,
                        );
                        ParticleGeometry::Mesh(
                            slot.and_then(|slot| self.meshes.resolve(world, &slot))
                                .filter(|mesh| {
                                    mesh.topology() == MeshTopology::TriangleList
                                        && !mesh.indices().is_empty()
                                }),
                        )
                    }
                    GpuParticleRenderer3d::Atlas { .. } => {
                        let slot = particle_slot(
                            entity.get::<GpuParticleAtlas3d>().map(|a| &a.0),
                            settings.atlas_texture,
                        );
                        ParticleGeometry::Atlas(
                            slot.and_then(|slot| self.images.resolve(world, &slot)),
                        )
                    }
                };
                Some(Emitter {
                    entity: entity.id(),
                    options: Options::capture(entity),
                    settings: *settings,
                    transform,
                    origin: ParticleOrigin::capture(world, entity.id()),
                    clock: clock.clone(),
                    identity: Arc::clone(playback.generation(GpuParticleDimension::ThreeD)),
                    playing: playback.is_playing(),
                    layers: layers.copied().unwrap_or_default(),
                    geometry,
                })
            },
        ));
        self.emitters
            .sort_unstable_by_key(|emitter| (emitter.entity.index(), emitter.entity.to_bits()));
        // One buffer per capture. Prefer the first non-OriginExempt emitter in entity order so
        // an exempt background emitter near the world origin does not hijack a far-away scene.
        let anchor = self
            .emitters
            .iter()
            .find(|e| !e.origin.exempt)
            .or_else(|| self.emitters.first())
            .map_or(Vec3::ZERO, |e| e.transform.translation());
        let stats = self.interactions.capture(world, anchor);
        self.diagnostics = world.get_resource::<crate::VfxBudgetDiagnostics>().cloned();
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.records().degraded_particle_pools = 0;
            diagnostics.records().particle_interactions = stats;
        }
        self.demand.clear();
        self.demand.extend(
            self.emitters
                .iter()
                .map(|e| (e.entity, e.layers, e.options.lit)),
        );
        self.collision.extract(world, frames, &self.emitters);
        self.meshes.prune();
        self.images.prune();
        if let Some(gpu) = &mut self.device.gpu {
            gpu.budget.set_limit(self.gpu_limit);
            gpu.collision.prune(&self.collision);
            if self.interactions.sdf.is_none()
                && let Some(fields) = &mut gpu.fields
            {
                fields.discard_sdf();
            }
            gpu.compact_indices.retain(|_, copy| {
                copy.geometry.strong_count() > 0 && self.capture.wrapping_sub(copy.used) <= 4
            });
            self.live_streams.extend(
                self.emitters
                    .iter()
                    .filter(|e| {
                        self.layers
                            .values()
                            .any(|mask| mask.sees(e.entity, e.layers))
                    })
                    .map(|e| e.options.stream(e.entity)),
            );
            gpu.retain_pools(
                world,
                frames,
                &self.layers,
                &budget,
                self.capture,
                &mut self.live_streams,
            );
        }
    }
}
