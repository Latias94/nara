#[cfg(test)]
use std::cell::Cell;
use std::{borrow::Cow, collections::HashMap, mem::size_of, task::Waker};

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
        ATMOSPHERIC_SKY, PBR, PBR_FALLBACK_FULL, PBR_FALLBACK_LEAN, PBR_FALLBACK_UNLIT,
    },
};

use crate::{MsaaSamples, sky::AtmosphereParams};

use super::{
    DrawPass,
    batch::DrawLayer,
    ibl::VIEW_LAYOUT_ENTRIES,
    instances::DrawData,
    lighting::LightData,
    local_shadows::TileData,
    material::{Alpha, SurfaceData, TEXTURE_SLOTS},
    mesh::Vertex,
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
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey(PassPipeline, MaterialPipelineKey);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PassPipeline {
    Mesh(MeshPipeline, wgpu::TextureFormat, MsaaSamples, DrawLayer),
    Wireframe(MeshPipeline, wgpu::TextureFormat, MsaaSamples),
    Sky(wgpu::TextureFormat, MsaaSamples, bool),
    Depth(MeshPipeline, MsaaSamples, bool),
    Outline(MeshPipeline, MsaaSamples, bool),
    Shadow(MeshPipeline),
}

impl PassPipeline {
    pub(super) fn new(pass: DrawPass, key: MeshPipeline, occluded: bool, layer: DrawLayer) -> Self {
        match pass {
            DrawPass::Scene(format, samples) => Self::Mesh(key, format, samples, layer),
            DrawPass::Wireframe(format, samples) => Self::Wireframe(
                MeshPipeline {
                    topology: match key.topology {
                        wgpu::PrimitiveTopology::TriangleList => wgpu::PrimitiveTopology::LineList,
                        other => other,
                    },
                    alpha: Alpha::Opaque,
                    dithered: key.dithered,
                    double_sided: true,
                    reflected: false,
                    indirect: false,
                },
                format,
                samples,
            ),
            DrawPass::Depth(samples, biased) => Self::Depth(key, samples, biased),
            DrawPass::Outline(samples) => Self::Outline(key, samples, occluded),
            DrawPass::Shadow => Self::Shadow(MeshPipeline {
                dithered: false,
                ..key
            }),
        }
    }

    fn uses_hooks(self, material: &CompiledMaterial3d) -> bool {
        let hooks = material.hooks();
        matches!(self, Self::Mesh(..))
            || hooks.vertex_displace
            || hooks.surface_override
                && match self {
                    Self::Depth(key, ..) | Self::Shadow(key) => key.alpha == Alpha::Mask,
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

pub(super) use groups::{FrameMaterial, MaterialRequests};
use groups::{GroupKey, MaterialState, TrackedGroup, ValidatedMaterial};
pub use prewarm::{PsoPrewarmReport, PsoPrewarmTarget};

pub(super) struct Pipelines {
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    shader: wgpu::ShaderModule,
    atmospheric_shader: Option<wgpu::ShaderModule>,
    fallback_shaders: [Option<wgpu::ShaderModule>; 3],
    pub(super) view_layout: wgpu::BindGroupLayout,
    pub(super) unlit_view_layout: wgpu::BindGroupLayout,
    pub(super) sky_view_layout: wgpu::BindGroupLayout,
    pub(super) atmospheric_sky_layout: wgpu::BindGroupLayout,
    pub(super) depth_view_layout: wgpu::BindGroupLayout,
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
    #[cfg(any(target_family = "wasm", test))]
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
        let view_layout = layout(
            "nara_3d_view",
            &[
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
            ],
        );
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
        let unlit_view_layout = layout("nara_3d_unlit_view", &[view_entry]);
        let depth_view_layout = layout("nara_3d_depth_view", &[view_entry]);
        let geometry_layout = layout(
            "nara_3d_geometry",
            &[
                storage_entry::<DrawData>(0, BOTH),
                storage_entry::<[[f32; 4]; 4]>(1, VERTEX),
                storage_entry::<u32>(2, VERTEX),
                storage_entry::<SurfaceData>(3, FRAGMENT),
                storage_entry::<u32>(4, VERTEX),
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
            layout(
                label,
                &material_entries[..tier.material_texture_slots() * 2],
            )
        };
        let material_full_layout =
            material_layout("nara_3d_material_full", MaterialLayoutTier::FullPbr);
        let material_lean_layout =
            material_layout("nara_3d_material_lean", MaterialLayoutTier::LeanPbr);
        let material_unlit_layout =
            material_layout("nara_3d_material_unlit", MaterialLayoutTier::UnlitCustom);
        let shadow_camera_layout = layout(
            "nara_3d_shadow_camera",
            &[wgpu::BindGroupLayoutEntry {
                binding: 6,
                visibility: VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(size_of::<[[f32; 4]; 4]>() as u64),
                },
                count: None,
            }],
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
            fallback_shaders: Default::default(),
            view_layout,
            unlit_view_layout,
            sky_view_layout,
            atmospheric_sky_layout,
            depth_view_layout,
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
            #[cfg(any(target_family = "wasm", test))]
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
        if layout.bindings().is_empty() {
            return Ok(None);
        }
        if let Some((cached, used)) = self.custom_layouts.get_mut(layout) {
            *used = frame;
            return Ok(Some(cached.clone()));
        }
        let limits = self.device.limits();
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
        let group = self
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara_3d_material_custom"),
                entries: &entries,
            });
        Ok(Some(group))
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
        if matches!(kind, PassPipeline::Depth(..)) {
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
        let key = PipelineKey(
            kind,
            MaterialPipelineKey {
                tier,
                custom: None,
                fallback,
            },
        );
        if let Some(pipeline) = self.cache(kind).resident(&key, frame) {
            return Ok(pipeline);
        }
        let shader = if matches!(kind, PassPipeline::Sky(_, _, true)) {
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
        let pipeline = self.create_pipeline(kind, tier, &shader, None);
        self.cache(kind)
            .get_or_try_create(key, frame, |_| Ok((pipeline, None)))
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
    ) -> wgpu::RenderPipeline {
        #[cfg(test)]
        self.creations.set(self.creations.get() + 1);
        let device = &self.device;
        let material_layout = self.material_layout(tier);
        let (view, uses_material, vertex, fragment, primitive, write, compare, target) = match kind
        {
            PassPipeline::Mesh(key, format, _, layer) => (
                if tier == MaterialLayoutTier::UnlitCustom {
                    &self.unlit_view_layout
                } else {
                    &self.view_layout
                },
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
                &self.depth_view_layout,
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
                    &self.atmospheric_sky_layout
                } else {
                    &self.sky_view_layout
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
                &self.depth_view_layout,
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
            PassPipeline::Outline(key, _, occluded) => (
                &self.depth_view_layout,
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
                &self.shadow_camera_layout,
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
        let targets = [target];
        let samples = match kind {
            PassPipeline::Mesh(_, _, samples, _)
            | PassPipeline::Wireframe(_, _, samples)
            | PassPipeline::Sky(_, samples, _)
            | PassPipeline::Depth(_, samples, _)
            | PassPipeline::Outline(_, samples, _) => samples,
            PassPipeline::Shadow(..) => MsaaSamples::Off,
        };
        let sky = matches!(kind, PassPipeline::Sky(..));
        let bind_groups = [
            Some(view),
            (!sky).then_some(&self.geometry_layout),
            uses_material.then_some(material_layout),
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
                targets: if has_color { &targets } else { &[] },
            }),
            multiview_mask: None,
            cache: self.pipeline_cache.as_ref(),
        })
    }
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
mod tests {
    use naga::{AddressSpace, Binding, BuiltIn, ImageClass, ShaderStage, TypeInner};
    use nara_render_core::material::shader::{has_exact_entry_points, parse_wgsl, validate_wgsl};

    use super::*;
    use crate::Material3d;
    use crate::gpu::{
        clusters::ClusterView,
        fog::ViewFog,
        reflections::{ProbeHeader, ReflectionProbeData},
    };

    #[test]
    fn pbr_permutations_preserve_entry_points_coverage_and_invariant_position() {
        let material = Material3d::from_wgsl(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
        )
        .unwrap();
        let expected = [
            ("vs_mesh", ShaderStage::Vertex),
            ("vs_shadow", ShaderStage::Vertex),
            ("fs_opaque", ShaderStage::Fragment),
            ("fs_mask", ShaderStage::Fragment),
            ("fs_blend", ShaderStage::Fragment),
            ("fs_shadow_mask", ShaderStage::Fragment),
            ("fs_opaque_lod", ShaderStage::Fragment),
            ("fs_mask_lod", ShaderStage::Fragment),
            ("fs_blend_lod", ShaderStage::Fragment),
            ("fs_depth_lod", ShaderStage::Fragment),
            ("fs_depth_mask_lod", ShaderStage::Fragment),
            ("fs_wireframe_lod", ShaderStage::Fragment),
            ("fs_outline_lod", ShaderStage::Fragment),
            ("fs_outline_mask_lod", ShaderStage::Fragment),
            ("fs_outline_blend_lod", ShaderStage::Fragment),
            ("fs_depth_mask", ShaderStage::Fragment),
            ("fs_wireframe", ShaderStage::Fragment),
            ("fs_outline", ShaderStage::Fragment),
            ("fs_outline_mask", ShaderStage::Fragment),
            ("fs_outline_blend", ShaderStage::Fragment),
        ];
        for source in [
            material.shader().source(),
            PBR,
            nara_render_core::shader::builtin::PBR_FALLBACK_FULL,
            PBR_FALLBACK_LEAN,
            PBR_FALLBACK_UNLIT,
        ] {
            let module = parse_wgsl(source).unwrap();
            let info = validate_wgsl(&module, source).unwrap();
            let mut expected = expected.to_vec();
            if source == PBR {
                expected.push(("vs_mesh_indirect", ShaderStage::Vertex));
                expected.extend([
                    ("vs_sky", ShaderStage::Vertex),
                    ("fs_sky", ShaderStage::Fragment),
                ]);
            }
            assert!(has_exact_entry_points(&module, &expected));
            for (index, entry) in module.entry_points.iter().enumerate() {
                let entry_info = info.get_entry_point(index);
                assert_eq!(
                    entry_info.may_kill,
                    matches!(
                        entry.name.as_str(),
                        "fs_mask" | "fs_shadow_mask" | "fs_depth_mask" | "fs_outline_mask"
                    ) || entry.name.ends_with("_lod"),
                    "{}",
                    entry.name,
                );
                assert_pbr_entry_budget(&module, entry, entry_info);
                if matches!(
                    entry.name.as_str(),
                    "vs_mesh" | "vs_mesh_indirect" | "vs_shadow"
                ) {
                    let output = entry.function.result.as_ref().unwrap();
                    let position = Some(Binding::BuiltIn(BuiltIn::Position { invariant: true }));
                    match &module.types[output.ty].inner {
                        TypeInner::Struct { members, .. } => {
                            assert!(members.iter().any(|member| member.binding == position));
                        }
                        _ => assert_eq!(output.binding, position),
                    }
                }
            }
        }
    }

    fn assert_pbr_entry_budget(
        module: &naga::Module,
        entry: &naga::EntryPoint,
        info: &naga::valid::FunctionInfo,
    ) {
        let (mut storage, mut uniforms, mut sampled, mut samplers) = (0, 0, 0, 0);
        for (handle, global) in module.global_variables.iter() {
            if info[handle].is_empty() {
                continue;
            }
            match global.space {
                AddressSpace::Storage { .. } => storage += 1,
                AddressSpace::Uniform => uniforms += 1,
                AddressSpace::Handle => match module.types[global.ty].inner {
                    TypeInner::Image {
                        class: ImageClass::Sampled { .. } | ImageClass::Depth { .. },
                        ..
                    } => sampled += 1,
                    TypeInner::Image {
                        class: ImageClass::External,
                        ..
                    } => {
                        sampled += 4;
                        uniforms += 1;
                        samplers += 1;
                    }
                    TypeInner::Sampler { .. } => samplers += 1,
                    _ => {}
                },
                _ => {}
            }
        }
        let name = &entry.name;
        assert!(uniforms <= 12, "{name} uses {uniforms} uniform buffers");
        if entry.stage == ShaderStage::Fragment {
            assert!(sampled <= 15, "{name} uses {sampled} sampled textures");
            assert!(storage <= 7, "{name} uses {storage} storage buffers");
            assert!(samplers <= 16, "{name} uses {samplers} samplers");
        } else {
            assert!(storage <= 8, "{name} uses {storage} storage buffers");
            let attributes: usize = entry
                .function
                .arguments
                .iter()
                .map(
                    |argument| match (&argument.binding, &module.types[argument.ty].inner) {
                        (Some(Binding::Location { .. }), _) => 1,
                        (None, TypeInner::Struct { members, .. }) => members
                            .iter()
                            .filter(|member| {
                                matches!(member.binding, Some(Binding::Location { .. }))
                            })
                            .count(),
                        _ => 0,
                    },
                )
                .sum();
            assert!(
                attributes <= 16,
                "{name} uses {attributes} vertex attributes"
            );
        }
    }

    #[test]
    fn pbr_buffer_structs_match_host_sizes() {
        let module = parse_wgsl(PBR).unwrap();
        for (name, bytes) in [
            ("ViewData", size_of::<ViewData>()),
            ("ViewFog", size_of::<ViewFog>()),
            ("ClusterView", size_of::<ClusterView>()),
            ("ProbeData", size_of::<ProbeBufferLayout>()),
            ("ProbeHeader", size_of::<ProbeHeader>()),
            ("ReflectionProbeData", size_of::<ReflectionProbeData>()),
            ("DrawData", size_of::<DrawData>()),
            ("SurfaceData", size_of::<SurfaceData>()),
            ("Light", size_of::<LightData>()),
            ("LocalShadowTile", size_of::<TileData>()),
        ] {
            let (_, ty) = module
                .types
                .iter()
                .find(|(_, ty)| ty.name.as_deref() == Some(name))
                .unwrap();
            let TypeInner::Struct { span, .. } = ty.inner else {
                panic!("{name} must be a buffer struct");
            };
            assert_eq!(span as usize, bytes, "{name}");
        }
    }
}
