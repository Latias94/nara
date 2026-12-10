#[cfg(test)]
use std::cell::Cell;
use std::{borrow::Cow, cell::OnceCell, collections::HashMap, mem::size_of, task::Waker};

use crate::shader::builtin::ATMOSPHERIC_SKY;
use nara_asset::model::MeshTopology;
use nara_ecs::Entity;
use nara_render_core::gpu::{
    RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};
use nara_render_core::{
    material::{
        CompiledMaterial3d, Material3dBindingKind, Material3dResourceLayout, MaterialLayoutTier,
    },
    shader::builtin::{
        PBR, PBR_FALLBACK_FULL, PBR_FALLBACK_LEAN, PBR_FALLBACK_UNLIT, PBR_TRANSMISSION,
    },
};

use crate::{MsaaSamples, sky::AtmosphereParams};

use super::{
    DrawPass,
    batch::DrawLayer,
    fog::froxel_lut_layout,
    frame::{SURFACE_VIEW_BINDING, SurfaceView},
    ibl::VIEW_LAYOUT_ENTRIES,
    instances::DrawData,
    lighting::LightData,
    local_shadows::TileData,
    material::{Alpha, SurfaceData, TEXTURE_SLOTS, stock_texture_binding},
    mesh::Vertex,
    motion::{self, MotionUniform},
    reflections::ProbeBufferLayout,
    scene::ViewData,
};

pub(super) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
pub(super) const OUTLINE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MeshPipeline {
    pub(super) topology: wgpu::PrimitiveTopology,
    pub(super) alpha: Alpha,
    pub(super) dithered: bool,
    pub(super) double_sided: bool,
    pub(super) reflected: bool,
    pub(super) indirect: bool,
}

impl MeshPipeline {
    pub(super) fn for_draw(draw: &super::instances::Draw, alpha: Alpha) -> Self {
        Self {
            alpha,
            dithered: draw.dithered,
            double_sided: draw.double_sided,
            reflected: draw.reflected,
            indirect: false,
            topology: Self::topology(draw.mesh.0.topology()),
        }
    }

    pub(super) fn topology(topology: MeshTopology) -> wgpu::PrimitiveTopology {
        match topology {
            MeshTopology::TriangleList => wgpu::PrimitiveTopology::TriangleList,
            MeshTopology::LineList => wgpu::PrimitiveTopology::LineList,
            MeshTopology::PointList => wgpu::PrimitiveTopology::PointList,
        }
    }

    fn wireframe(self) -> Self {
        Self {
            topology: match self.topology {
                wgpu::PrimitiveTopology::TriangleList => wgpu::PrimitiveTopology::LineList,
                other => other,
            },
            alpha: Alpha::Opaque,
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
    Mesh(MeshPipeline, wgpu::TextureFormat, MsaaSamples, DrawLayer),
    Wireframe(MeshPipeline, wgpu::TextureFormat, MsaaSamples),
    Sky(wgpu::TextureFormat, MsaaSamples, bool),
    Depth(MeshPipeline, MsaaSamples, bool),
    Motion(MeshPipeline, MsaaSamples, bool),
    Reflectance(MeshPipeline, MsaaSamples),
    Outline(MeshPipeline, MsaaSamples, bool),
    Shadow(MeshPipeline),
}

impl PassPipeline {
    pub(super) fn new(pass: DrawPass, key: MeshPipeline, occluded: bool, layer: DrawLayer) -> Self {
        match pass {
            DrawPass::Scene(format, samples) => Self::Mesh(key, format, samples, layer),
            DrawPass::Probe => Self::Mesh(
                MeshPipeline {
                    dithered: false,
                    ..key
                },
                wgpu::TextureFormat::Rgba16Float,
                MsaaSamples::Off,
                if key.alpha == Alpha::Blend {
                    DrawLayer::Transparent
                } else {
                    DrawLayer::SceneColorOpaque
                },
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
            DrawPass::Reflectance(samples) => Self::Reflectance(key, samples),
            DrawPass::Outline(samples) => Self::Outline(key, samples, occluded),
            DrawPass::Shadow => Self::Shadow(MeshPipeline {
                dithered: false,
                ..key
            }),
        }
    }

    fn uses_hooks(self, material: &CompiledMaterial3d) -> bool {
        let hooks = material.hooks();
        matches!(self, Self::Mesh(..) | Self::Reflectance(..))
            || hooks.vertex_displace
            || hooks.surface_override
                && match self {
                    Self::Depth(key, ..) | Self::Motion(key, ..) | Self::Shadow(key) => {
                        key.alpha == Alpha::Mask
                    }
                    Self::Outline(key, ..) => key.alpha != Alpha::Opaque,
                    _ => false,
                }
    }
}

type PreparedPipeline = (wgpu::RenderPipeline, Option<wgpu::BindGroupLayout>);
type PipelineCache = RenderPipelineCache<PipelineKey, Option<wgpu::BindGroupLayout>>;

mod groups;
mod prewarm;
mod promotion;

pub(super) use groups::{DrawPipeline, FrameMaterial, MaterialRequests};
use groups::{GroupKey, MaterialState, TrackedGroup, ValidatedMaterial};
pub use prewarm::{PsoPrewarmReport, PsoPrewarmTarget};

pub(super) struct Pipelines {
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    shader: wgpu::ShaderModule,
    atmospheric_shader: Option<wgpu::ShaderModule>,
    transmission_shader: Option<wgpu::ShaderModule>,
    transmission_layout: Option<wgpu::BindGroupLayout>,
    pub(super) scene_color_mips: nara_render_core::gpu::SceneColorMips,
    fallback_shaders: [Option<wgpu::ShaderModule>; 3],
    pub(super) full_view_layout: wgpu::BindGroupLayout,
    pub(super) transmission_view_layout: wgpu::BindGroupLayout,
    pub(super) view_layout: wgpu::BindGroupLayout,
    pub(super) unlit_view_layout: wgpu::BindGroupLayout,
    pub(super) sky_view_layout: wgpu::BindGroupLayout,
    pub(super) atmospheric_sky_layout: wgpu::BindGroupLayout,
    pub(super) depth_view_layout: wgpu::BindGroupLayout,
    motion_view_layout: OnceCell<wgpu::BindGroupLayout>,
    pub(super) geometry_layout: wgpu::BindGroupLayout,
    material_full_layout: wgpu::BindGroupLayout,
    material_lean_layout: wgpu::BindGroupLayout,
    material_unlit_layout: wgpu::BindGroupLayout,
    custom_layouts: HashMap<Material3dResourceLayout, (wgpu::BindGroupLayout, u64)>,
    pub(super) shadow_camera_layout: wgpu::BindGroupLayout,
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
        const BOTH: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX_FRAGMENT;
        const VERTEX: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX;
        const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let [irradiance, specular, brdf, ibl_sampler] = VIEW_LAYOUT_ENTRIES;
        let surface_view = buffer_entry::<SurfaceView>(
            SURFACE_VIEW_BINDING,
            FRAGMENT,
            wgpu::BufferBindingType::Uniform,
        );
        let lit_view_entries = [
            buffer_entry::<ViewData>(0, BOTH, wgpu::BufferBindingType::Uniform),
            storage_entry::<LightData>(1, FRAGMENT),
            depth_texture_entry(4, wgpu::TextureViewDimension::D2Array),
            wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                count: None,
            },
            depth_texture_entry(7, wgpu::TextureViewDimension::D2),
            storage_entry::<TileData>(8, FRAGMENT),
            irradiance,
            specular,
            brdf,
            ibl_sampler,
            storage_entry::<u32>(13, FRAGMENT),
            texture_layout_entry(14),
            wgpu::BindGroupLayoutEntry {
                binding: 15,
                visibility: FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
                count: None,
            },
            storage_entry::<ProbeBufferLayout>(16, FRAGMENT),
            froxel_lut_layout(21),
            surface_view,
        ];
        let view_layout = layout("nara_3d_lean_view", &lit_view_entries);
        let mut full_view_entries = lit_view_entries.to_vec();
        full_view_entries.push(texture_layout_entry(17));
        let full_view_layout = layout("nara_3d_full_view", &full_view_entries);
        // Late transmissive surfaces have no opaque GTAO coverage. Reserve that slot for scene color.
        full_view_entries.retain(|entry| entry.binding != 14);
        let transmission_view_layout = layout("nara_3d_transmission_view", &full_view_entries);
        let sky_view_layout = layout(
            "nara_3d_sky_view",
            &[
                buffer_entry::<ViewData>(0, FRAGMENT, wgpu::BufferBindingType::Uniform),
                texture_layout_entry(2),
                sampler_layout_entry(3),
                specular,
                ibl_sampler,
                storage_entry::<ProbeBufferLayout>(16, FRAGMENT),
            ],
        );
        let atmospheric_sky_layout = layout(
            "nara_3d_atmospheric_sky_view",
            &[
                buffer_entry::<ViewData>(0, FRAGMENT, wgpu::BufferBindingType::Uniform),
                buffer_entry::<AtmosphereParams>(1, FRAGMENT, wgpu::BufferBindingType::Uniform),
            ],
        );
        let view_entry = buffer_entry::<ViewData>(0, BOTH, wgpu::BufferBindingType::Uniform);
        let unlit_view_layout = layout(
            "nara_3d_unlit_view",
            &[view_entry, froxel_lut_layout(21), surface_view],
        );
        let depth_view_layout = layout("nara_3d_depth_view", &[view_entry]);
        let geometry_layout = layout(
            "nara_3d_geometry",
            &[
                storage_entry::<DrawData>(0, BOTH),
                storage_entry::<[[f32; 4]; 4]>(1, VERTEX),
                storage_entry::<u32>(2, VERTEX),
                storage_entry::<SurfaceData>(3, FRAGMENT),
                storage_entry::<u32>(4, VERTEX),
                wgpu::BindGroupLayoutEntry {
                    visibility: VERTEX,
                    ..texture_layout_entry(5)
                },
                wgpu::BindGroupLayoutEntry {
                    visibility: VERTEX,
                    ..sampler_layout_entry(6)
                },
            ],
        );
        let material_entries: [wgpu::BindGroupLayoutEntry; TEXTURE_SLOTS * 2] =
            std::array::from_fn(|index| {
                if index.is_multiple_of(2) {
                    texture_layout_entry(index as u32)
                } else {
                    sampler_layout_entry(index as u32)
                }
            });
        let material_layout = |label, tier: MaterialLayoutTier| {
            let mut entries = material_entries[..tier.material_texture_slots() * 2].to_vec();
            if tier == MaterialLayoutTier::FullPbr {
                entries.retain(|entry| stock_texture_binding(tier, entry.binding));
                entries[10].ty = wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                };
            }
            layout(label, &entries)
        };
        let material_full_layout =
            material_layout("nara_3d_material_full", MaterialLayoutTier::FullPbr);
        let material_lean_layout =
            material_layout("nara_3d_material_lean", MaterialLayoutTier::LeanPbr);
        let material_unlit_layout =
            material_layout("nara_3d_material_unlit", MaterialLayoutTier::UnlitCustom);
        let shadow_camera_layout = layout(
            "nara_3d_shadow_camera",
            &[
                view_entry,
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: BOTH,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(super::frame::SHADOW_UNIFORM_SIZE),
                    },
                    count: None,
                },
            ],
        );
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_3d_shadow_compare"),
            compare: Some(wgpu::CompareFunction::GreaterEqual),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_pbr"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR)),
        });
        Self {
            device: device.clone(),
            pipeline_cache,
            shader,
            atmospheric_shader: None,
            transmission_shader: None,
            transmission_layout: None,
            scene_color_mips: Default::default(),
            fallback_shaders: Default::default(),
            full_view_layout,
            transmission_view_layout,
            view_layout,
            unlit_view_layout,
            sky_view_layout,
            atmospheric_sky_layout,
            depth_view_layout,
            motion_view_layout: OnceCell::new(),
            geometry_layout,
            material_full_layout,
            material_lean_layout,
            material_unlit_layout,
            custom_layouts: HashMap::new(),
            shadow_camera_layout,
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
        let key = PipelineKey(
            kind,
            MaterialPipelineKey {
                tier,
                custom: None,
                fallback,
                transmission,
            },
        );
        if let Some(pipeline) = self.cache(kind).resident(&key, frame) {
            return Ok(pipeline);
        }
        if transmission {
            let prepared = self.create_transmission_pipeline(kind);
            return self
                .cache(kind)
                .get_or_try_create(key, frame, |_| Ok(prepared));
        }
        let source =
            (fallback || tier != MaterialLayoutTier::FullPbr).then(|| fallback_source(tier));
        let mut replay_shaders = ReplayShaders::default();
        let replay = replay_shaders.for_pass(&self.device, kind, tier, source);
        let shader = if let Some(replay) = replay {
            replay.module.clone()
        } else if matches!(kind, PassPipeline::Sky(_, _, true)) {
            self.atmospheric_shader
                .get_or_insert_with(|| {
                    self.device
                        .create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some("nara_3d_atmospheric_sky"),
                            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(ATMOSPHERIC_SKY)),
                        })
                })
                .clone()
        } else {
            self.stock_shader(tier, fallback)
        };
        let pipeline = self.create_pipeline(kind, tier, &shader, None, replay);
        self.cache(kind)
            .get_or_try_create(key, frame, |_| Ok((pipeline, None)))
    }

    fn create_transmission_pipeline(&mut self, kind: PassPipeline) -> PreparedPipeline {
        let shader = tier_shader(
            &self.device,
            &mut self.transmission_shader,
            PBR_TRANSMISSION,
        )
        .clone();
        let layout = self
            .transmission_layout
            .get_or_insert_with(|| {
                self.device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("nara_3d_stock_scene_color"),
                        entries: &[texture_layout_entry(2)],
                    })
            })
            .clone();
        let mut compiler = self.pipeline_compiler(MaterialLayoutTier::FullPbr, false);
        compiler.view = self.transmission_view_layout.clone();
        #[cfg(test)]
        self.creations.set(self.creations.get() + 1);
        (
            compiler.create(kind, &shader, Some(&layout), None),
            Some(layout),
        )
    }

    fn stock_shader(&mut self, tier: MaterialLayoutTier, fallback: bool) -> wgpu::ShaderModule {
        if !fallback && tier == MaterialLayoutTier::FullPbr {
            &self.shader
        } else {
            tier_shader(
                &self.device,
                &mut self.fallback_shaders[tier as usize],
                fallback_source(tier),
            )
        }
        .clone()
    }

    fn create_pipeline(
        &self,
        kind: PassPipeline,
        tier: MaterialLayoutTier,
        shader: &wgpu::ShaderModule,
        group: Option<&wgpu::BindGroupLayout>,
        replay: Option<&ReplayShader>,
    ) -> wgpu::RenderPipeline {
        #[cfg(test)]
        self.creations.set(self.creations.get() + 1);
        self.pipeline_compiler(tier, matches!(kind, PassPipeline::Motion(..)))
            .create(kind, shader, group, replay)
    }

    pub(super) fn motion_view_layout(&self) -> &wgpu::BindGroupLayout {
        self.motion_view_layout.get_or_init(|| {
            self.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara_3d_motion_view"),
                    entries: &[
                        buffer_entry::<ViewData>(
                            0,
                            wgpu::ShaderStages::VERTEX_FRAGMENT,
                            wgpu::BufferBindingType::Uniform,
                        ),
                        buffer_entry::<MotionUniform>(
                            motion::VIEW_BINDING,
                            wgpu::ShaderStages::VERTEX_FRAGMENT,
                            wgpu::BufferBindingType::Uniform,
                        ),
                        storage_entry::<DrawData>(motion::POSE_BINDING, wgpu::ShaderStages::VERTEX),
                        storage_entry::<[[f32; 4]; 4]>(
                            motion::JOINT_BINDING,
                            wgpu::ShaderStages::VERTEX,
                        ),
                    ],
                })
        })
    }

    fn pipeline_compiler(&self, tier: MaterialLayoutTier, motion: bool) -> PipelineCompiler {
        let view = match tier {
            MaterialLayoutTier::UnlitCustom => &self.unlit_view_layout,
            MaterialLayoutTier::LeanPbr => &self.view_layout,
            MaterialLayoutTier::FullPbr => &self.full_view_layout,
        };
        PipelineCompiler {
            device: self.device.clone(),
            pipeline_cache: self.pipeline_cache.clone(),
            view: view.clone(),
            material: self.material_layout(tier).clone(),
            depth: self.depth_view_layout.clone(),
            motion: motion.then(|| self.motion_view_layout().clone()),
            geometry: self.geometry_layout.clone(),
            shadow: self.shadow_camera_layout.clone(),
            sky: self.sky_view_layout.clone(),
            atmosphere: self.atmospheric_sky_layout.clone(),
        }
    }
}

struct PipelineCompiler {
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    view: wgpu::BindGroupLayout,
    material: wgpu::BindGroupLayout,
    depth: wgpu::BindGroupLayout,
    motion: Option<wgpu::BindGroupLayout>,
    geometry: wgpu::BindGroupLayout,
    shadow: wgpu::BindGroupLayout,
    sky: wgpu::BindGroupLayout,
    atmosphere: wgpu::BindGroupLayout,
}

impl PipelineCompiler {
    fn create(
        &self,
        kind: PassPipeline,
        shader: &wgpu::ShaderModule,
        group: Option<&wgpu::BindGroupLayout>,
        replay: Option<&ReplayShader>,
    ) -> wgpu::RenderPipeline {
        let device = &self.device;
        let (view, uses_material, vertex, fragment, primitive, write, compare, target) = match kind
        {
            PassPipeline::Mesh(key, format, _, layer) => (
                &self.view,
                true,
                "vs_mesh",
                Some(match (key.alpha, key.dithered) {
                    (Alpha::Opaque, false) => "fs_opaque",
                    (Alpha::Mask, false) => "fs_mask",
                    (Alpha::Blend, false) => "fs_blend",
                    (Alpha::Opaque, true) => "fs_opaque_lod",
                    (Alpha::Mask, true) => "fs_mask_lod",
                    (Alpha::Blend, true) => "fs_blend_lod",
                }),
                key.primitive(),
                layer == DrawLayer::SceneColorOpaque,
                if layer == DrawLayer::Opaque {
                    wgpu::CompareFunction::Equal
                } else {
                    wgpu::CompareFunction::GreaterEqual
                },
                Some(color_target(format, key.alpha == Alpha::Blend)),
            ),
            PassPipeline::Wireframe(key, format, _) => (
                &self.depth,
                false,
                "vs_mesh",
                Some(if key.dithered {
                    "fs_wireframe_lod"
                } else {
                    "fs_wireframe"
                }),
                key.primitive(),
                false,
                wgpu::CompareFunction::GreaterEqual,
                Some(color_target(format, false)),
            ),
            PassPipeline::Sky(format, _, atmosphere) => (
                if atmosphere {
                    &self.atmosphere
                } else {
                    &self.sky
                },
                false,
                "vs_sky",
                Some("fs_sky"),
                wgpu::PrimitiveState::default(),
                false,
                wgpu::CompareFunction::Always,
                Some(color_target(format, !atmosphere)),
            ),
            PassPipeline::Depth(key, _, _) => (
                &self.depth,
                key.alpha == Alpha::Mask,
                "vs_mesh",
                match (key.alpha == Alpha::Mask, key.dithered) {
                    (false, false) => None,
                    (true, false) => Some("fs_depth_mask"),
                    (false, true) => Some("fs_depth_lod"),
                    (true, true) => Some("fs_depth_mask_lod"),
                },
                key.primitive(),
                true,
                wgpu::CompareFunction::GreaterEqual,
                None,
            ),
            PassPipeline::Motion(key, _, wireframe) => (
                self.motion.as_ref().expect("motion view layout"),
                key.alpha == Alpha::Mask,
                "vs",
                Some(match (key.alpha == Alpha::Mask, key.dithered) {
                    (false, false) => "fs_opaque",
                    (true, false) => "fs_mask",
                    (false, true) => "fs_opaque_lod",
                    (true, true) => "fs_mask_lod",
                }),
                key.primitive(),
                false,
                if wireframe {
                    wgpu::CompareFunction::GreaterEqual
                } else {
                    wgpu::CompareFunction::Equal
                },
                Some(color_target(motion::FORMAT, false)),
            ),
            PassPipeline::Reflectance(key, _) => (
                &self.view,
                true,
                "vs_mesh",
                Some(match (key.alpha == Alpha::Mask, key.dithered) {
                    (false, false) => "fs_opaque",
                    (true, false) => "fs_mask",
                    (false, true) => "fs_opaque_lod",
                    (true, true) => "fs_mask_lod",
                }),
                key.primitive(),
                false,
                wgpu::CompareFunction::Equal,
                Some(color_target(super::reflectance::FORMAT, false)),
            ),
            PassPipeline::Outline(key, _, occluded) => (
                &self.depth,
                key.alpha != Alpha::Opaque,
                "vs_mesh",
                Some(match (key.alpha, key.dithered) {
                    (Alpha::Opaque, false) => "fs_outline",
                    (Alpha::Mask, false) => "fs_outline_mask",
                    (Alpha::Blend, false) => "fs_outline_blend",
                    (Alpha::Opaque, true) => "fs_outline_lod",
                    (Alpha::Mask, true) => "fs_outline_mask_lod",
                    (Alpha::Blend, true) => "fs_outline_blend_lod",
                }),
                key.primitive(),
                false,
                if occluded {
                    wgpu::CompareFunction::Always
                } else {
                    wgpu::CompareFunction::GreaterEqual
                },
                Some(wgpu::ColorTargetState {
                    format: OUTLINE_FORMAT,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Max,
                        },
                        alpha: wgpu::BlendComponent::REPLACE,
                    }),
                    write_mask: wgpu::ColorWrites::RED,
                }),
            ),
            PassPipeline::Shadow(key) => (
                &self.shadow,
                key.alpha == Alpha::Mask,
                "vs_shadow",
                (key.alpha == Alpha::Mask).then_some("fs_shadow_mask"),
                key.primitive(),
                true,
                wgpu::CompareFunction::GreaterEqual,
                None,
            ),
        };
        let indirect = matches!(kind, PassPipeline::Mesh(key, ..) | PassPipeline::Depth(key, ..) if key.indirect);
        let vertex = if indirect { "vs_mesh_indirect" } else { vertex };
        let replay_vertex = replay
            .filter(|_| matches!(kind, PassPipeline::Motion(..)))
            .map(|shader| format!("{}{}", shader.prefix, vertex));
        let replay_fragment = replay
            .zip(fragment)
            .map(|(shader, entry)| format!("{}{}", shader.prefix, entry));
        let shader = replay.map_or(shader, |replay| &replay.module);
        let vertex = replay_vertex.as_deref().unwrap_or(vertex);
        let fragment = replay_fragment.as_deref().or(fragment);
        let mesh_buffers = [
            Some(Vertex::LAYOUT),
            Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<u32>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &wgpu::vertex_attr_array![8 => Uint32],
            }),
        ];
        let vertex_count =
            usize::from(!matches!(kind, PassPipeline::Sky(..))) + usize::from(indirect);
        let has_color = target.is_some();
        let targets = [target.clone(), target.clone(), target];
        let target_count = if matches!(kind, PassPipeline::Reflectance(..)) {
            3
        } else {
            1
        };
        let samples = match kind {
            PassPipeline::Mesh(_, _, samples, _)
            | PassPipeline::Wireframe(_, _, samples)
            | PassPipeline::Sky(_, samples, _)
            | PassPipeline::Depth(_, samples, _)
            | PassPipeline::Motion(_, samples, _)
            | PassPipeline::Reflectance(_, samples)
            | PassPipeline::Outline(_, samples, _) => samples,
            PassPipeline::Shadow(..) => MsaaSamples::Off,
        };
        let sky = matches!(kind, PassPipeline::Sky(..));
        let bind_groups = [
            Some(view),
            (!sky).then_some(&self.geometry),
            uses_material.then_some(&self.material),
            group,
        ];
        let group_count = if group.is_some() {
            4
        } else if uses_material {
            3
        } else if sky {
            1
        } else {
            2
        };
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_pbr"),
            bind_group_layouts: &bind_groups[..group_count],
            immediate_size: 0,
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nara_3d_pbr"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some(vertex),
                compilation_options: Default::default(),
                buffers: &mesh_buffers[..vertex_count],
            },
            primitive,
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(write),
                depth_compare: Some(compare),
                stencil: Default::default(),
                bias: match kind {
                    PassPipeline::Shadow(key)
                        if key.topology == wgpu::PrimitiveTopology::TriangleList =>
                    {
                        wgpu::DepthBiasState {
                            constant: -1,
                            slope_scale: -1.5,
                            clamp: 0.0,
                        }
                    }
                    // Push wireframe prepass triangles slightly away in reverse-Z so
                    // exact-vertex wireframe lines win GreaterEqual even on sloped planes.
                    // WebGPU forbids non-zero depth bias on non-triangle topologies.
                    PassPipeline::Depth(key, _, true)
                        if key.topology == wgpu::PrimitiveTopology::TriangleList =>
                    {
                        wgpu::DepthBiasState {
                            constant: -2,
                            slope_scale: -1.5,
                            clamp: 0.0,
                        }
                    }
                    _ => Default::default(),
                },
            }),
            multisample: wgpu::MultisampleState {
                count: samples.count(),
                ..Default::default()
            },
            fragment: fragment.map(|entry_point| wgpu::FragmentState {
                module: shader,
                entry_point: Some(entry_point),
                compilation_options: Default::default(),
                targets: if has_color {
                    &targets[..target_count]
                } else {
                    &[]
                },
            }),
            multiview_mask: None,
            cache: self.pipeline_cache.as_ref(),
        })
    }
}

struct ReplayShader {
    module: wgpu::ShaderModule,
    prefix: String,
}

#[derive(Default)]
struct ReplayShaders {
    motion: [Option<ReplayShader>; 2],
    reflectance: Option<ReplayShader>,
    transparent: Option<ReplayShader>,
}

impl ReplayShaders {
    fn for_pass(
        &mut self,
        device: &wgpu::Device,
        pass: PassPipeline,
        tier: MaterialLayoutTier,
        material: Option<&str>,
    ) -> Option<&ReplayShader> {
        match pass {
            PassPipeline::Motion(_, samples, _) => {
                let per_sample = samples == MsaaSamples::X4;
                Some(
                    self.motion[usize::from(per_sample)]
                        .get_or_insert_with(|| ReplayShader::motion(device, material, per_sample)),
                )
            }
            PassPipeline::Reflectance(..) => Some(self.reflectance.get_or_insert_with(|| {
                let (prefix, source) = ReplayShader::reflectance(tier, material.unwrap_or(PBR));
                ReplayShader::new(device, prefix, Cow::Owned(source))
            })),
            PassPipeline::Mesh(key, ..) if key.alpha == Alpha::Blend => {
                Some(self.transparent.get_or_insert_with(|| {
                    ReplayShader::append(
                        device,
                        material.unwrap_or(PBR),
                        "nara_surface_",
                        TRANSPARENT_REPLAY,
                    )
                }))
            }
            _ => None,
        }
    }
}

const TRANSPARENT_REPLAY: &str =
    include_str!(concat!(env!("OUT_DIR"), "/transparent_material.txt"));

impl ReplayShader {
    fn motion(device: &wgpu::Device, material: Option<&str>, per_sample: bool) -> Self {
        const PREFIX: &str = "nara_motion_";
        const SAMPLE_INTERPOLATION: &str = "@interpolate(perspective, sample)";
        const EXTENSION: &str = include_str!(concat!(env!("OUT_DIR"), "/motion_material.txt"));
        if let Some(material) = material {
            return if per_sample {
                Self::append(device, material, PREFIX, EXTENSION)
            } else {
                Self::append(
                    device,
                    material,
                    PREFIX,
                    &EXTENSION.replace(SAMPLE_INTERPOLATION, ""),
                )
            };
        }
        let stock = crate::shader::builtin::MOTION_MESH;
        let source = if per_sample {
            Cow::Borrowed(stock)
        } else {
            Cow::Owned(stock.replace(SAMPLE_INTERPOLATION, ""))
        };
        Self::new(device, PREFIX.to_owned(), source)
    }

    fn reflectance(tier: MaterialLayoutTier, material: &str) -> (String, String) {
        let extension = match tier {
            MaterialLayoutTier::FullPbr => {
                include_str!(concat!(env!("OUT_DIR"), "/reflectance_full.txt"))
            }
            MaterialLayoutTier::LeanPbr => {
                include_str!(concat!(env!("OUT_DIR"), "/reflectance_lean.txt"))
            }
            MaterialLayoutTier::UnlitCustom => {
                include_str!(concat!(env!("OUT_DIR"), "/reflectance_unlit.txt"))
            }
        };
        Self::append_source(material, "nara_surface_", extension)
    }

    fn append(device: &wgpu::Device, material: &str, base_prefix: &str, extension: &str) -> Self {
        let (prefix, source) = Self::append_source(material, base_prefix, extension);
        Self::new(device, prefix, Cow::Owned(source))
    }

    fn append_source(material: &str, base_prefix: &str, extension: &str) -> (String, String) {
        let mut prefix = base_prefix.to_owned();
        while material.contains(&prefix) {
            prefix.push('_');
        }
        let extension = extension.replace(base_prefix, &prefix);
        (prefix, format!("{material}\n\n{extension}"))
    }

    fn new(device: &wgpu::Device, prefix: String, source: Cow<'_, str>) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_material_replay"),
            source: wgpu::ShaderSource::Wgsl(source),
        });
        Self { module, prefix }
    }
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

fn fallback_source(tier: MaterialLayoutTier) -> &'static str {
    match tier {
        MaterialLayoutTier::FullPbr => PBR_FALLBACK_FULL,
        MaterialLayoutTier::LeanPbr => PBR_FALLBACK_LEAN,
        MaterialLayoutTier::UnlitCustom => PBR_FALLBACK_UNLIT,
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

fn depth_texture_entry(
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

fn color_target(format: wgpu::TextureFormat, blend: bool) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format,
        blend: blend.then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    }
}

fn storage_entry<T>(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    buffer_entry::<T>(
        binding,
        visibility,
        wgpu::BufferBindingType::Storage { read_only: true },
    )
}

fn buffer_entry<T>(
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
