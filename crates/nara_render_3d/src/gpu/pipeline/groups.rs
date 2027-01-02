use crate::gpu::{GpuResult, Required};
use std::{
    collections::{
        HashMap, HashSet,
        hash_map::{DefaultHasher, Entry},
    },
    hash::{Hash, Hasher},
    sync::Arc,
    task::Poll,
};

use crate::gpu::instances::MaterialId;
use nara_ecs::{Entity, World};
#[cfg(feature = "shader-reflect")]
use nara_pbr_shader::Material3dBindingKind;
#[cfg(not(feature = "shader-reflect"))]
use nara_pbr_shader::ShaderCompileError;
use nara_render_core::gpu::RenderPassContext;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;

use crate::ShaderMaterial3d;

#[cfg(not(target_family = "wasm"))]
use super::create_custom_layout;
#[cfg(feature = "shader-reflect")]
use super::custom_entry;
use super::{
    CompiledMaterial3d, CustomPipelineKey, MaterialLayoutTier, MaterialPipelineKey, PassPipeline,
    PbrViewLayoutKey, PipelineKey, Pipelines, PreparedPipeline, ReplayShaders, WgpuRenderError,
    compiler::PipelineCompiler,
    promotion::{Promotion, ValidationState, resource_readiness},
    requests::{MaterialRequest, MaterialRequests},
};
use crate::gpu::{
    custom_bindings::{PreparedResourceKey, PreparedResources},
    material::ImageBindings,
    motion::MotionMaterial,
};

mod compile;
mod select;
#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum FrameMaterial {
    Stock,
    Fallback(MaterialLayoutTier),
    Custom(u64),
    Parameters(MaterialId),
}

impl FrameMaterial {
    pub(in crate::gpu) fn requested(entity: &MaterialId, material: &ShaderMaterial3d) -> Self {
        // Parameter bindings include the entity's current and previous motion values.
        if material.resource_layout().uniform_size().is_some() {
            Self::Parameters(entity.clone())
        } else {
            Self::Custom(material.material_gen())
        }
    }
}
/// The same material can require different pipelines for different targets.
#[derive(Clone, Default)]
pub(in crate::gpu) struct MaterialSelection {
    materials: HashMap<MaterialId, ValidatedMaterial>,
    pub(in crate::gpu) static_shadow_key: u64,
}

#[derive(Clone)]
struct ValidatedMaterial {
    material: ShaderMaterial3d,
    resources: Arc<PreparedResources>,
    pipelines: Arc<PipelineGroup>,
}

#[derive(Default)]
pub(super) struct MaterialState {
    uses_tier2: bool,
    promotion: Promotion<ValidatedMaterial>,
    waiting_resources: bool,
    resource_error: Option<((u64, bool), WgpuRenderError)>,
}

/// The owning `Pipelines` belongs to exactly one `GpuEpoch`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct GroupKey {
    material: MaterialPipelineKey,
    passes: PassSet,
}

#[derive(Clone, PartialEq, Eq)]
struct PassSet(HashSet<PassPipeline>);

impl Hash for PassSet {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Required passes are a set, independent of the order in which views request them.
        self.0.len().hash(state);
        self.0
            .iter()
            .fold(0, |set, pass| {
                let mut hasher = DefaultHasher::new();
                pass.hash(&mut hasher);
                set ^ hasher.finish()
            })
            .hash(state);
    }
}

pub(super) struct TrackedGroup {
    batch: super::telemetry::Batch,
    validation: ValidationState<Arc<PipelineGroup>>,
    #[cfg(not(target_family = "wasm"))]
    native_replacement: bool,
    used: u64,
    prewarm: bool,
    draw_requested: bool,
}

pub(super) struct PipelineGroup {
    material: MaterialPipelineKey,
    passes: HashMap<PassPipeline, PreparedPipeline>,
}

impl PassPipeline {
    fn speculative(self) -> bool {
        self.mesh()
            .is_some_and(|mesh| mesh.stream != super::VertexStream::Rest)
    }
}

impl PipelineGroup {
    fn covers(
        &self,
        shader: &CompiledMaterial3d,
        passes: &HashSet<PassPipeline>,
        live: bool,
        pipelines: &Pipelines,
    ) -> bool {
        self.material == MaterialPipelineKey::custom(shader)
            && passes.iter().all(|pass| {
                if !pass.uses_hooks(shader) {
                    return true;
                }
                let pass = pass.for_tier(self.material.tier);
                if !self.passes.contains_key(&pass)
                    && pass.speculative()
                    && pipelines.check(pass, &self.material, Some(shader)).is_err()
                {
                    return true;
                }
                if live {
                    pass.mrt_variants().all(|variant| {
                        self.passes.contains_key(&variant)
                            || variant != pass
                                && pipelines
                                    .check(variant, &self.material, Some(shader))
                                    .is_err()
                    })
                } else {
                    self.passes.contains_key(&pass)
                }
            })
    }
}

impl MaterialPipelineKey {
    pub(super) fn physical(mut self, pass: PassPipeline) -> PipelineKey {
        self.bindless &= pass.uses_material_group();
        if self.tier == MaterialLayoutTier::LeanPbr
            && !self.transmission
            && !matches!(pass, PassPipeline::Sky(..))
        {
            self.fallback = false;
        }
        PipelineKey(pass.for_tier(self.tier), self)
    }

    // Hookless passes and pending materials use the same stock pipeline as prewarming.
    pub(super) fn stock(tier: MaterialLayoutTier, custom: bool, tier2: bool) -> Self {
        let lean = tier == MaterialLayoutTier::FullPbr && !tier2;
        Self {
            tier: if lean {
                MaterialLayoutTier::LeanPbr
            } else {
                tier
            },
            custom: None,
            bindless: false,
            fallback: custom && !lean && tier != MaterialLayoutTier::LeanPbr,
            transmission: false,
        }
    }

    pub(super) fn custom(shader: &CompiledMaterial3d) -> Self {
        Self {
            tier: shader.options().tier,
            bindless: false,
            custom: Some(CustomPipelineKey {
                digest: shader.digest(),
                layout: shader.resource_layout().clone(),
            }),
            fallback: false,
            transmission: false,
        }
    }

    pub(in crate::gpu) fn digest(&self) -> Option<[u8; 32]> {
        self.custom.as_ref().map(|key| key.digest)
    }

    pub(in crate::gpu) fn matches_custom(&self, shader: &CompiledMaterial3d) -> bool {
        self.custom.as_ref().is_some_and(|key| {
            key.digest == shader.digest() && key.layout == *shader.resource_layout()
        })
    }
}

pub(in crate::gpu) struct DrawPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub layout: Option<wgpu::BindGroupLayout>,
    pub tier: MaterialLayoutTier,
    pub view: PbrViewLayoutKey,
    pub previous_parameters: Option<u32>,
}

type ResourceResults = HashMap<Arc<PreparedResourceKey>, GpuResult<Arc<PreparedResources>>>;

#[derive(Clone, Copy)]
pub(super) enum GroupShader<'a> {
    Stock,
    IncrementalStock,
    Custom(&'a CompiledMaterial3d),
    Live(&'a CompiledMaterial3d),
    #[cfg(not(target_family = "wasm"))]
    NativeReplacement(&'a Arc<CompiledMaterial3d>),
}

impl<'a> GroupShader<'a> {
    fn for_material(material: &'a ShaderMaterial3d) -> Self {
        if material.shader_asset().is_some() {
            Self::Live(material.shader())
        } else {
            Self::Custom(material.shader())
        }
    }

    // Incremental warmup runs before drawing. Its stock key must be drawable immediately.
    fn synchronous_web_stock(self, prewarm: bool) -> bool {
        matches!(self, Self::IncrementalStock) || (!prewarm && matches!(self, Self::Stock))
    }

    fn compiled(self) -> Option<&'a CompiledMaterial3d> {
        match self {
            Self::Stock | Self::IncrementalStock => None,
            Self::Custom(shader) | Self::Live(shader) => Some(shader),
            #[cfg(not(target_family = "wasm"))]
            Self::NativeReplacement(shader) => Some(shader),
        }
    }
}

impl Pipelines {
    pub(in crate::gpu) fn capture_last_good(
        &mut self,
        world: &World,
        options: &mut HashMap<MaterialId, ShaderMaterial3d>,
    ) {
        self.promotions.retain(|(entity, variant), state| {
            variant.retained(
                world,
                *entity,
                state
                    .promotion
                    .active
                    .as_ref()
                    .map(|active| &active.material),
            )
        });
        options.extend(self.promotions.iter().filter_map(|(entity, state)| {
            Some((
                entity.clone(),
                state.promotion.active.as_ref()?.material.clone(),
            ))
        }));
    }

    pub(super) fn prune_custom_shaders(
        &mut self,
        frame: u64,
        startup: Option<&crate::gpu::StartupPrewarm>,
    ) {
        const RETAIN_FRAMES: u64 = 64;
        const MAX_UNPINNED: usize = 256;
        let expired = |used| frame.saturating_sub(used) > RETAIN_FRAMES;
        if self.custom_shaders.len() <= MAX_UNPINNED
            && !self
                .custom_shaders
                .values()
                .any(|entry| expired(entry.used))
            && !self.custom_layouts.values().any(|(_, used)| expired(*used))
        {
            return;
        }

        // Resident PSOs can draw without revisiting the compiler. Pin both cloud
        // variants and their layouts until their last owner releases them.
        let promoted = self
            .promotions
            .values()
            .filter_map(|state| Some(&state.promotion.active.as_ref()?.pipelines.material));
        let groups = self
            .groups
            .keys()
            .chain(&self.pending_groups)
            .map(|key| &key.material);
        let materials = promoted.chain(groups).filter_map(|material| {
            let custom = material.custom.as_ref()?;
            Some((custom.digest, Some(&custom.layout)))
        });
        let mut pinned = HashSet::new();
        for (digest, layout) in
            materials.chain(startup.into_iter().flat_map(|warm| warm.pinned_shaders()))
        {
            pinned.insert(digest);
            if let Some((_, used)) = layout.and_then(|layout| self.custom_layouts.get_mut(layout)) {
                *used = frame;
            }
        }
        self.custom_layouts.retain(|_, (_, used)| !expired(*used));
        let mut candidates = Vec::new();
        self.custom_shaders.retain(|&key, entry| {
            if pinned.contains(&key.0) {
                entry.used = frame;
            } else if expired(entry.used) {
                return false;
            } else {
                candidates.push((entry.used, key));
            }
            true
        });
        if candidates.len() > MAX_UNPINNED {
            let excess = candidates.len() - MAX_UNPINNED;
            candidates.select_nth_unstable(excess);
            for (_, key) in &candidates[..excess] {
                self.custom_shaders.remove(key);
            }
        }
    }

    pub(in crate::gpu) fn clear_material_groups(&mut self) {
        self.promotions.clear();
        self.material_selection = None;
        self.groups.retain(|_, group| {
            group.draw_requested = false;
            group.prewarm
        });
    }

    #[cfg(all(test, feature = "shader-reflect", not(target_family = "wasm")))]
    pub(in crate::gpu) fn replacement_pending(&self) -> bool {
        self.groups
            .values()
            .any(|group| group.native_replacement && group.validation.is_pending())
    }
}
pub(super) struct CustomShaderEntry {
    source: String,
    module: wgpu::ShaderModule,
    replays: ReplayShaders,
    pub(super) used: u64,
}

type CustomView = (PassPipeline, PbrViewLayoutKey, wgpu::BindGroupLayout);

pub(super) fn previous_parameters(pass: PassPipeline, shader: &CompiledMaterial3d) -> Option<u32> {
    if pass.uses_motion() {
        shader.previous_parameters_binding()
    } else {
        None
    }
}

#[cfg(all(test, not(target_family = "wasm"), feature = "shader-reflect"))]
#[path = "../../../tests/unit/gpu/extension_render_tests/pso/native_groups.rs"]
mod gpu_native;
