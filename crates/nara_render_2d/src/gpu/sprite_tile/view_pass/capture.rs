//! Packet-local geometry, texture demand and presentation lifetime.
use super::*;

impl CapturedTarget2d {
    pub(super) fn capture_geometry(
        &mut self,
        world: &World,
        scene: &ExtractedScene2d,
        frame: &RenderFramePacket,
        device: &ParticleDevice,
        empty: &SpriteBatches,
    ) {
        let effects = world.get_resource();
        let batches = world.get_resource::<SpriteBatches>();
        self.sprites = batches.map_or_else(
            || empty.clone(),
            |batches| batches.for_packet(scene, effects, frame),
        );
        self.canvas.capture(scene, effects, frame, &self.sprites);
        {
            let particles = device.prepared();
            self.geometry_error = particles
                .as_ref()
                .and_then(|particles| particles.error.clone());
            if let Err(error) = self.auxiliary.capture(
                world,
                scene,
                frame,
                &self.sprites,
                &mut self.canvas,
                particles
                    .as_ref()
                    .map_or(&[], |particles| particles.emitters.as_slice()),
            ) {
                self.auxiliary.clear();
                self.geometry_error = Some(error);
            }
        }
        self.canvas.plan(frame, &self.sprites);
    }

    pub(in crate::gpu::sprite_tile) fn read_frame_images(
        &self,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) {
        for (index, batch) in self.sprites.as_slice().iter().enumerate() {
            let runs = self.canvas.runs(index);
            if runs.is_empty() {
                continue;
            }
            let original = runs.iter().any(|run| run.needs_original());
            batch.frame_images(original).for_each(&mut *read);
        }
    }

    pub(super) fn collect_2d_mip_demands(&mut self, frame: &RenderFramePacket) {
        use nara_asset::image::{FilterMode, MipmapFilterMode};
        use nara_render_core::gpu::ImageMipDemand;
        self.mip_demands.clear();
        let merged = &mut self.mip_demands;
        let views = frame.views();
        let mut push_texture = |image: &nara_render_core::image::PreparedImageResource,
                                sampler: crate::material::SamplerDescriptor,
                                screen_px: f32| {
            let hash = image.content_hash();
            // Pin pixel art (`Nearest` / `BaseOnly`) and single-mip textures at full resolution.
            let pinned = sampler.mipmap_filter == MipmapFilterMode::BaseOnly
                || sampler.min_filter == FilterMode::Nearest
                || sampler.mag_filter == FilterMode::Nearest
                || image.mip_level_count() <= 1;
            let demand = if pinned {
                ImageMipDemand::pinned(hash)
            } else {
                let tex_extent = image.extent().width.max(image.extent().height) as f32;
                let lod = (tex_extent / screen_px.max(1.0)).max(1.0).log2().max(0.0);
                ImageMipDemand::from_lod(
                    hash,
                    lod,
                    image.mip_level_count().saturating_sub(1),
                    screen_px.clamp(1.0, 65_535.0) as u32,
                )
            };
            merged
                .entry(hash)
                .and_modify(|existing| *existing = existing.merge(demand))
                .or_insert(demand);
        };

        let has_surfaces = self.sprites.has_any_surfaces();
        let owners = self.sprites.owners.as_deref();
        let mut owner_offset = 0usize;
        for (index, batch) in self.sprites.as_slice().iter().enumerate() {
            let owner_range = owner_offset..owner_offset + batch.instances.len();
            owner_offset = owner_range.end;
            let Some(v) = frame
                .local_view_index(batch.view_index)
                .and_then(|idx| views.get(idx))
            else {
                continue;
            };
            let viewport_px = v.viewport.physical_width.max(v.viewport.physical_height) as f32;
            let vp_w = v.viewport.physical_width as f32 * 0.5;
            let vp_h = v.viewport.physical_height as f32 * 0.5;
            for run in self.canvas.runs(index) {
                let mut max_screen_px = 0.0f32;
                for inst in &batch.instances[run.range.clone()] {
                    let sx = (inst.x_axis.x * vp_w).hypot(inst.x_axis.y * vp_h) * 2.0;
                    let sy = (inst.y_axis.x * vp_w).hypot(inst.y_axis.y * vp_h) * 2.0;
                    max_screen_px = max_screen_px.max(sx.max(sy));
                }
                let screen_px = if max_screen_px > 0.0 {
                    max_screen_px
                } else {
                    viewport_px
                };
                if run.needs_original()
                    && let Some(image) = batch.image.as_ref().and_then(|texture| texture.resource())
                {
                    push_texture(image, batch.material.sampler, screen_px);
                }
                if let crate::sprite_render::batching::NormalMapState::Ready(normal) =
                    &batch.normal_map
                {
                    push_texture(normal, batch.material.sampler, screen_px);
                }
                if let Some(ext) = &batch.material_extension {
                    for (_, tex) in &ext.textures {
                        if let Some(image) = tex.resource() {
                            push_texture(image, batch.material.sampler, screen_px);
                        }
                    }
                }
                if has_surfaces
                    && let Some(batch_owners) = owners
                        .and_then(|all| all.get(owner_range.clone()))
                        .and_then(|batch| batch.get(run.range.clone()))
                {
                    for owner in batch_owners {
                        if let Some(surface) = self.sprites.surface_for(*owner, batch.kind) {
                            if let Some(crate::sprite_render::batching::NormalMapState::Ready(
                                normal,
                            )) = &surface.normal
                            {
                                push_texture(normal, batch.material.sampler, screen_px);
                            }
                            if let Some(spec) = &surface.specular_map {
                                push_texture(spec, batch.material.sampler, screen_px);
                            }
                            if let Some(mask) = &surface.mask_map {
                                push_texture(mask, batch.material.sampler, screen_px);
                            }
                        }
                    }
                }
            }
        }
        self.auxiliary
            .for_each_view_texture(frame, |image, sampler, screen_px| {
                push_texture(image, sampler, screen_px);
            });
    }
}

impl SpriteTilePass {
    fn publish_gi(&mut self, world: &World, frame: &RenderFramePacket) {
        let target = frame.target().logical_id();
        if let Some(native) = &mut self.native
            && let Some(gi) = world.get_resource::<crate::Gi2dDiagnostics>()
        {
            gi.replace(
                target,
                frame.views().iter().filter_map(|view| {
                    Some((view.id, native.gi_pending.remove(&(target, view.id))?))
                }),
            );
        }
    }

    fn publish_picks(world: &World, frame: &RenderFramePacket, capture: Option<PresentedTarget2d>) {
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.publish(frame, capture.map(|snapshot| Box::new(snapshot) as _));
        }
    }
}

impl RenderPresentationHook for SpriteTilePass {
    fn on_window_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.publish_gi(world, frame);
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        if let Some(picks) = self.recorded_picks.remove(&key) {
            self.pending_picks
                .insert((frame.presentation_target(), key.1), picks);
        }
    }

    fn on_window_discarded(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        self.pending_picks
            .remove(&(RenderTarget::Window(window), stamp));
    }

    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        if let Some(gi) = world.get_resource::<crate::Gi2dDiagnostics>().cloned()
            && let Some(mut status) = world.get_resource_mut::<crate::Gi2dStatus>()
        {
            gi.sync(&mut status);
        }
        let picks = self
            .pending_picks
            .remove(&(frame.presentation_target(), frame.presentation_stamp()));
        Self::publish_picks(world, frame, picks);
        Ok(())
    }

    fn on_image_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.publish_gi(world, frame);
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        let picks = self.recorded_picks.remove(&key);
        Self::publish_picks(world, frame, picks);
    }

    fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let target = RenderTarget::Image(image);
        self.lighting.retire_target(target);
        if let Some(gi) = world.get_resource::<crate::Gi2dDiagnostics>() {
            gi.retire(|id| id == target);
        }
        if stamp.is_none() {
            self.view_diagnostics.retain(|(id, _), _| *id != target);
        }
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, stamp);
        }
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        let target = RenderTarget::Window(window);
        self.lighting.retire_windows(Some(window));
        if let Some(gi) = world.get_resource::<crate::Gi2dDiagnostics>() {
            gi.retire(|id| id == target);
        }
        self.view_diagnostics.retain(|(id, _), _| *id != target);
        self.pending_picks
            .retain(|(pending, _), _| *pending != target);
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, None);
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        self.lighting.retire_windows(None);
        if let Some(gi) = world.get_resource::<crate::Gi2dDiagnostics>() {
            gi.retire(|id| !matches!(id, RenderTarget::Image(_)));
        }
        self.clear_capture();
        self.recorded_picks.clear();
        self.view_diagnostics
            .retain(|(id, _), _| matches!(id, RenderTarget::Image(_)));
        self.pending_picks.clear();
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.clear();
        }
    }
}
