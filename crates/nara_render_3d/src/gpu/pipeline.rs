#[cfg(test)]
use std::cell::Cell;
use std::{
    borrow::Cow,
    cell::{OnceCell, RefCell},
    collections::HashMap,
    mem::size_of,
    task::Waker,
};

use crate::shader::builtin::ATMOSPHERIC_SKY;
use nara_ecs::Entity;
use nara_pbr_shader::builtin::{
    PBR, PBR_FALLBACK_FULL, PBR_FALLBACK_FULL_NO_CLOUD, PBR_FALLBACK_LEAN, PBR_FALLBACK_UNLIT,
    PBR_NO_CLOUD, PBR_TRANSMISSION, PBR_TRANSMISSION_NO_CLOUD,
};
use nara_pbr_shader::{
    CompiledMaterial3d, Material3dBindingKind, Material3dResourceLayout, MaterialLayoutTier,
    PsoAlphaMode,
};
use nara_render_core::gpu::mesh_asset::primitive_topology;
use nara_render_core::gpu::{
    RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};

use crate::{MsaaSamples, sky::AtmosphereParams};

use super::{
    DrawPass,
    batch::DrawLayer,
    frame::PbrViewGroupKey,
    ibl::VIEW_LAYOUT_ENTRIES,
    instances::DrawData,
    material::{SurfaceData, TEXTURE_SLOTS, stock_texture_binding},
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
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CustomPipelineKey {
    digest: [u8; 32],
    layout: Material3dResourceLayout,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MaterialPipelineKey {
    tier: MaterialLayoutTier,
    custom: Option<CustomPipelineKey>,
    fallback: bool,
    transmission: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey(PassPipeline, MaterialPipelineKey);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PassPipeline {
    Mesh(
        MeshPipeline,
        wgpu::TextureFormat,
        MsaaSamples,
        DrawLayer,
        bool,
    ),
    Wireframe(MeshPipeline, wgpu::TextureFormat, MsaaSamples),
    Sky(wgpu::TextureFormat, MsaaSamples, bool),
    Depth(MeshPipeline, MsaaSamples, bool),
    Motion(MeshPipeline, MsaaSamples, bool),
    SurfaceReplay(
        MeshPipeline,
        MsaaSamples,
        super::reflectance::SurfaceReplay,
        bool,
    ),
    Outline(MeshPipeline, MsaaSamples, bool),
    Shadow(MeshPipeline),
}

impl PassPipeline {
    pub(super) fn new(pass: DrawPass, key: MeshPipeline, occluded: bool, layer: DrawLayer) -> Self {
        match pass {
            DrawPass::Scene(format, samples) => Self::Mesh(key, format, samples, layer, false),
            DrawPass::Probe => Self::Mesh(
                MeshPipeline {
                    dithered: false,
                    ..key
                },
                wgpu::TextureFormat::Rgba16Float,
                MsaaSamples::Off,
                if key.alpha.blend().is_some() {
                    DrawLayer::Transparent
                } else {
                    DrawLayer::SceneColorOpaque
                },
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
            DrawPass::Shadow => Self::Shadow(MeshPipeline {
                dithered: false,
                ..key
            }),
        }
    }

    pub(super) fn with_cloud(mut self, cloud: bool) -> Self {
        if let Self::Mesh(.., enabled) | Self::SurfaceReplay(.., enabled) = &mut self {
            *enabled = cloud;
        }
        self
    }

    fn indirect_variant(self) -> Option<Self> {
        match self {
            Self::Mesh(key, format, samples, DrawLayer::Opaque, cloud) => Some(Self::Mesh(
                MeshPipeline {
                    indirect: true,
                    ..key
                },
                format,
                samples,
                DrawLayer::Opaque,
                cloud,
            )),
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
            Self::Shadow(key) => Some(Self::Shadow(MeshPipeline {
                indirect: true,
                ..key
            })),
            _ => None,
        }
    }

    fn has_cloud(self) -> bool {
        matches!(self, Self::Mesh(.., true) | Self::SurfaceReplay(.., true))
    }

    fn for_tier(self, tier: MaterialLayoutTier) -> Self {
        self.with_cloud(self.has_cloud() && tier == MaterialLayoutTier::FullPbr)
    }

    fn uses_hooks(self, material: &CompiledMaterial3d) -> bool {
        let hooks = material.hooks();
        matches!(self, Self::Mesh(..) | Self::SurfaceReplay(..))
            || hooks.vertex_displace
            || hooks.surface_override
                && match self {
                    Self::Depth(key, ..) | Self::Motion(key, ..) | Self::Shadow(key) => {
                        key.alpha == PsoAlphaMode::Mask
                    }
                    Self::Outline(key, ..) => key.alpha != PsoAlphaMode::Opaque,
                    _ => false,
                }
    }
}

type PreparedPipeline = (wgpu::RenderPipeline, Option<wgpu::BindGroupLayout>);
type PipelineCache = RenderPipelineCache<PipelineKey, Option<wgpu::BindGroupLayout>>;

mod compiler;
#[path = "pipeline/requests.rs"]
mod direct_requests;
mod groups;
mod prewarm;
mod promotion;
mod requests {
    pub(super) use super::direct_requests::MaterialRequest;
    use super::{
        super::{batch::ViewBatches, scene::Scene},
        MsaaSamples,
    };

    use super::direct_requests::MaterialRequests as DirectRequests;

    #[derive(Default)]
    pub(super) struct Captured {
        direct: DirectRequests,
    }

    #[derive(Default)]
    pub(in crate::gpu) struct MaterialRequests(pub(super) Captured);

    impl MaterialRequests {
        pub(in crate::gpu) fn capture(
            &mut self,
            scene: &Scene,
            view: &ViewBatches,
            (format, samples): (wgpu::TextureFormat, MsaaSamples),
            flags: (bool, bool),
            instances: &[u32],
        ) {
            self.0
                .direct
                .capture(scene, view, (format, samples), flags, instances);
            for batch in view
                .opaque()
                .iter()
                .filter(|batch| batch.indirect.is_some())
            {
                let draw = &scene.instances.draws[batch.draw];
                if let Some(request) = self.0.direct.0.get_mut(&draw.entity) {
                    for passes in [&mut request.recorded, &mut request.candidate] {
                        let variants: Vec<_> = passes
                            .iter()
                            .filter_map(|pass| pass.indirect_variant())
                            .collect();
                        passes.extend(variants);
                    }
                }
            }
            if view.shadows.cascades.is_some() || view.shadows.local.is_some() {
                for request in self.0.direct.0.values_mut() {
                    for passes in [&mut request.recorded, &mut request.candidate] {
                        let variants: Vec<_> = passes
                            .iter()
                            .filter(|pass| matches!(pass, super::PassPipeline::Shadow(..)))
                            .filter_map(|pass| pass.indirect_variant())
                            .collect();
                        passes.extend(variants);
                    }
                }
            }
        }
    }

    impl IntoIterator for Captured {
        type Item = (nara_ecs::Entity, MaterialRequest);
        type IntoIter = std::collections::hash_map::IntoIter<nara_ecs::Entity, MaterialRequest>;
        fn into_iter(self) -> Self::IntoIter {
            self.direct.0.into_iter()
        }
    }

    impl std::ops::Deref for MaterialRequests {
        type Target = DirectRequests;
        fn deref(&self) -> &Self::Target {
            &self.0.direct
        }
    }

    impl std::ops::DerefMut for MaterialRequests {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0.direct
        }
    }
}
mod view;

use compiler::ReplayShaders;
pub(super) use groups::{DrawPipeline, FrameMaterial};
use groups::{GroupKey, MaterialState, TrackedGroup, ValidatedMaterial};
pub use prewarm::{PsoPrewarmReport, PsoPrewarmTarget};
pub(super) use requests::MaterialRequests;
pub use view::scene_lighting_layout_entries;
pub(super) use view::{PbrViewLayoutKey, PbrViewPass};

pub(super) struct Pipelines {
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    stock_shaders: [Option<wgpu::ShaderModule>; 2],
    atmospheric_shader: Option<wgpu::ShaderModule>,
    transmission_shaders: [Option<wgpu::ShaderModule>; 2],
    transmission_layout: Option<wgpu::BindGroupLayout>,
    pub(super) scene_color_mips: nara_render_core::gpu::SceneColorMips,
    fallback_shaders: [[Option<wgpu::ShaderModule>; 2]; 3],
    view_layouts: [OnceCell<wgpu::BindGroupLayout>; PbrViewLayoutKey::COUNT],
    pub(super) view_groups: RefCell<HashMap<PbrViewGroupKey, (wgpu::BindGroup, u64)>>,
    pub(super) view_group_frame: u64,
    pub(super) sky_view_layout: wgpu::BindGroupLayout,
    pub(super) atmospheric_sky_layout: wgpu::BindGroupLayout,
    pub(super) geometry_layout: wgpu::BindGroupLayout,
    material_full_layout: wgpu::BindGroupLayout,
    material_lean_layout: wgpu::BindGroupLayout,
    material_unlit_layout: wgpu::BindGroupLayout,
    custom_layouts: HashMap<Material3dResourceLayout, (wgpu::BindGroupLayout, u64)>,
    pub(super) shadow_sampler: wgpu::Sampler,
    entries: PipelineCache,
    depth_entries: PipelineCache,
    promotions: HashMap<Entity, MaterialState>,
    material_selection: HashMap<Entity, ValidatedMaterial>,
    groups: HashMap<GroupKey, TrackedGroup>,
    pending_groups: Vec<GroupKey>,
    pub(super) redraw_waker: Option<Waker>,
    #[cfg(test)]
    pub(super) test_validation: Option<promotion::Validation>,
    #[cfg(test)]
    pub(super) creations: Cell<usize>,
}

impl Pipelines {
    pub(super) fn new(device: &wgpu::Device, pipeline_cache: Option<wgpu::PipelineCache>) -> Self {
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
            transmission_shaders: Default::default(),
            transmission_layout: None,
            scene_color_mips: Default::default(),
            fallback_shaders: Default::default(),
            view_layouts: std::array::from_fn(|_| OnceCell::new()),
            view_groups: RefCell::default(),
            view_group_frame: 0,
            sky_view_layout,
            atmospheric_sky_layout,
            geometry_layout,
            material_full_layout,
            material_lean_layout,
            material_unlit_layout,
            custom_layouts: HashMap::new(),
            shadow_sampler,
            entries: RenderPipelineCache::new(device, 128),
            depth_entries: RenderPipelineCache::new(device, 48),
            promotions: HashMap::new(),
            material_selection: HashMap::new(),
            groups: HashMap::new(),
            pending_groups: Vec::new(),
            redraw_waker: None,
            #[cfg(test)]
            test_validation: None,
            #[cfg(test)]
            creations: Cell::default(),
        }
    }

    pub(super) fn set_pipeline_cache(&mut self, cache: Option<wgpu::PipelineCache>) {
        self.pipeline_cache = cache;
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.view_group_frame = frame;
        self.view_groups.get_mut().retain(|(_, _, ids), (_, used)| {
            frame.saturating_sub(*used) <= 4 && ids.iter().flatten().all(|id| id.is_live())
        });
        self.material_selection.clear();
        self.poll_groups(frame);
        self.scene_color_mips.prune();
        self.custom_layouts
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 3);
    }

    pub(super) fn material_layout(&self, tier: MaterialLayoutTier) -> &wgpu::BindGroupLayout {
        match tier {
            MaterialLayoutTier::FullPbr => &self.material_full_layout,
            MaterialLayoutTier::LeanPbr => &self.material_lean_layout,
            MaterialLayoutTier::UnlitCustom => &self.material_unlit_layout,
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

    pub(super) fn sky(
        &mut self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        atmosphere: bool,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        Ok(self
            .fallback(
                PassPipeline::Sky(format, samples, atmosphere),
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
        let kind = kind.for_tier(tier);
        let material = MaterialPipelineKey {
            tier,
            custom: None,
            fallback,
            transmission,
        };
        let key = PipelineKey(kind, material.clone());
        if let Some(pipeline) = self.cache(kind).resident(&key, frame) {
            return Ok(pipeline);
        }
        let prepared = self.create_stock_pipeline(kind, &material, &mut ReplayShaders::default());
        self.cache(kind)
            .get_or_try_create(key, frame, |_| Ok(prepared))
    }

    fn create_stock_pipeline(
        &mut self,
        kind: PassPipeline,
        material: &MaterialPipelineKey,
        replays: &mut ReplayShaders,
    ) -> PreparedPipeline {
        let tier = material.tier;
        let view = kind.view_key(tier, Default::default(), material.transmission);
        let cloud = view.cloud_shadow;
        let source = stock_source(tier, material.fallback, material.transmission, cloud);
        let index = usize::from(cloud);
        let (shader, layout, replay) = if material.transmission {
            let shader =
                tier_shader(&self.device, &mut self.transmission_shaders[index], source).clone();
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
            (shader, Some(layout), None)
        } else if matches!(kind, PassPipeline::Sky(_, _, true)) {
            let shader =
                tier_shader(&self.device, &mut self.atmospheric_shader, ATMOSPHERIC_SKY).clone();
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
                None => {
                    let cache = if material.fallback || tier != MaterialLayoutTier::FullPbr {
                        &mut self.fallback_shaders[tier as usize][index]
                    } else {
                        &mut self.stock_shaders[index]
                    };
                    tier_shader(&self.device, cache, source).clone()
                }
            };
            (shader, None, replay)
        };
        #[cfg(test)]
        self.creations.set(self.creations.get() + 1);
        let pipeline = self.pipeline_compiler(tier).create(
            kind,
            self.view_layout(view),
            &shader,
            layout.as_ref(),
            replay,
        );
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

fn geometry_entries() -> [wgpu::BindGroupLayoutEntry; 5] {
    let vertex = wgpu::ShaderStages::VERTEX;
    [
        storage_entry::<DrawData>(0, wgpu::ShaderStages::VERTEX_FRAGMENT),
        storage_entry::<[[f32; 4]; 4]>(1, vertex),
        storage_entry::<u32>(2, vertex),
        storage_entry::<SurfaceData>(3, wgpu::ShaderStages::FRAGMENT),
        storage_entry::<u32>(4, vertex),
    ]
}

fn stock_material_entries(tier: MaterialLayoutTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    (0..(TEXTURE_SLOTS * 2) as u32)
        .filter(|&binding| stock_texture_binding(tier, binding))
        .map(|binding| match binding {
            10 if tier == MaterialLayoutTier::FullPbr => wgpu::BindGroupLayoutEntry {
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Uint,
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
                ..texture_layout_entry(binding)
            },
            _ if binding.is_multiple_of(2) => texture_layout_entry(binding),
            _ => sampler_layout_entry(binding),
        })
        .collect()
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
) -> &'static str {
    match (tier, fallback, transmission, cloud) {
        (MaterialLayoutTier::LeanPbr, ..) => PBR_FALLBACK_LEAN,
        (MaterialLayoutTier::UnlitCustom, ..) => PBR_FALLBACK_UNLIT,
        (_, _, true, false) => PBR_TRANSMISSION_NO_CLOUD,
        (_, _, true, true) => PBR_TRANSMISSION,
        (_, true, _, false) => PBR_FALLBACK_FULL_NO_CLOUD,
        (_, true, _, true) => PBR_FALLBACK_FULL,
        (_, false, _, false) => PBR_NO_CLOUD,
        (_, false, _, true) => PBR,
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

pub(super) fn depth_texture_entry(
    binding: u32,
    view_dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Depth,
            view_dimension,
            multisampled: false,
        },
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

pub(super) fn buffer_entry<T>(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(size_of::<T>() as u64),
        },
        count: None,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/pipeline/inline_tests.rs"]
mod tests;
