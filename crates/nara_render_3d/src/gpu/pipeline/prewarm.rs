use std::{
    collections::{HashMap, HashSet, VecDeque},
    task::Poll,
};

use nara_asset::AssetProductRef;
use nara_pbr_shader::{
    CompiledMaterial3d, PsoManifestEntry, PsoPassMask, Shader3dAsset, stock_shader_digest,
};

use nara_render_core::gpu::{PsoPrewarmOutcome as Outcome, PsoPrewarmReport};

use super::{
    DrawLayer, DrawPass, MaterialPipelineKey, MeshPipeline, MsaaSamples, PassPipeline, PipelineKey,
    Pipelines, groups::GroupShader,
};

/// Color attachments and MSAA modes the host plans to render.
#[derive(Clone, Debug, Default)]
pub struct PsoPrewarmTarget {
    pub color_formats: Vec<wgpu::TextureFormat>,
    pub sample_counts: Vec<MsaaSamples>,
}

/// Shadow caster admission is independent of the main camera's draw mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShadowDemand {
    Disabled,
    Direct,
    /// Both modes can occur within one shadow atlas when the indirect budget fills.
    #[default]
    Both,
}

/// Outline occlusion modes required by a draw or view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OutlineDemand {
    None,
    Visible,
    Occluded,
    #[default]
    Both,
}

/// One exact mesh and lighting configuration. A bare target uses policy-resolved base lighting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PsoPrewarmDemand {
    pub mrt: super::OpaqueMrt,
    pub reflected: bool,
    pub view_reflected: bool,
    pub dithered: bool,
    pub has_aux: bool,
    pub indirect: bool,
    pub shadows: ShadowDemand,
    pub outline: OutlineDemand,
    pub cloud_shadow: bool,
    pub wireframe: bool,
    pub specialization: super::PbrSpecialization,
}

macro_rules! lighting_option {
    ($name:ident, $bit:ident) => {
        #[must_use]
        pub fn $name(mut self, enabled: bool) -> Self {
            self.specialization = self
                .specialization
                .with(super::PbrSpecialization::$bit, enabled);
            self
        }
    };
}

impl PsoPrewarmDemand {
    pub(in crate::gpu) fn needs_outline(self, entries: &[PsoManifestEntry]) -> bool {
        self.outline != OutlineDemand::None
            && entries
                .iter()
                .any(|r| r.passes.contains(PsoPassMask::OUTLINE))
    }

    // Non-mesh passes can still depend on the tier of a stock fallback.
    pub(in crate::gpu) fn for_row(mut self, row: &PsoManifestEntry) -> Self {
        use super::MaterialLayoutTier::*;
        match row.tier {
            UnlitCustom | MToon => {
                self.specialization = Default::default();
                self
            }
            LeanPbr => self.tier2(false),
            FullPbr if row.custom_shader.is_none() && row.uses_scene_color => self.tier2(true),
            FullPbr => self,
        }
    }

    lighting_option!(tier2, TIER2);
    lighting_option!(area_lights, AREA_LIGHTS);
    lighting_option!(local_shadows, LOCAL_SHADOWS);
    lighting_option!(cookies, COOKIES);
    lighting_option!(directional_shadow, DIRECTIONAL_SHADOW);
    lighting_option!(gi, GI);
    lighting_option!(probes, PROBES);
    lighting_option!(fog, FOG);
}

// A manifest has no post-process graph or transparency mode. Include the possible
// consumers of its admitted mesh rows. Live graph planning requests only actual passes.
#[derive(Default)]
pub(in crate::gpu) struct ViewPrewarm {
    pub(in crate::gpu) shadow_cull: bool,
    pub(in crate::gpu) oit: bool,
    pub(in crate::gpu) surface_resolve: bool,
}

impl ViewPrewarm {
    pub(in crate::gpu) fn for_manifest(
        entries: &[PsoManifestEntry],
        demand: Option<PsoPrewarmDemand>,
    ) -> Self {
        let mut plan = Self::default();
        for entry in entries {
            plan.shadow_cull |= entry.passes.contains(PsoPassMask::SHADOW)
                && demand.is_none_or(|view| view.shadows == ShadowDemand::Both);
            if entry.passes.contains(PsoPassMask::MESH) && demand.is_none_or(|view| !view.wireframe)
            {
                // Exact color-only mesh requests do not imply MSAA surface outputs.
                // The graph also schedules SSR independently when a consumer exists.
                plan.surface_resolve |=
                    entry.alpha.blend().is_none() && demand.is_none_or(|view| view.mrt.normal);
                plan.oit |= supports_oit(entry);
            }
        }
        plan
    }
}

impl PsoPrewarmTarget {
    /// Start with a direct color-only view and enable the features used by that view.
    pub fn view(&self) -> PsoPrewarmDemand {
        PsoPrewarmDemand::default()
    }
}

mod plan;
use plan::WarmGroup;
#[cfg(test)]
use plan::expand;
pub(in crate::gpu) use plan::{Concrete, WarmCapacity, WarmPlan};

fn is_depth(key: &PipelineKey) -> bool {
    matches!(key.0, PassPipeline::Depth(..) | PassPipeline::Motion(..))
}

// Every scheduling lane and offline plan publishes to the same two device caches.
#[derive(Default)]
pub(super) struct Reservations {
    keys: HashSet<PipelineKey>,
    depth: usize,
}

impl Pipelines {
    fn reserve(&mut self, key: PipelineKey) {
        let depth = is_depth(&key);
        if self.reserved.keys.insert(key) {
            self.reserved.depth += usize::from(depth);
            self.depth_entries.ensure_capacity(self.reserved.depth);
            self.entries
                .ensure_capacity(self.reserved.keys.len() - self.reserved.depth);
        }
    }

    pub(in crate::gpu) fn is_resident(&mut self, key: &PipelineKey, frame: u64) -> bool {
        self.cache(key.0).resident(key, frame).is_some()
    }

    pub(in crate::gpu) fn submit_prewarm(
        &mut self,
        plan: WarmPlan<'_>,
        frame: u64,
        capacity: &mut WarmCapacity,
    ) -> PsoPrewarmReport {
        let groups = plan
            .with_bindless_stock(self.material_lean_bindless_layout.is_some())
            .ordered_groups(capacity);
        let mut report = PsoPrewarmReport::default();
        capacity.add_unavailable(&mut report);
        let mut recovery = VecDeque::new();
        for (key, group) in groups {
            let passes = group.passes.clone();
            let failed = report.failed;
            self.prewarm_group(key.clone(), group, frame, &mut report, capacity);
            if report.failed != failed {
                for pass in passes {
                    let physical = key.clone().physical(pass);
                    if self.failed_singleton(&physical).is_some() {
                        capacity.reject(physical);
                    }
                }
            }
        }
        capacity.recover(&mut recovery);
        for (key, pass) in recovery {
            report.record(self.prewarm_one(key, None, pass, frame, true), 1);
        }
        report
    }

    pub(in crate::gpu) fn enqueue_prewarm(
        &mut self,
        plan: WarmPlan<'_>,
        capacity: &mut WarmCapacity,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) -> usize {
        plan.with_bindless_stock(self.material_lean_bindless_layout.is_some())
            .enqueue_into(capacity, queue)
    }

    /// Poll only. A failed multi-pass validation cannot leave a singleton waiting forever.
    pub(in crate::gpu) fn prewarm_pending(&mut self, key: &PipelineKey, frame: u64) -> bool {
        let (_, pending) = self.tracked_prewarm_passes(&key.1, &mut HashSet::from([key.0]), frame);
        pending != 0
    }

    pub(in crate::gpu) fn prewarm_one(
        &mut self,
        key: MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
        pass: PassPipeline,
        frame: u64,
        startup: bool,
    ) -> Outcome {
        if self
            .cache(pass)
            .resident(&PipelineKey(pass, key.clone()), frame)
            .is_some()
        {
            self.telemetry.hit(pass, key.digest());
            self.reserve(PipelineKey(pass, key));
            return Outcome::Resident { cache_hit: true };
        }
        if let Err(outcome) = self.admit_prewarm(pass, &key, shader) {
            return outcome;
        }
        self.reserve(PipelineKey(pass, key.clone()));
        let mut passes = HashSet::from([pass]);
        let (failed, pending) = self.tracked_prewarm_passes(&key, &mut passes, frame);
        if failed > 0 {
            return Outcome::Failed;
        }
        if pending > 0 {
            return Outcome::Pending;
        }
        let stock = if startup {
            GroupShader::Stock
        } else {
            GroupShader::IncrementalStock
        };
        let shader = shader.map_or(stock, GroupShader::Custom);
        validation_outcome(self.ensure_group(key, shader, passes, None, (frame, true)))
    }

    fn admit_prewarm(
        &mut self,
        pass: PassPipeline,
        key: &MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
    ) -> Result<(), Outcome> {
        if key.digest().is_some() && shader.is_none() {
            return Err(Outcome::Unsupported);
        }
        self.check(pass, key, shader).map_err(|cause| {
            let name = self.telemetry.name(pass, key.digest());
            self.stats.skipped.insert(name, cause);
            match cause {
                super::PipelineSkip3d::Attachment(format) if format.is_depth_stencil_format() => {
                    Outcome::Failed
                }
                _ => Outcome::Unsupported,
            }
        })
    }

    fn prewarm_group(
        &mut self,
        key: MaterialPipelineKey,
        mut group: WarmGroup<'_>,
        frame: u64,
        report: &mut PsoPrewarmReport,
        capacity: &mut WarmCapacity,
    ) {
        group.passes.retain(|&pass| {
            if let Err(outcome) = self.admit_prewarm(pass, &key, group.shader) {
                capacity.reject(key.clone().physical(pass));
                report.record(outcome, 1);
                return false;
            }
            let physical = PipelineKey(pass, key.clone());
            capacity.insert(physical.clone());
            self.reserve(physical);
            true
        });
        let count = group.passes.len();
        group.passes.retain(|&pass| {
            let hit = self
                .cache(pass)
                .resident(&PipelineKey(pass, key.clone()), frame)
                .is_some();
            if hit {
                self.telemetry.hit(pass, key.digest());
            }
            !hit
        });
        report.record(
            Outcome::Resident { cache_hit: true },
            count - group.passes.len(),
        );
        let (failed, pending) = self.tracked_prewarm_passes(&key, &mut group.passes, frame);
        report.record(Outcome::Failed, failed);
        report.record(Outcome::Pending, pending);
        let remaining = group.passes.len();
        if remaining == 0 {
            return;
        }
        let shader = group.shader.map_or(GroupShader::Stock, GroupShader::Custom);
        let outcome =
            validation_outcome(self.ensure_group(key, shader, group.passes, None, (frame, true)));
        report.record(outcome, remaining);
    }
}

fn validation_outcome<T, E>(result: Poll<Result<T, E>>) -> Outcome {
    match result {
        Poll::Ready(Ok(_)) => Outcome::Resident { cache_hit: false },
        Poll::Ready(Err(_)) => Outcome::Failed,
        Poll::Pending => Outcome::Pending,
    }
}

fn supports_oit(entry: &PsoManifestEntry) -> bool {
    use nara_asset::BlendMode;
    !entry.uses_scene_color
        && entry.custom_shader.is_none()
        && matches!(
            entry.alpha.blend(),
            Some(BlendMode::Straight | BlendMode::Premultiplied)
        )
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/prewarm.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/prewarm/bindless_tests.rs"]
mod bindless_tests;

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/prewarm/shadow_prewarm_tests.rs"]
mod shadow_prewarm_tests;
