#[cfg(test)]
use std::cell::Cell;
use std::{
    borrow::Cow,
    cell::{OnceCell, RefCell},
    collections::HashMap,
    task::Waker,
};

use super::instances::MaterialId;
pub(super) use crate::gpu::bindings::{buffer_entry, depth_texture_entry};
use crate::shader::builtin::ATMOSPHERIC_SKY;
use nara_pbr_shader::builtin::{
    MTOON, MTOON_NO_CLOUD, MTOON_OUTLINE, MTOON_OUTLINE_NO_CLOUD, PBR, PBR_FALLBACK_FULL,
    PBR_FALLBACK_FULL_NO_CLOUD, PBR_FALLBACK_UNLIT, PBR_LEAN, PBR_LEAN_NO_CLOUD, PBR_NO_CLOUD,
    PBR_TRANSMISSION, PBR_TRANSMISSION_NO_CLOUD,
};
use nara_pbr_shader::{
    CompiledMaterial3d, Material3dBindingKind, Material3dResourceLayout, MaterialLayoutTier,
    PsoAlphaMode,
};
use nara_render_core::gpu::mesh_asset::primitive_topology;
use nara_render_core::gpu::{
    PlatformTier, RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};

use crate::{MsaaSamples, sky::AtmosphereParams};

use super::{
    DrawPass,
    batch::DrawLayer,
    bindings::PassBindings,
    ibl::VIEW_LAYOUT_ENTRIES,
    instances::{DrawAppearance, DrawData},
    material::{SurfaceData, stock_material_entries},
    reflections::ProbeBufferLayout,
    scene::ViewData,
};

pub(super) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
pub(super) const OUTLINE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

pub(super) use nara_render_core::gpu::{RasterPipeline, depth_state};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MeshPipeline {
    pub(super) topology: wgpu::PrimitiveTopology,
    pub(super) alpha: PsoAlphaMode,
    pub(super) dithered: bool,
    pub(super) double_sided: bool,
    pub(super) reflected: bool,
    pub(super) indirect: bool,
    pub(super) has_aux: bool,
}

impl MeshPipeline {
    pub(super) fn for_draw(draw: &super::instances::Draw, alpha: PsoAlphaMode) -> Self {
        Self {
            alpha,
            dithered: draw.dithered,
            double_sided: draw.double_sided,
            reflected: draw.reflected,
            indirect: false,
            has_aux: draw.mesh.0.aux().is_some(),
            topology: primitive_topology(draw.mesh.0.topology()),
        }
    }

    pub(super) fn for_view(mut self, reflected: bool) -> Self {
        self.reflected ^= reflected;
        self
    }

    fn wireframe(self) -> Self {
        Self {
            topology: match self.topology {
                wgpu::PrimitiveTopology::TriangleList => wgpu::PrimitiveTopology::LineList,
                other => other,
            },
            alpha: PsoAlphaMode::Opaque,
            double_sided: true,
            reflected: false,
            indirect: false,
            ..self
        }
    }

    fn primitive(self) -> wgpu::PrimitiveState {
        wgpu::PrimitiveState {
            topology: self.topology,
            front_face: if self.reflected {
                wgpu::FrontFace::Cw
            } else {
                wgpu::FrontFace::Ccw
            },
            cull_mode: (!self.double_sided
                && self.topology == wgpu::PrimitiveTopology::TriangleList)
                .then_some(wgpu::Face::Back),
            ..Default::default()
        }
    }

    /// Inverted-hull culling for native MToon outlines: keeps geometrically back-facing
    /// triangles for both standard (`Ccw` + `Face::Front`) and reflected (`Cw` + `Face::Front`)
    /// draws so culling and `@builtin(front_facing)` stay identical across negative-scale mirrors.
    fn mtoon_outline_primitive(self) -> wgpu::PrimitiveState {
        wgpu::PrimitiveState {
            topology: self.topology,
            front_face: if self.reflected {
                wgpu::FrontFace::Cw
            } else {
                wgpu::FrontFace::Ccw
            },
            cull_mode: (self.topology == wgpu::PrimitiveTopology::TriangleList)
                .then_some(wgpu::Face::Front),
            ..Default::default()
        }
    }
}

pub(super) fn view_reflected(mapping: nara_core::ViewMapping3d) -> bool {
    mapping
        .world_to_view_normal_matrix()
        .map_or_else(
            || mapping.world_to_clip_matrix().determinant(),
            |normal| normal.determinant(),
        )
        .is_sign_negative()
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CustomPipelineKey {
    digest: [u8; 32],
    layout: Material3dResourceLayout,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct MaterialPipelineKey {
    tier: MaterialLayoutTier,
    custom: Option<CustomPipelineKey>,
    fallback: bool,
    transmission: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct PipelineKey(pub(super) PassPipeline, pub(super) MaterialPipelineKey);

/// Lighting overrides shared by lit mesh draws within a GPU epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PbrSpecializationPolicy {
    /// Compile exactly the features requested by the view.
    FineGrained,
    /// Compile all lighting paths, relying on neutral resources when inactive.
    CoarseLighting,
    /// Force only these lighting paths. The material always controls Tier 2.
    SelectiveLighting(PbrSpecialization),
}

impl Default for PbrSpecializationPolicy {
    fn default() -> Self {
        Self::default_for_target()
    }
}

impl PbrSpecializationPolicy {
    /// Default browser WebGPU policy: unify `FOG` (`@id(7)`) across main and RTT/reflection
    /// views so Dawn reuses per-stage DXIL shader compilations without forcing heavy `GI`,
    /// `PROBES`, or shadow paths onto scenes that do not use them.
    pub const WEB_DEFAULT: Self = Self::SelectiveLighting(PbrSpecialization::FOG);

    /// Target-default specialization policy (`WEB_DEFAULT` on `wasm32`, `FineGrained` on native).
    #[must_use]
    pub const fn default_for_target() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            Self::WEB_DEFAULT
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self::FineGrained
        }
    }

    // Resolve before deduplication. PassPipeline::specialized ignores non-mesh
    // passes and for_tier removes overrides absent from the actual shader.
    pub(super) fn resolve(self, spec: PbrSpecialization) -> PbrSpecialization {
        let mask = match self {
            Self::FineGrained => return spec,
            Self::CoarseLighting => PbrSpecialization::LIGHTING_BITS,
            Self::SelectiveLighting(mask) => mask,
        };
        PbrSpecialization(spec.0 | (mask.0 & PbrSpecialization::LIGHTING_BITS.0))
    }
}

// Store the resolved view separately from extraction data. Requests and recording
// must use the same policy before the actual material selects its layer bit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ResolvedLighting(PbrSpecialization);

impl ResolvedLighting {
    pub(super) fn new(policy: PbrSpecializationPolicy, spec: PbrSpecialization) -> Self {
        Self(policy.resolve(spec))
    }

    pub(super) fn for_mesh(self, tier2: bool) -> PbrSpecialization {
        self.0.with(PbrSpecialization::TIER2, tier2)
    }
}

/// Pipeline constants for one lit mesh fragment stage.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub struct PbrSpecialization(u8);

impl PbrSpecialization {
    pub const TIER2: Self = Self(1 << 0);
    pub const AREA_LIGHTS: Self = Self(1 << 1);
    pub const LOCAL_SHADOWS: Self = Self(1 << 2);
    pub const COOKIES: Self = Self(1 << 3);
    pub const DIRECTIONAL_SHADOW: Self = Self(1 << 4);
    pub const GI: Self = Self(1 << 5);
    pub const PROBES: Self = Self(1 << 6);
    pub const FOG: Self = Self(1 << 7);
    /// View lighting overrides (IDs 1–7), excluding the material layer override.
    pub const LIGHTING_BITS: Self = Self(!Self::TIER2.0);

    #[must_use]
    pub fn with(self, flag: Self, enabled: bool) -> Self {
        Self(if enabled {
            self.0 | flag.0
        } else {
            self.0 & !flag.0
        })
    }

    pub(super) fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    // WebGPU keys explicitly numbered overrides by decimal ID, including after Naga replay.
    fn constants(self) -> [(&'static str, f64); 8] {
        [
            ("0", f64::from(self.contains(Self::TIER2))),
            ("1", f64::from(self.contains(Self::AREA_LIGHTS))),
            ("2", f64::from(self.contains(Self::LOCAL_SHADOWS))),
            ("3", f64::from(self.contains(Self::COOKIES))),
            ("4", f64::from(self.contains(Self::DIRECTIONAL_SHADOW))),
            ("5", f64::from(self.contains(Self::GI))),
            ("6", f64::from(self.contains(Self::PROBES))),
            ("7", f64::from(self.contains(Self::FOG))),
        ]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OpaqueMrt {
    pub normal: bool,
    pub velocity: bool,
}

enum BackgroundPass {
    Skybox,
    Atmosphere,
    Clear,
}

impl OpaqueMrt {
    // A clear load or the depth/motion seed already supplies the background.
    // Preserve geometric normals of depth-only features and camera sky motion.
    fn background_targets(
        self,
        format: wgpu::TextureFormat,
    ) -> [Option<wgpu::ColorTargetState>; 3] {
        let preserve = |format| {
            Some(wgpu::ColorTargetState {
                format,
                write_mask: wgpu::ColorWrites::empty(),
                blend: None,
            })
        };
        let mut targets = [Some(format.into()), None, None];
        if self.normal {
            targets[1] = preserve(super::gtao::NORMAL_FORMAT);
        }
        if self.velocity {
            targets[self.count() - 1] = preserve(super::motion::FORMAT);
        }
        targets
    }

    fn background_entry(self, pass: BackgroundPass) -> &'static str {
        match (pass, self.count()) {
            (_, 1) => "fs_sky",
            (BackgroundPass::Skybox, 2) => "fs_box_pair",
            (BackgroundPass::Skybox, _) => "fs_box_triple",
            (BackgroundPass::Atmosphere, 2) => "fs_sky_pair",
            (BackgroundPass::Atmosphere, _) => "fs_sky_triple",
            (BackgroundPass::Clear, 2) => "fs_clear_pair",
            (BackgroundPass::Clear, _) => "fs_clear_triple",
        }
    }

    pub const COLOR: Self = Self {
        normal: false,
        velocity: false,
    };
    pub(super) fn count(self) -> usize {
        1 + usize::from(self.normal) + usize::from(self.velocity)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PassPipeline {
    Mesh(
        MeshPipeline,
        wgpu::TextureFormat,
        MsaaSamples,
        DrawLayer,
        PbrSpecialization,
        OpaqueMrt,
        bool,
    ),
    Wireframe(MeshPipeline, wgpu::TextureFormat, MsaaSamples),
    Sky(wgpu::TextureFormat, MsaaSamples, bool, OpaqueMrt),
    Depth(MeshPipeline, MsaaSamples, bool),
    Motion(MeshPipeline, MsaaSamples, bool),
    SurfaceReplay(
        MeshPipeline,
        MsaaSamples,
        super::reflectance::SurfaceReplay,
        bool,
    ),
    Outline(MeshPipeline, MsaaSamples, bool),
    MToonOutline(
        MeshPipeline,
        wgpu::TextureFormat,
        MsaaSamples,
        DrawLayer,
        bool,
    ),
    Shadow(MeshPipeline),
}

// Diagnostic provenance is separate from physical pipeline identity.
pub(super) type ProbeDemand = (PassPipeline, Option<[u8; 32]>);
mod telemetry;
use telemetry::FramePsoStats;

impl PassPipeline {
    pub(super) fn new(pass: DrawPass, key: MeshPipeline, occluded: bool, layer: DrawLayer) -> Self {
        match pass {
            DrawPass::Scene(format, samples, mrt) => {
                Self::Mesh(key, format, samples, layer, Default::default(), mrt, false)
            }
            DrawPass::Oit => Self::Mesh(
                key,
                super::oit::ACCUM_FORMAT,
                MsaaSamples::Off,
                DrawLayer::Oit,
                Default::default(),
                OpaqueMrt::COLOR,
                false,
            ),
            DrawPass::Probe => Self::Mesh(
                MeshPipeline {
                    dithered: false,
                    ..key
                },
                wgpu::TextureFormat::Rgba16Float,
                MsaaSamples::Off,
                if layer == DrawLayer::TransparentWithZWrite {
                    DrawLayer::TransparentWithZWrite
                } else if key.alpha.blend().is_some() {
                    DrawLayer::Transparent
                } else {
                    DrawLayer::SceneColorOpaque
                },
                Default::default(),
                OpaqueMrt::COLOR,
                false,
            ),
            DrawPass::Wireframe(format, samples) => {
                Self::Wireframe(key.wireframe(), format, samples)
            }
            DrawPass::Depth(samples, biased) => Self::Depth(key, samples, biased),
            DrawPass::Motion(samples, wireframe) => Self::Motion(
                if wireframe { key.wireframe() } else { key },
                samples,
                wireframe,
            ),
            DrawPass::SurfaceReplay(samples, output) => {
                Self::SurfaceReplay(key, samples, output, false)
            }
            DrawPass::Outline(samples) => Self::Outline(key, samples, occluded),
            DrawPass::MToonOutline(format, samples, outline_layer) => Self::MToonOutline(
                MeshPipeline {
                    double_sided: false,
                    ..key
                },
                format,
                samples,
                outline_layer,
                false,
            ),
            DrawPass::Shadow => Self::Shadow(key),
        }
    }

    pub(super) fn with_cloud(mut self, cloud: bool) -> Self {
        if let Self::Mesh(.., enabled)
        | Self::SurfaceReplay(.., enabled)
        | Self::MToonOutline(.., enabled) = &mut self
        {
            *enabled = cloud;
        }
        self
    }

    fn indirect_variant(self) -> Option<Self> {
        match self {
            Self::Mesh(key, format, samples, DrawLayer::Opaque, spec, mrt, cloud) => {
                Some(Self::Mesh(
                    MeshPipeline {
                        indirect: true,
                        ..key
                    },
                    format,
                    samples,
                    DrawLayer::Opaque,
                    spec,
                    mrt,
                    cloud,
                ))
            }
            Self::Depth(key, samples, false) => Some(Self::Depth(
                MeshPipeline {
                    indirect: true,
                    ..key
                },
                samples,
                false,
            )),
            Self::Motion(key, samples, false) => Some(Self::Motion(
                MeshPipeline {
                    indirect: true,
                    ..key
                },
                samples,
                false,
            )),
            Self::SurfaceReplay(key, samples, output, cloud) => Some(Self::SurfaceReplay(
                MeshPipeline {
                    indirect: true,
                    ..key
                },
                samples,
                output,
                cloud,
            )),
            Self::MToonOutline(key, format, samples, DrawLayer::Opaque, cloud) => {
                Some(Self::MToonOutline(
                    MeshPipeline {
                        indirect: true,
                        ..key
                    },
                    format,
                    samples,
                    DrawLayer::Opaque,
                    cloud,
                ))
            }
            Self::Shadow(key) => Some(Self::Shadow(MeshPipeline {
                indirect: true,
                ..key
            })),
            _ => None,
        }
    }

    // Promote all single-sample output combinations together so a demand change can
    // keep using the last validated material while its replacement compiles.
    fn mrt_variants(self) -> impl Iterator<Item = Self> {
        let count = match self {
            Self::Mesh(key, _, MsaaSamples::Off, layer, ..)
                if layer != DrawLayer::Transparent && key.alpha.blend().is_none() =>
            {
                4
            }
            _ => 1,
        };
        (0..count).map(move |i| {
            let mut pass = self;
            if let Self::Mesh(.., mrt, _) = &mut pass {
                *mrt = OpaqueMrt {
                    normal: i & 1 != 0,
                    velocity: i & 2 != 0,
                };
            }
            pass
        })
    }

    fn mrt(self) -> OpaqueMrt {
        match self {
            Self::Mesh(.., mrt, _) | Self::Sky(.., mrt) => mrt,
            _ => OpaqueMrt::COLOR,
        }
    }

    fn uses_motion(self) -> bool {
        matches!(self, Self::Motion(..)) || matches!(self, Self::Mesh(.., mrt, _) if mrt.velocity)
    }

    fn has_cloud(self) -> bool {
        matches!(
            self,
            Self::Mesh(.., true) | Self::SurfaceReplay(.., true) | Self::MToonOutline(.., true)
        )
    }

    pub(super) fn specialized(mut self, spec: PbrSpecialization) -> Self {
        if let Self::Mesh(.., value, _, _) = &mut self {
            *value = spec;
        }
        self
    }

    fn specialization(self) -> PbrSpecialization {
        match self {
            Self::Mesh(.., spec, _, _) => spec,
            _ => Default::default(),
        }
    }

    fn for_tier(self, tier: MaterialLayoutTier) -> Self {
        match tier {
            MaterialLayoutTier::FullPbr => self,
            MaterialLayoutTier::LeanPbr => {
                self.specialized(self.specialization().with(PbrSpecialization::TIER2, false))
            }
            MaterialLayoutTier::UnlitCustom => {
                self.with_cloud(false).specialized(Default::default())
            }
            MaterialLayoutTier::MToon => self.specialized(Default::default()),
        }
    }

    fn uses_hooks(self, material: &CompiledMaterial3d) -> bool {
        let hooks = material.hooks();
        matches!(self, Self::Mesh(..) | Self::SurfaceReplay(..))
            || hooks.vertex_displace
            || match self {
                Self::Depth(key, ..) | Self::Shadow(key) => {
                    key.alpha == PsoAlphaMode::Mask
                        && (hooks.surface_override || hooks.shadow_coverage)
                }
                Self::Motion(key, ..) => hooks.surface_override && key.alpha == PsoAlphaMode::Mask,
                Self::Outline(key, ..) => {
                    hooks.surface_override && key.alpha != PsoAlphaMode::Opaque
                }
                _ => false,
            }
    }
}

type PreparedPipeline = (wgpu::RenderPipeline, Option<wgpu::BindGroupLayout>);
type PipelineCache = RenderPipelineCache<PipelineKey, Option<wgpu::BindGroupLayout>>;

mod compiler;
mod groups;
mod prewarm;
mod promotion;
mod requests;
mod view;

use compiler::ReplayShaders;
pub(super) use groups::{DrawPipeline, FrameMaterial, MaterialSelection};
use groups::{GroupKey, MaterialState, TrackedGroup};
pub(super) use prewarm::{Concrete, ViewPrewarm, WarmCapacity, WarmPlan};
pub use prewarm::{PsoPrewarmDemand, PsoPrewarmTarget};
pub(super) use requests::MaterialRequests;
pub use view::scene_lighting_layout_entries;
pub(super) use view::{PbrViewLayoutKey, PbrViewPass};

#[derive(Default)]
struct StockShaderEntry {
    module: Option<wgpu::ShaderModule>,
    replays: ReplayShaders,
}

pub(super) struct Pipelines {
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    stock_shaders: HashMap<(MaterialLayoutTier, bool, bool, bool, bool), StockShaderEntry>,
    custom_shaders: HashMap<([u8; 32], bool), groups::CustomShaderEntry>,
    pub(super) view_specialization: ResolvedLighting,
    atmospheric_shader: Option<wgpu::ShaderModule>,
    pub(super) ssr_delta: Option<[super::reflectance::ResolvePipeline; 2]>,
    mrt_clears: RenderPipelineCache<(wgpu::TextureFormat, OpaqueMrt), wgpu::BindGroupLayout>,
    transmission_layout: Option<wgpu::BindGroupLayout>,
    pub(super) scene_color_mips: nara_render_core::gpu::SceneColorMips,
    view_layouts: [OnceCell<wgpu::BindGroupLayout>; PbrViewLayoutKey::COUNT],
    pub(super) view_groups: RefCell<PassBindings>,
    pub(super) sky_view_layout: wgpu::BindGroupLayout,
    pub(super) atmospheric_sky_layout: wgpu::BindGroupLayout,
    pub(super) geometry_layout: wgpu::BindGroupLayout,
    material_full_layout: wgpu::BindGroupLayout,
    material_lean_layout: wgpu::BindGroupLayout,
    material_unlit_layout: wgpu::BindGroupLayout,
    material_mtoon_layout: wgpu::BindGroupLayout,
    custom_layouts: HashMap<Material3dResourceLayout, (wgpu::BindGroupLayout, u64)>,
    pub(super) shadow_sampler: wgpu::Sampler,
    stats: FramePsoStats,
    telemetry: telemetry::Telemetry,
    reserved: prewarm::Reservations,
    starting: bool,
    pub(super) stock_draw_misses: usize,
    entries: PipelineCache,
    depth_entries: PipelineCache,
    promotions: HashMap<MaterialId, MaterialState>,
    pub(super) material_selection: Option<std::sync::Arc<MaterialSelection>>,
    groups: HashMap<GroupKey, TrackedGroup>,
    pending_groups: Vec<GroupKey>,
    pub(super) redraw_waker: Option<Waker>,
    #[cfg(test)]
    pub(super) test_stock_validation: Option<promotion::Validation>,
    #[cfg(test)]
    pub(super) test_validation: Option<promotion::Validation>,
    #[cfg(test)]
    pub(super) creations: Cell<usize>,
}

pub(super) const fn default_pso_cache_capacities(tier: PlatformTier) -> (usize, usize) {
    match tier {
        PlatformTier::Desktop => (1024, 192),
        PlatformTier::WasmStandard | PlatformTier::WasmConstrained | PlatformTier::MinimalTest => {
            (256, 48)
        }
    }
}

impl Pipelines {
    pub(super) fn new(device: &wgpu::Device, pipeline_cache: Option<wgpu::PipelineCache>) -> Self {
        let (main_capacity, depth_capacity) =
            default_pso_cache_capacities(PlatformTier::for_target());
        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let sky_view_layout = layout("nara_3d_sky_view", &sky_entries());
        let atmospheric_sky_layout = layout("nara_3d_atmospheric_sky_view", &atmosphere_entries());
        let geometry_layout = layout("nara_3d_geometry", &geometry_entries());
        let material_layout = |label, tier| layout(label, &stock_material_entries(tier));
        let material_full_layout =
            material_layout("nara_3d_material_full", MaterialLayoutTier::FullPbr);
        let material_lean_layout =
            material_layout("nara_3d_material_lean", MaterialLayoutTier::LeanPbr);
        let material_unlit_layout =
            material_layout("nara_3d_material_unlit", MaterialLayoutTier::UnlitCustom);
        let material_mtoon_layout =
            material_layout("nara_3d_material_mtoon", MaterialLayoutTier::MToon);
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_3d_shadow_compare"),
            compare: Some(wgpu::CompareFunction::GreaterEqual),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            device: device.clone(),
            pipeline_cache,
            stock_shaders: Default::default(),
            atmospheric_shader: None,
            ssr_delta: None,
            mrt_clears: RenderPipelineCache::new(device, 12),
            custom_shaders: Default::default(),
            view_specialization: Default::default(),
            transmission_layout: None,
            scene_color_mips: Default::default(),
            view_layouts: std::array::from_fn(|_| OnceCell::new()),
            view_groups: RefCell::new(PassBindings::new(128, 4)),
            sky_view_layout,
            atmospheric_sky_layout,
            geometry_layout,
            material_full_layout,
            material_lean_layout,
            material_unlit_layout,
            material_mtoon_layout,
            custom_layouts: HashMap::new(),
            shadow_sampler,
            stats: Default::default(),
            telemetry: Default::default(),
            reserved: Default::default(),
            starting: false,
            stock_draw_misses: 0,
            entries: RenderPipelineCache::new(device, main_capacity),
            depth_entries: RenderPipelineCache::new(device, depth_capacity),
            promotions: HashMap::new(),
            material_selection: None,
            groups: HashMap::new(),
            pending_groups: Vec::new(),
            redraw_waker: None,
            #[cfg(test)]
            test_validation: None,
            #[cfg(test)]
            test_stock_validation: None,
            #[cfg(test)]
            creations: Cell::default(),
        }
    }

    // Shader modules, layouts and device resources are independent of override values.
    pub(super) fn reset_for_specialization_policy(&mut self) {
        self.entries.clear();
        self.depth_entries.clear();
        self.promotions.clear();
        self.material_selection = None;
        self.groups.clear();
        self.pending_groups.clear();
        self.reserved = Default::default();
        self.view_specialization = Default::default();
        self.starting = false;
        self.stats = Default::default();
        self.telemetry = Default::default();
        self.stock_draw_misses = 0;
        #[cfg(test)]
        self.creations.set(0);
    }

    pub(super) fn set_pipeline_cache(&mut self, cache: Option<wgpu::PipelineCache>) {
        self.pipeline_cache = cache;
    }

    pub(super) fn begin_recording(&mut self, starting: bool) {
        self.starting = starting;
    }

    pub(super) fn begin_frame(&mut self, frame: u64, startup: Option<&super::StartupPrewarm>) {
        self.stats = Default::default();
        self.telemetry.begin_frame();
        self.view_groups.get_mut().begin_frame();
        self.material_selection = None;
        self.poll_groups(frame);
        self.scene_color_mips.prune();
        self.prune_custom_shaders(frame, startup);
    }

    pub(super) fn material_layout(&self, tier: MaterialLayoutTier) -> &wgpu::BindGroupLayout {
        match tier {
            MaterialLayoutTier::FullPbr => &self.material_full_layout,
            MaterialLayoutTier::LeanPbr => &self.material_lean_layout,
            MaterialLayoutTier::UnlitCustom => &self.material_unlit_layout,
            MaterialLayoutTier::MToon => &self.material_mtoon_layout,
        }
    }

    fn custom_layout(
        &mut self,
        layout: &Material3dResourceLayout,
        frame: u64,
    ) -> Result<Option<wgpu::BindGroupLayout>, WgpuRenderError> {
        match self.cached_custom_layout(layout, frame) {
            Some(cached) => Ok(Some(cached)),
            None => create_custom_layout(&self.device, layout),
        }
    }

    fn cached_custom_layout(
        &mut self,
        layout: &Material3dResourceLayout,
        frame: u64,
    ) -> Option<wgpu::BindGroupLayout> {
        let (cached, used) = self.custom_layouts.get_mut(layout)?;
        *used = frame;
        Some(cached.clone())
    }

    fn mrt_clear_entry(
        &mut self,
        format: wgpu::TextureFormat,
        mrt: OpaqueMrt,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout, bool), WgpuRenderError> {
        let shader = tier_shader(
            &self.device,
            &mut self.atmospheric_shader,
            ATMOSPHERIC_SKY(),
        );
        let mut hit = true;
        let (pipeline, layout) =
            self.mrt_clears
                .get_or_try_create((format, mrt), frame, |device| {
                    hit = false;
                    let targets = mrt.background_targets(format);
                    let pipeline = RasterPipeline {
                        vertex: (shader, "vs_sky"),
                        depth: Some(depth_state(
                            DEPTH_FORMAT,
                            false,
                            wgpu::CompareFunction::Always,
                        )),
                        cache: self.pipeline_cache.as_ref(),
                        ..RasterPipeline::fullscreen(
                            "nara_mrt_clear",
                            shader,
                            mrt.background_entry(BackgroundPass::Clear),
                            &targets[..mrt.count()],
                        )
                    }
                    .create(device);
                    let layout = pipeline.get_bind_group_layout(0);
                    Ok((pipeline, layout))
                })?;
        Ok((pipeline, layout, hit))
    }

    pub(super) fn mrt_clear_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        mrt: OpaqueMrt,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, bool), WgpuRenderError> {
        let (pipeline, _, hit) = self.mrt_clear_entry(format, mrt, frame)?;
        Ok((pipeline, hit))
    }

    pub(super) fn mrt_clear(
        &mut self,
        context: &mut nara_render_core::gpu::RenderPassContext<'_>,
        format: wgpu::TextureFormat,
        mrt: OpaqueMrt,
        color: nara_render_core::Color,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroup), WgpuRenderError> {
        use nara_render_core::gpu::{BindGroupKind, binding, premultiplied_clear_color};
        let (pipeline, layout, _) = self.mrt_clear_entry(format, mrt, frame)?;
        let c = premultiplied_clear_color(color);
        let rgba = [c.r, c.g, c.b, c.a].map(|x| x as f32);
        let (uniform, id) = context.upload_buffer_with_allocation(
            "nara_mrt_clear",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rgba),
        )?;
        let group = self.view_groups.borrow_mut().group(
            context.device,
            &layout,
            (
                BindGroupKind::Geometry,
                "nara_mrt_clear",
                &[binding(17, uniform.as_entire_binding())],
            ),
            [Some(id)],
        );
        Ok((pipeline, group))
    }

    pub(super) fn sky(
        &mut self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        atmosphere: bool,
        mrt: OpaqueMrt,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        Ok(self
            .fallback(
                PassPipeline::Sky(format, samples, atmosphere, mrt),
                MaterialLayoutTier::FullPbr,
                false,
                frame,
            )?
            .0)
    }

    fn cache(&mut self, kind: PassPipeline) -> &mut PipelineCache {
        if matches!(kind, PassPipeline::Depth(..) | PassPipeline::Motion(..)) {
            &mut self.depth_entries
        } else {
            &mut self.entries
        }
    }

    fn fallback(
        &mut self,
        kind: PassPipeline,
        tier: MaterialLayoutTier,
        fallback: bool,
        frame: u64,
    ) -> Result<PreparedPipeline, WgpuRenderError> {
        self.stock_pipeline(kind, tier, fallback, false, frame)
    }

    fn stock_pipeline(
        &mut self,
        kind: PassPipeline,
        tier: MaterialLayoutTier,
        fallback: bool,
        transmission: bool,
        frame: u64,
    ) -> Result<PreparedPipeline, WgpuRenderError> {
        let key = MaterialPipelineKey {
            tier,
            custom: None,
            fallback,
            transmission,
        }
        .physical(kind);
        let kind = key.0;
        if let Some(pipeline) = self.cache(kind).resident(&key, frame) {
            self.telemetry.hit(kind, None);
            return Ok(pipeline);
        }
        if let Some(error) = self.failed_singleton(&key) {
            return Err(error);
        }
        if matches!(
            kind,
            PassPipeline::Mesh(..) | PassPipeline::Depth(..) | PassPipeline::Shadow(..)
        ) {
            self.stock_draw_misses += 1;
        }
        self.stats.stock_draw_misses += 1;
        self.stats.replay_missing_keys +=
            usize::from(matches!(kind, PassPipeline::SurfaceReplay(..)));
        if self.starting {
            // A stale cache or a late pass must still validate before the first submit.
            self.prewarm_one(key.1.clone(), None, kind, frame, true);
            if let Some(error) = self.failed_singleton(&key) {
                return Err(error);
            }
            return self
                .cache(kind)
                .resident(&key, frame)
                .ok_or(WgpuRenderError::GpuBoundaryBusy);
        }
        let prepared = self.create_stock_pipeline(kind, &key.1, &self.telemetry.batch(false, None));
        self.cache(kind)
            .get_or_try_create(key, frame, |_| Ok(prepared))
    }

    fn create_stock_pipeline(
        &mut self,
        kind: PassPipeline,
        material: &MaterialPipelineKey,
        batch: &telemetry::Batch,
    ) -> PreparedPipeline {
        let tier = material.tier;
        let view = kind.view_key(tier, Default::default(), material.transmission);
        let cloud = view.cloud_shadow;
        let mtoon_outline = matches!(kind, PassPipeline::MToonOutline(..));
        let source = stock_source(
            tier,
            material.fallback,
            material.transmission,
            cloud,
            mtoon_outline,
        );
        let compiler = self.pipeline_compiler(tier, batch);
        let view_layout = self.view_layout(view).clone();
        let StockShaderEntry { module, replays } = self
            .stock_shaders
            .entry((
                tier,
                material.fallback,
                material.transmission,
                cloud,
                mtoon_outline,
            ))
            .or_default();
        let (shader, layout, replay) = if material.transmission {
            let shader = tier_shader(&self.device, module, source).clone();
            let layout = self
                .transmission_layout
                .get_or_insert_with(|| {
                    self.device
                        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                            label: Some("nara_3d_stock_scene_color"),
                            entries: &TRANSMISSION_ENTRIES,
                        })
                })
                .clone();
            let replay = (kind.mrt() != OpaqueMrt::COLOR)
                .then(|| replays.mrt_shader(&self.device, kind, source, true));
            (shader, Some(layout), replay)
        } else if matches!(kind, PassPipeline::Sky(_, _, true, _))
            || matches!(kind, PassPipeline::Sky(..)) && kind.mrt().count() > 1
        {
            let shader = tier_shader(
                &self.device,
                &mut self.atmospheric_shader,
                ATMOSPHERIC_SKY(),
            )
            .clone();
            (shader, None, None)
        } else {
            let replay = replays.for_pass(
                &self.device,
                kind,
                tier,
                source,
                !material.fallback && tier == MaterialLayoutTier::FullPbr,
            );
            let shader = match replay {
                Some(replay) => replay.module.clone(),
                None => tier_shader(&self.device, module, source).clone(),
            };
            (shader, None, replay)
        };
        #[cfg(test)]
        self.creations.set(self.creations.get() + 1);
        let pipeline = compiler.create(kind, &view_layout, &shader, layout.as_ref(), replay);
        (pipeline, layout)
    }
}

const TRANSMISSION_ENTRIES: [wgpu::BindGroupLayoutEntry; 1] = [texture_layout_entry(2)];

fn sky_entries() -> [wgpu::BindGroupLayoutEntry; 6] {
    let [_, specular, _, ibl_sampler] = VIEW_LAYOUT_ENTRIES;
    let fragment = wgpu::ShaderStages::FRAGMENT;
    [
        buffer_entry::<ViewData>(0, fragment, wgpu::BufferBindingType::Uniform),
        texture_layout_entry(2),
        sampler_layout_entry(3),
        specular,
        ibl_sampler,
        storage_entry::<ProbeBufferLayout>(16, fragment),
    ]
}

fn atmosphere_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    let fragment = wgpu::ShaderStages::FRAGMENT;
    let uniform = wgpu::BufferBindingType::Uniform;
    [
        buffer_entry::<ViewData>(0, fragment, uniform),
        buffer_entry::<AtmosphereParams>(1, fragment, uniform),
    ]
}

// The lit motion layout has five geometry + two motion buffers in the vertex
// stage and two geometry + five lighting buffers in the fragment stage.
// wgpu 30 exposes a shared per-stage limit and separate downlevel stage flags.
const RASTER_BUFFERS: u32 = 7;
const RASTER_TEXTURES: u32 = 2; // Froxel LUT and contact shadow mask.

pub(super) fn check_raster_storage(
    limits: &wgpu::Limits,
    flags: wgpu::DownlevelFlags,
) -> Result<(), WgpuRenderError> {
    let missing =
        (wgpu::DownlevelFlags::VERTEX_STORAGE | wgpu::DownlevelFlags::FRAGMENT_STORAGE) - flags;
    if !missing.is_empty() {
        return Err(WgpuRenderError::Device(format!(
            "3D raster requires storage support: missing {missing:?}"
        )));
    }
    if limits.max_storage_buffers_per_shader_stage < RASTER_BUFFERS {
        return Err(WgpuRenderError::Capacity(
            "3D raster requires 7 storage buffers per shader stage",
        ));
    }
    if limits.max_storage_textures_per_shader_stage < RASTER_TEXTURES {
        return Err(WgpuRenderError::Capacity(
            "3D raster requires 2 storage textures per shader stage",
        ));
    }
    Ok(())
}

fn geometry_entries() -> [wgpu::BindGroupLayoutEntry; 6] {
    let vertex = wgpu::ShaderStages::VERTEX;
    [
        storage_entry::<DrawData>(0, wgpu::ShaderStages::VERTEX_FRAGMENT),
        storage_entry::<[[f32; 4]; 4]>(1, vertex),
        storage_entry::<u32>(2, vertex),
        storage_entry::<SurfaceData>(3, wgpu::ShaderStages::FRAGMENT),
        storage_entry::<u32>(4, vertex),
        storage_entry::<DrawAppearance>(7, vertex),
    ]
}

fn create_custom_layout(
    device: &wgpu::Device,
    layout: &Material3dResourceLayout,
) -> Result<Option<wgpu::BindGroupLayout>, WgpuRenderError> {
    if layout.bindings().is_empty() {
        return Ok(None);
    }
    let limits = device.limits();
    if limits.max_bind_groups < 4
        || layout
            .bindings()
            .iter()
            .any(|entry| entry.binding >= limits.max_bindings_per_bind_group)
    {
        return Err(WgpuRenderError::Capacity(
            "3D custom material bind group layout",
        ));
    }
    let entries = layout
        .bindings()
        .iter()
        .map(|entry| custom_entry(entry.binding, entry.kind))
        .collect::<Vec<_>>();
    Ok(Some(device.create_bind_group_layout(
        &wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_material_custom"),
            entries: &entries,
        },
    )))
}

fn stock_source(
    tier: MaterialLayoutTier,
    fallback: bool,
    transmission: bool,
    cloud: bool,
    mtoon_outline: bool,
) -> &'static str {
    match (tier, fallback, transmission, cloud, mtoon_outline) {
        (MaterialLayoutTier::MToon, _, _, true, true) => MTOON_OUTLINE(),
        (MaterialLayoutTier::MToon, _, _, false, true) => MTOON_OUTLINE_NO_CLOUD(),
        (MaterialLayoutTier::MToon, _, _, true, false) => MTOON(),
        (MaterialLayoutTier::MToon, _, _, false, false) => MTOON_NO_CLOUD(),
        (MaterialLayoutTier::LeanPbr, _, _, true, _) => PBR_LEAN(),
        (MaterialLayoutTier::LeanPbr, _, _, false, _) => PBR_LEAN_NO_CLOUD(),
        (MaterialLayoutTier::UnlitCustom, ..) => PBR_FALLBACK_UNLIT(),
        (_, _, true, false, _) => PBR_TRANSMISSION_NO_CLOUD(),
        (_, _, true, true, _) => PBR_TRANSMISSION(),
        (_, true, _, false, _) => PBR_FALLBACK_FULL_NO_CLOUD(),
        (_, true, _, true, _) => PBR_FALLBACK_FULL(),
        (_, false, _, false, _) => PBR_NO_CLOUD(),
        (_, false, _, true, _) => PBR(),
    }
}

fn tier_shader<'a>(
    device: &wgpu::Device,
    cache: &'a mut Option<wgpu::ShaderModule>,
    source: &'static str,
) -> &'a wgpu::ShaderModule {
    cache.get_or_insert_with(|| {
        device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_material_fallback"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(source)),
        })
    })
}

fn custom_entry(binding: u32, kind: Material3dBindingKind) -> wgpu::BindGroupLayoutEntry {
    use Material3dBindingKind as Kind;
    let visibility = if matches!(kind, Kind::SceneColorImage | Kind::SceneColorSampler) {
        wgpu::ShaderStages::FRAGMENT
    } else {
        wgpu::ShaderStages::VERTEX_FRAGMENT
    };
    let ty = match kind {
        Kind::Uniform { min_size } | Kind::Storage { min_size } => wgpu::BindingType::Buffer {
            ty: if matches!(kind, Kind::Uniform { .. }) {
                wgpu::BufferBindingType::Uniform
            } else {
                wgpu::BufferBindingType::Storage { read_only: true }
            },
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(min_size),
        },
        Kind::Sampler | Kind::SceneColorSampler => {
            wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
        }
        Kind::Texture2d | Kind::Texture2dArray | Kind::SceneColorImage => {
            wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: if kind == Kind::Texture2dArray {
                    wgpu::TextureViewDimension::D2Array
                } else {
                    wgpu::TextureViewDimension::D2
                },
                multisampled: false,
            }
        }
    };
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    }
}

fn storage_entry<T>(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    buffer_entry::<T>(
        binding,
        visibility,
        wgpu::BufferBindingType::Storage { read_only: true },
    )
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/pipeline/specialization.rs"]
mod specialization;
#[cfg(test)]
#[path = "../../tests/unit/gpu/pipeline/inline_tests.rs"]
mod tests;
