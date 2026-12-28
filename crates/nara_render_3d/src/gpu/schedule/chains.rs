use super::*;

/// Graph handles are local to one declaration. A re-declaration builds fresh versions
/// from the same attachment decisions. Material selection owns all batch indices.
pub(in crate::gpu) struct PlannedView {
    pub(in crate::gpu) topology: ViewPlan3d,
    pub(in crate::gpu) shared: SharedPlan,
    pub(in crate::gpu) recording: crate::gpu::ViewRecording,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gpu) struct ViewPlan3d {
    pub color: ColorChain,
    pub depth: DepthChain,
    pub steps: RasterSteps,
    pub mrt: crate::gpu::pipeline::OpaqueMrt,
    pub first_transparent: Option<ViewStepId>,
    pub later_transparent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gpu) struct ColorChain {
    pub raster: PooledTextureDescriptor,
    pub samples: MsaaSamples,
    pub seed_prior: bool,
    pub snapshot: Option<PooledTextureDescriptor>,
    pub opaque_resolves_final: bool,
    pub decal_resolves_final: bool,
    pub preserve_decal_color: bool,
    pub after_ssr: bool,
    pub surface_replay: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gpu) struct DepthChain {
    pub raster: PooledTextureDescriptor,
    pub resolve_early: bool,
    pub resolve_final: bool,
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct ChainInputs {
    pub extent: Extent2d,
    pub format: wgpu::TextureFormat,
    pub samples: MsaaSamples,
    pub seed_prior: bool,
    pub steps: RasterSteps,
    pub wants_scene_color: bool,
    pub needs_screen_depth: bool,
    pub needs_final_depth: bool,
    pub surface_depth: bool,
    pub opaque_history: bool,
    pub feature_needs_opaque_depth: bool,
    pub fuse_surfaces: bool,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(in crate::gpu) struct RasterSteps {
    pub empty_step: Option<ViewStepId>,
    pub needs_decals: bool,
    pub decal_exclusions: bool,
    pub has_mtoon_outline: bool,
    pub scene_color_opaque: bool,
    pub reflectance: bool,
    pub before_transparent: bool,
    pub after_transparent: bool,
    pub has_transparent_z_write: bool,
    pub has_pre_oit_transparent: bool,
    pub weighted: bool,
    pub sorted: bool,
    pub transparency_effects: bool,
    pub after_opaque: bool,
    pub transmission_depth: bool,
    pub composite: bool,
    pub motion: bool,
    pub indirect: bool,
    pub shading_normals: bool,
    pub feature_depth: bool,
}

impl ViewPlan3d {
    pub fn feature_resolves(&self, step: ViewStepId) -> bool {
        self.color.samples == MsaaSamples::X4
            && (step == AFTER_TRANSPARENT
                || (self.first_transparent.is_none()
                    && !self.steps.after_transparent
                    && (step == OPAQUE_COMPOSITE
                        || step == BEFORE_TRANSPARENT && !self.steps.composite)))
    }
}

impl ChainInputs {
    pub fn plan(&self) -> ViewPlan3d {
        let steps = self.steps;
        if let Some(empty_step) = steps.empty_step {
            // Empty views draw straight to the single-sample scene, even for MSAA cameras.
            let mut empty = *self;
            empty.steps = RasterSteps::default();
            empty.samples = MsaaSamples::Off;
            return ViewPlan3d {
                color: ColorChain::build(&empty, false),
                depth: DepthChain {
                    raster: depth_descriptor(self.extent, MsaaSamples::Off, self.surface_depth),
                    resolve_early: false,
                    resolve_final: false,
                },
                steps: RasterSteps {
                    empty_step: Some(empty_step),
                    motion: steps.motion,
                    ..Default::default()
                },
                mrt: Default::default(),
                first_transparent: None,
                later_transparent: false,
            };
        }
        let first_transparent = [
            (steps.has_transparent_z_write, TRANSPARENT_Z_WRITE),
            (steps.has_pre_oit_transparent, TRANSPARENT_PRE_OIT),
            (steps.weighted, OIT_ACCUM),
            (steps.sorted, TRANSPARENT),
        ]
        .into_iter()
        .find_map(|(present, step)| present.then_some(step));
        ViewPlan3d {
            color: ColorChain::build(self, first_transparent.is_some()),
            depth: DepthChain::build(self),
            steps,
            mrt: crate::gpu::pipeline::OpaqueMrt {
                normal: self.fuse_surfaces && steps.shading_normals,
                velocity: self.fuse_surfaces && steps.motion,
            },
            first_transparent,
            later_transparent: steps.has_pre_oit_transparent || steps.weighted || steps.sorted,
        }
    }
}

/// Only the graph owns versions. Replaying this chain never reuses a handle from
/// a previous declaration, even if both declarations have the same format.
pub(super) trait ColorGraph {
    type Handle: Copy;
    fn allocate(&mut self, key: GraphResourceKey, desc: PooledTextureDescriptor) -> Self::Handle;
    fn version(&mut self, previous: Self::Handle) -> Self::Handle;
    fn seed(&mut self, id: PassId, step: ViewStepId, source: Self::Handle, dest: Self::Handle);
}

impl ColorGraph for ViewGraph<'_> {
    type Handle = GraphTextureHandle;

    fn allocate(&mut self, key: GraphResourceKey, desc: PooledTextureDescriptor) -> Self::Handle {
        self.transient(key, desc)
    }
    fn version(&mut self, previous: Self::Handle) -> Self::Handle {
        self.next_version(previous)
    }
    fn seed(&mut self, id: PassId, step: ViewStepId, source: Self::Handle, dest: Self::Handle) {
        self.add_pass(
            id,
            step,
            &[source.with_key(texture::COPY_SOURCE)],
            &[dest.with_key(texture::COPY_DESTINATION)],
        );
    }
}

pub(super) struct OpaqueColor<H> {
    pub output: H,
    pub input: Option<H>,
    pub snapshot: Option<H>,
}

impl ColorChain {
    pub(super) fn plan<G: ColorGraph>(
        &self,
        graph: &mut G,
        prior: G::Handle,
        seed_pipeline: impl FnOnce(),
    ) -> OpaqueColor<G::Handle> {
        let (output, input) = if self.samples == MsaaSamples::X4 {
            let color = graph.allocate(texture::COLOR, self.raster);
            if self.seed_prior {
                seed_pipeline();
                graph.seed(PassId("3d.msaa_seed"), MSAA_SEED, prior, color);
                (graph.version(color), Some(color))
            } else {
                (color, None)
            }
        } else {
            (graph.version(prior), self.seed_prior.then_some(prior))
        };
        OpaqueColor {
            output,
            input,
            snapshot: self
                .snapshot
                .map(|desc| graph.allocate(texture::OPAQUE_COLOR, desc)),
        }
    }

    fn build(i: &ChainInputs, transparent: bool) -> Self {
        let steps = i.steps;
        let msaa = i.samples == MsaaSamples::X4;
        let single = PooledTextureDescriptor::target(i.extent, i.format);
        let raster = if msaa {
            let mut desc = multisampled_color_descriptor(i.extent, i.format, 4);
            if steps.reflectance && i.format == reflectance::FORMAT {
                desc.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
            }
            desc
        } else {
            single
        };
        // SSR reads a resolved snapshot. Only subsequent raster layers require the
        // multisample color to survive the decal pass.
        let after_ssr = steps.before_transparent || transparent || steps.after_transparent;
        let preserve_decal_color = steps.has_mtoon_outline || steps.scene_color_opaque || after_ssr;
        let continues = preserve_decal_color || steps.reflectance;
        let snapshot = (i.wants_scene_color && continues
            || steps.reflectance && msaa && !steps.scene_color_opaque)
            .then_some(single);
        Self {
            raster,
            samples: i.samples,
            seed_prior: i.seed_prior,
            snapshot,
            opaque_resolves_final: msaa && !continues && !steps.needs_decals,
            decal_resolves_final: msaa && !continues && steps.needs_decals,
            preserve_decal_color,
            after_ssr,
            surface_replay: msaa && steps.shading_normals || steps.reflectance,
        }
    }
}

impl DepthChain {
    fn build(i: &ChainInputs) -> Self {
        let steps = i.steps;
        let msaa = i.samples == MsaaSamples::X4;
        let resolve_final = msaa
            && i.needs_final_depth
            && (steps.after_opaque
                || steps.has_mtoon_outline
                || steps.scene_color_opaque
                || steps.before_transparent
                || steps.has_transparent_z_write
                || steps.transmission_depth
                || steps.after_transparent);
        let resolve_early = msaa && (i.needs_screen_depth || i.needs_final_depth && !resolve_final);
        let sampled = steps.indirect
            || resolve_early
            || resolve_final
            || msaa && steps.weighted
            || i.needs_screen_depth
            || i.opaque_history
            || steps.needs_decals
            || steps.transparency_effects
            || i.feature_needs_opaque_depth
            || steps.composite
            || steps.reflectance
            || i.surface_depth
            || steps.motion;
        Self {
            raster: depth_descriptor(i.extent, i.samples, sampled),
            resolve_early,
            resolve_final,
        }
    }
}

use nara_render_core::gpu::{AttachmentInitial, AttachmentIntent, AttachmentRole};

pub(super) fn attachment_intent(role: AttachmentRole, load: bool) -> AttachmentIntent {
    AttachmentIntent {
        role,
        initial: if load {
            AttachmentInitial::Load
        } else {
            AttachmentInitial::Clear
        },
        full_coverage: !load,
        continuation: true,
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/view_plan.rs"]
mod tests;
