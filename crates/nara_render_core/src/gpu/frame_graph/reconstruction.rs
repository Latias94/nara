use super::*;
use crate::{
    ImageRegion,
    gpu::{
        REACTIVE_MASK_FORMAT, ReactiveMaskWrite, Reconstruct, ReconstructionBinding,
        ReconstructionHistory as History, ReconstructionHistoryBinding as Owner,
        ReconstructionMode as Mode, ReconstructionSources, ReconstructionTexture, RegionTexture,
        RegionUniform, ResolvedViewPlan, TemporalBinding, TemporalExposure, TemporalInputs,
        TemporalViewId,
    },
};

#[derive(Default, Hash, PartialEq, Eq)]
pub(super) struct ViewExtras {
    pub(super) overlays: Vec<ReactiveMaskWrite>,
    nodes: Vec<ReconstructNode>,
    pub(super) exposures: Vec<(usize, RegionTexture)>,
    pub(super) histories: Vec<(
        ResourceId,
        PersistentTextureKey,
        PooledTextureDescriptor,
        bool,
    )>,
}
#[derive(Hash, PartialEq, Eq)]
struct ReconstructNode {
    color: RegionTexture,
    output: RegionTexture,
    temporal: Option<TemporalNode>,
}
#[derive(Hash, PartialEq, Eq)]
struct TemporalNode {
    depth: RegionTexture,
    motion: RegionTexture,
    reactive: RegionTexture,
    display: Option<RegionTexture>,
    exposure_bits: [u32; 2],
    history: Owner,
}
use crate::gpu::REACTIVE_MASK;
impl ViewGraph<'_> {
    pub fn resolved_view_plan(&self) -> &ResolvedViewPlan {
        &self.plan
    }
    pub fn render_region(&self) -> ImageRegion {
        let r = self.plan.resolution;
        ImageRegion {
            active: r.render_rect,
            allocation: r.render_allocation,
        }
    }
    /// Declare the returned output in the next writer and include previous in its reads.
    /// The graph publishes the new SSA version only when the pass declares that output.
    pub fn reactive_mask_write(&mut self) -> Result<ReactiveMaskWrite, WgpuRenderError> {
        if self.pending_mask.is_some() {
            return Err(WgpuRenderError::InvalidTarget("unpublished reactive write"));
        }
        let region = self.render_region();
        let write = match self.reactive {
            None => ReactiveMaskWrite::ClearZero {
                output: RegionTexture {
                    texture: self.transient(
                        REACTIVE_MASK,
                        PooledTextureDescriptor::target(region.allocation, REACTIVE_MASK_FORMAT),
                    ),
                    region,
                },
            },
            Some(previous) => ReactiveMaskWrite::LoadMax {
                previous,
                output: RegionTexture {
                    texture: self.next_version(previous.texture),
                    region,
                },
            },
        };
        self.pending_mask = Some(write);
        Ok(write)
    }
    pub fn final_reactive_mask(&mut self) -> Result<RegionTexture, WgpuRenderError> {
        if self.pending_mask.is_some() {
            return Err(WgpuRenderError::InvalidTarget("unpublished reactive write"));
        }
        if let Some(mask) = self.reactive {
            return Ok(mask);
        }
        let mask = self.reactive_mask_write()?.output();
        self.append(
            PassId("nara.reactive.zero"),
            FrameNode::ClearTransparent,
            &[],
            &[mask.texture.resource],
        );
        Ok(mask)
    }
    pub fn set_reconstruction_sources(
        &mut self,
        sources: ReconstructionSources,
    ) -> Result<(), WgpuRenderError> {
        if self.reconstruction.is_some() {
            return Err(WgpuRenderError::InvalidTarget(
                "duplicate reconstruction inputs",
            ));
        }
        if let Some(exposure) = sources.exposure.display_exposure {
            self.extras.exposures.push((self.view, exposure));
        }
        self.reconstruction = Some(sources);
        Ok(())
    }
    pub(super) fn finish_reconstruction(
        &mut self,
        passes: &RenderPassRegistry,
        needs_seed: bool,
    ) -> Result<(), WgpuRenderError> {
        let mode = self.plan.reconstruction;
        if mode == Mode::Identity {
            return Ok(());
        }
        let req = if matches!(mode, Mode::External(_)) {
            crate::gpu::ReconstructionRequirements {
                output: wgpu::TextureFormat::Rgba16Float,
                history: None,
                usage: wgpu::TextureUsages::empty(),
            }
        } else {
            passes
                .reconstruction()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "missing reconstruction pass",
                ))?
                .requirements(&self.plan)?
        };
        let r = self.plan.resolution;
        let color = RegionTexture {
            texture: self.scene_color(),
            region: self.render_region(),
        };
        let region = ImageRegion {
            active: r.display_rect,
            allocation: r.display_allocation,
        };
        let mut reads = vec![color.texture.resource];
        let mut writes = Vec::new();
        let mut prior = None;
        let candidate = if let Some(formats) = req.history {
            if formats.color != req.output
                || !matches!(mode, Mode::BuiltinTier0 | Mode::BuiltinTier1)
                || formats.statistics.is_some() != (mode == Mode::BuiltinTier1)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "incompatible reconstruction history",
                ));
            }
            let view = self.packet.views()[self.view].id;
            let target = self.packet.temporal_target();
            let mut history = |previous: bool| {
                let mut texture = |slot, format| {
                    let mut desc = PooledTextureDescriptor::target(region.allocation, format);
                    desc.usage |= req.usage;
                    let key = PersistentTextureKey { view, slot, target };
                    let resource = if previous {
                        self.graph.import_read_only(slot)
                    } else {
                        self.history.push(HistoryGroup {
                            requests: vec![(key, desc)],
                            optional: false,
                        });
                        let output = self.graph.import_write_once(slot);
                        writes.push(output);
                        output
                    };
                    self.extras.histories.push((resource, key, desc, previous));
                    RegionTexture {
                        region,
                        texture: GraphTextureHandle {
                            resource,
                            key: GraphResourceKey::new("nara.reconstruct", slot),
                        },
                    }
                };
                History {
                    color: texture("reconstruction.hdr", formats.color),
                    depth: texture("reconstruction.depth", formats.depth),
                    statistics: formats
                        .statistics
                        .map(|f| texture("reconstruction.statistics", f)),
                }
            };
            let candidate = history(false);
            if !self.plan.reset.upscaler
                && self.plan.sampling.previous.is_some()
                && self
                    .reconstruction
                    .is_some_and(|src| src.previous.is_none())
            {
                prior = Some(history(true));
            }
            Some(candidate)
        } else {
            None
        };
        // A stored, unsharpened HDR version can be sampled directly by the D chain.
        let direct = self
            .packet
            .view_override::<nara_render_settings::TemporalCameraRequest>(
                self.packet.views()[self.view].id,
            )
            // An explicit plan without camera quality metadata owns its output contract.
            // A downstream scope seed copies from this read-only version into a new texture.
            .is_none_or(|c| {
                c.sharpen_strength == 0.
                    && !needs_seed
                    && !matches!(self.packet.views()[self.view].load, ViewLoadOp::Load)
            });
        let output = if let Some(h) = candidate.filter(|_| direct) {
            h.color
        } else {
            let mut desc = PooledTextureDescriptor::target(region.allocation, req.output);
            desc.usage |= req.usage;
            let texture = self.transient(
                GraphResourceKey::new("nara.reconstruct", "reconstructed"),
                desc,
            );
            writes.push(texture.resource);
            RegionTexture { region, texture }
        };
        let temporal = if mode == Mode::Spatial {
            None
        } else {
            let mut src = self
                .reconstruction
                .ok_or(WgpuRenderError::InvalidTarget("missing temporal inputs"))?;
            if self.plan.reset.upscaler {
                src.previous = None;
            } else {
                src.previous = src.previous.or(prior);
            }
            let e = src.exposure;
            if self.plan.transaction.is_none()
                || ![e.scene_pre_exposure, e.previous_pre_exposure]
                    .iter()
                    .all(|v| v.is_finite() && *v > 0.)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing transaction or invalid pre-exposure",
                ));
            }
            let reactive = self.final_reactive_mask()?;
            reads.extend([
                src.depth.texture.resource,
                src.motion.texture.resource,
                reactive.texture.resource,
            ]);
            reads.extend(e.display_exposure.map(|s| s.texture.resource));
            let history = match (mode, candidate) {
                (Mode::External(_), None) if src.previous.is_none() => Owner::External,
                (_, Some(candidate)) => {
                    if let Some(prev) = src.previous {
                        if prev.statistics.is_some() != candidate.statistics.is_some() {
                            return Err(WgpuRenderError::InvalidTarget(
                                "previous history tier mismatch",
                            ));
                        }
                        reads.extend([prev.color.texture.resource, prev.depth.texture.resource]);
                        reads.extend(prev.statistics.map(|s| s.texture.resource));
                    }
                    Owner::Builtin {
                        previous: src.previous,
                        candidate,
                    }
                }
                _ => {
                    return Err(WgpuRenderError::InvalidTarget(
                        "missing or unexpected builtin history",
                    ));
                }
            };
            Some(TemporalNode {
                depth: src.depth,
                motion: src.motion,
                reactive,
                display: e.display_exposure,
                exposure_bits: [
                    e.scene_pre_exposure.to_bits(),
                    e.previous_pre_exposure.to_bits(),
                ],
                history,
            })
        };
        let index = self.extras.nodes.len();
        self.extras.nodes.push(ReconstructNode {
            color,
            output,
            temporal,
        });
        self.append(
            PassId("nara.reconstruct"),
            FrameNode::Reconstruct {
                view: self.view,
                index,
            },
            &reads,
            &writes,
        );
        self.color = output.texture.resource;
        Ok(())
    }
}
#[cfg(not(target_family = "wasm"))]
impl FramePlan {
    pub(in crate::gpu) fn adapter_resources(
        &self,
        view: usize,
    ) -> Option<
        crate::gpu::external_upscaler::UpscalerResources<
            crate::gpu::external_upscaler::UpscalerTextureSpec,
        >,
    > {
        use crate::gpu::external_upscaler::{UpscalerResources, UpscalerTextureSpec};
        let index = self
            .graph
            .passes()
            .iter()
            .find_map(|pass| match pass.node {
                FrameNode::Reconstruct { view: v, index } if v == view => Some(index),
                _ => None,
            })?;
        let node = &self.declaration.extras.nodes[index];
        let t = node.temporal.as_ref()?;
        let spec = |r: RegionTexture| {
            let slot = self.graph.slot(r.texture.resource)?;
            let d = self.graph.slot_descriptors()[slot];
            let allocation = r.region.allocation;
            (d.size.width == allocation.width
                && d.size.height == allocation.height
                && RegionUniform::try_from(r.region).is_ok())
            .then_some(UpscalerTextureSpec {
                format: d.format,
                usage: d.usage,
            })
        };
        Some(UpscalerResources {
            color: spec(node.color)?,
            depth: spec(t.depth)?,
            motion: spec(t.motion)?,
            reactive: spec(t.reactive)?,
            exposure: spec(t.display?)?,
            output: spec(node.output)?,
        })
    }
}
impl<'a> GraphBindings<'a> {
    pub(in crate::gpu) fn mask(self, index: usize) -> ReactiveMaskWrite {
        self.plan.declaration.extras.overlays[index]
    }
    pub(in crate::gpu) fn reconstruct(
        self,
        index: usize,
        view: TemporalViewId,
        plan: ResolvedViewPlan,
    ) -> Result<ReconstructionBinding<'a>, WgpuRenderError> {
        let node = &self.plan.declaration.extras.nodes[index];
        let texture = |t: RegionTexture| {
            let target = self.bind(t.texture.resource)?.target;
            if target.extent != t.region.allocation || RegionUniform::try_from(t.region).is_err() {
                return Err(WgpuRenderError::InvalidTarget(
                    "invalid reconstruction region",
                ));
            }
            Ok(ReconstructionTexture {
                target,
                region: t.region,
            })
        };
        let history = |h: History| -> Result<_, WgpuRenderError> {
            Ok(History {
                color: texture(h.color)?,
                depth: texture(h.depth)?,
                statistics: h.statistics.map(texture).transpose()?,
            })
        };
        let temporal = if let Some(t) = &node.temporal {
            let inputs = TemporalInputs {
                depth: texture(t.depth)?,
                motion: texture(t.motion)?,
                reactive: texture(t.reactive)?,
                exposure: TemporalExposure {
                    scene_pre_exposure: f32::from_bits(t.exposure_bits[0]),
                    previous_pre_exposure: f32::from_bits(t.exposure_bits[1]),
                    display_exposure: t.display.map(texture).transpose()?,
                },
            };
            let history = match t.history {
                Owner::External => Owner::External,
                Owner::Builtin {
                    previous,
                    candidate,
                } => Owner::Builtin {
                    previous: previous
                        .filter(|prev| {
                            [Some(prev.color), Some(prev.depth), prev.statistics]
                                .into_iter()
                                .flatten()
                                .all(|t| self.bind(t.texture.resource).is_ok())
                        })
                        .map(history)
                        .transpose()?,
                    candidate: history(candidate)?,
                },
            };
            Some(TemporalBinding { inputs, history })
        } else {
            None
        };
        Ok(Reconstruct {
            view,
            plan,
            color: texture(node.color)?,
            output: texture(node.output)?,
            temporal,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{CompositeBloom, PostProcessStage};
    use nara_render_settings::{BloomMode, BloomSettings};
    #[test]
    fn bloom_capture_preserves_mode_gain_and_barriers() {
        let mut graph = FrameGraph::default();
        let region = ImageRegion::full(Extent2d::new(16, 16).unwrap()).unwrap();
        let texture = RegionTexture {
            texture: GraphTextureHandle {
                resource: graph.import("bloom"),
                key: GraphResourceKey::new("test", "bloom"),
            },
            region,
        };
        for mode in [BloomMode::Classic, BloomMode::MipChain] {
            for (intensity, expected) in [
                (0.25, 0.25),
                (1.5, 1.5),
                (-1., 0.),
                (f32::NAN, 0.),
                (f32::MAX, nara_core::MAX_HALF_FLOAT),
            ] {
                let bloom = CompositeBloom::capture(
                    texture,
                    BloomSettings {
                        mode,
                        intensity,
                        ..BloomSettings::hdr()
                    },
                );
                assert_eq!(
                    (bloom.texture, bloom.mode, bloom.intensity()),
                    (texture, mode, expected)
                );
            }
        }
        assert!(CompositeBloom::split_before_tonemap([
            PostProcessStage::AfterBloom
        ]));
        assert!(!CompositeBloom::split_before_tonemap([
            PostProcessStage::BeforeToneMapping
        ]));
    }
}
