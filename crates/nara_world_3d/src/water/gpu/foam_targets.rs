use super::*;

pub(in crate::water) struct FoamTargets {
    pub(in crate::water) current: wgpu::TextureView,
    pub(in crate::water) previous: wgpu::TextureView,
    pub(in crate::water) current_residency: GpuAllocationId,
    pub(in crate::water) previous_residency: Option<GpuAllocationId>,
    pub(in crate::water) writable: bool,
}

struct FoamTile {
    entity: Entity,
    pose: FoamPose,
    region: [f64; 4],
    is_fft: bool,
    wake_lifetime: f32,
}

pub(in crate::water) struct FoamFrame {
    pub(super) view: RenderViewId,
    pub(super) residency: GpuAllocationId,
    view_mask: RenderLayers,
    tiles: Vec<FoamTile>,
}

impl WaterGpu {
    pub(in crate::water) fn has_wake_history(&self, view: RenderViewId) -> bool {
        self.foam_frames.iter().any(|frame| {
            frame.view == view
                && frame.residency.is_live()
                && frame.tiles.iter().any(|tile| tile.wake_lifetime > 0.0)
        })
    }

    pub(in crate::water) fn foam_targets(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        (view, view_mask, foam_layers, wake_layers, foam_resolution): (
            RenderViewId,
            RenderLayers,
            u32,
            u32,
            u32,
        ),
        pending: &mut [PendingWater],
        reset_geometry: bool,
    ) -> Result<FoamTargets, WgpuRenderError> {
        // The first submission and a world switch have no prior begin_frame.
        // Settle FFT residency before selecting foam history or packing uniforms.
        if let Some(draw) = pending.first() {
            self.ocean_budget
                .set_limit(draw.foam_pose.ocean_budget_bytes);
            self.wake_pool.budget.set_limit(
                crate::water::wake::wake_preset_caps(draw.foam_pose.preset).budget_bytes,
            );
        }
        self.plan_oceans(pending);
        for (index, draw) in pending.iter_mut().enumerate() {
            if let Some(config) = draw.spectrum
                && !self.prepare_ocean_maps(gpu, draw.entity, config)
            {
                draw.spectrum = None;
                draw.uniform.control[0] &= !3;
                draw.foam.layers[2] = 0;
            }
            let layer = (index as u32).min(foam_layers);
            draw.foam.layers[0] = layer;
            // P2-1: encode regular foam layer as `layer + 1` (0 = none) so wake-only Gerstner
            // surfaces never misread wake layer 0 as regular foam history.
            draw.uniform.control[1] = if layer < foam_layers { layer + 1 } else { 0 };
        }
        let fallback = || FoamTargets {
            current: self.flat_ocean.clone(),
            previous: self.flat_ocean.clone(),
            current_residency: GpuAllocationId::UNTRACKED,
            previous_residency: None,
            writable: false,
        };
        let total_layers = foam_layers + wake_layers;
        if total_layers == 0 {
            return Ok(fallback());
        }
        let backend = gpu.gpu_context().adapter().get_info().backend;
        let [pair] = match gpu.prepare_history_group(
            view,
            [(
                FOAM_LABEL,
                foam_descriptor(foam_resolution, total_layers, Some(backend)),
                reset_geometry,
            )],
        ) {
            Ok(pairs) => pairs,
            Err(WgpuRenderError::TargetsBusy) => {
                for draw in pending.iter_mut() {
                    draw.uniform.control[1] = 0;
                }
                return Ok(fallback());
            }
            Err(error) => return Err(error),
        };
        let targets = FoamTargets {
            current: pair.current.clone(),
            previous: pair
                .prev
                .cloned()
                .unwrap_or_else(|| self.flat_ocean.clone()),
            current_residency: pair.current_residency,
            previous_residency: pair.prev_residency,
            writable: true,
        };
        let foam_count = pending.len().min(foam_layers as usize);
        let foam_slice = &mut pending[..foam_count];
        self.foam_frames.retain(|frame| frame.residency.is_live());
        if pair.history_valid
            && let Some(previous) = &targets.previous_residency
            && let Some(frame) = self
                .foam_frames
                .iter()
                .find(|frame| frame.residency == *previous && frame.view_mask == view_mask)
        {
            for draw in foam_slice.iter_mut() {
                if let Some((index, tile)) = frame.tiles.iter().enumerate().find(|(_, tile)| {
                    tile.entity == draw.entity && tile.pose.matches(draw.foam_pose)
                }) {
                    // An idle layer was never written. Never read its stale texels when a source returns.
                    if !tile.is_fft && tile.wake_lifetime == 0.0 {
                        continue;
                    }
                    draw.wake_lifetime =
                        crate::water::foam::wake_lifetime(&draw.foam, tile.wake_lifetime);
                    draw.foam.previous_region = relative_region(tile.region, draw.anchor);
                    draw.foam.layers[1] = index as u32 + 1;
                    // Reset crest foam channel if switching between Gerstner and FFT while keeping wake trail.
                    let is_fft = (draw.foam.layers[2] & 1) != 0;
                    if is_fft && tile.is_fft {
                        draw.foam.layers[2] |= 2;
                    }
                }
            }
        }
        let frame = if let Some(index) = self
            .foam_frames
            .iter()
            .position(|frame| frame.residency == targets.current_residency)
        {
            &mut self.foam_frames[index]
        } else {
            self.foam_frames.push(FoamFrame {
                view,
                residency: targets.current_residency,
                view_mask,
                tiles: Vec::new(),
            });
            self.foam_frames.last_mut().expect("current foam frame")
        };
        // Associate coordinates with the writable lease. A rejected encoder never publishes
        // that lease as previous, so a retry cannot read this frame's uncommitted region.
        for draw in foam_slice.iter_mut() {
            if draw.spectrum.is_none() && draw.wake_lifetime == 0.0 {
                draw.uniform.control[1] = 0;
            }
        }
        frame.view = view;
        frame.view_mask = view_mask;
        frame.tiles.clear();
        frame.tiles.extend(foam_slice.iter().map(|draw| FoamTile {
            entity: draw.entity,
            pose: draw.foam_pose,
            region: draw.absolute_foam_region,
            is_fft: (draw.foam.layers[2] & 1) != 0,
            wake_lifetime: draw.wake_lifetime,
        }));
        Ok(targets)
    }
}

pub(in crate::water) fn foam_descriptor(
    resolution: u32,
    layers: u32,
    backend: Option<wgpu::Backend>,
) -> PooledTextureDescriptor {
    let side = resolution.max(64);
    let extent = Extent2d {
        width: side,
        height: side,
    };
    let mut descriptor = PooledTextureDescriptor::target(extent, OCEAN_FORMAT);
    descriptor.size.depth_or_array_layers = backend.map_or(layers, |backend| {
        nara_render_core::gpu::gl_safe_d2_array_layers(backend, side, side, layers)
    });
    descriptor.view_dimension = Some(ARRAY_VIEW);
    descriptor.usage = OCEAN_TEXTURE_USAGE | wgpu::TextureUsages::COPY_SRC;
    descriptor
}
