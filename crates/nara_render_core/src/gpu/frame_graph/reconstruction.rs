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
        self.reconstruction = Some(sources);
        Ok(())
    }
    pub(super) fn finish_reconstruction(
        &mut self,
        passes: &RenderPassRegistry,
    ) -> Result<(), WgpuRenderError> {
        let mode = self.plan.reconstruction;
        if mode == Mode::Identity {
            return Ok(());
        }
        let req = passes
            .reconstruction()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing reconstruction pass",
            ))?
            .requirements(&self.plan)?;
        let r = self.plan.resolution;
        let color = RegionTexture {
            texture: self.scene_color(),
            region: self.render_region(),
        };
        let region = ImageRegion {
            active: r.display_rect,
            allocation: r.display_allocation,
        };
        let mut attachment = |name, format| {
            let mut desc = PooledTextureDescriptor::target(region.allocation, format);
            desc.usage |= req.usage;
            RegionTexture {
                region,
                texture: self.transient(GraphResourceKey::new("nara.reconstruct", name), desc),
            }
        };
        let output = attachment("reconstructed", req.output);
        let mut reads = vec![color.texture.resource];
        let mut writes = vec![output.texture.resource];
        let candidate = if let Some(formats) = req.history {
            if formats.color != req.output
                || !matches!(mode, Mode::BuiltinTier0 | Mode::BuiltinTier1)
                || formats.statistics.is_some() != (mode == Mode::BuiltinTier1)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "incompatible reconstruction history",
                ));
            }
            let depth = attachment("history.depth", formats.depth);
            let statistics = formats
                .statistics
                .map(|f| attachment("history.statistics", f));
            writes.push(depth.texture.resource);
            writes.extend(statistics.map(|s| s.texture.resource));
            Some(History {
                color: output,
                depth,
                statistics,
            })
        } else {
            None
        };
        let temporal = if mode == Mode::Spatial {
            None
        } else {
            let src = self
                .reconstruction
                .ok_or(WgpuRenderError::InvalidTarget("missing temporal inputs"))?;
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
                    previous: previous.map(history).transpose()?,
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
