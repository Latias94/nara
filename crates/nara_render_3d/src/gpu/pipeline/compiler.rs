#[cfg(feature = "shader-reflect")]
use crate::gpu::GpuResult;
use crate::gpu::bindings;
use nara_asset::BlendMode;
use nara_pbr_shader::{CompiledMaterial3d, PsoAlphaMode};
#[cfg(feature = "shader-reflect")]
use nara_render_core::gpu::WgpuRenderError;
use nara_render_core::gpu::mesh_asset::{AuxVertex, Vertex};
use std::borrow::Cow;

use super::{
    BackgroundPass, DEPTH_FORMAT, DrawLayer, MaterialLayoutTier, MsaaSamples, OUTLINE_FORMAT,
    OpaqueMrt, PassPipeline, Pipelines, RasterPipeline, depth_state,
};
use crate::gpu::{
    motion, oit,
    reflectance::{self, SurfaceReplay},
};

fn deformed_layout(history: bool) -> wgpu::VertexBufferLayout<'static> {
    const fn attributes(first: u32) -> [wgpu::VertexAttribute; 3] {
        use wgpu::{VertexAttribute, VertexFormat::*};
        [
            VertexAttribute {
                format: Float32x3,
                offset: 0,
                shader_location: first,
            },
            VertexAttribute {
                format: Float32x3,
                offset: 16,
                shader_location: first + 1,
            },
            VertexAttribute {
                format: Float32x4,
                offset: 32,
                shader_location: first + 2,
            },
        ]
    }
    const CURRENT: [wgpu::VertexAttribute; 3] = attributes(0);
    const PREVIOUS: [wgpu::VertexAttribute; 3] = attributes(12);
    wgpu::VertexBufferLayout {
        array_stride: size_of::<nara_render_core::gpu::compute::deformed_pool::DeformedVertex>()
            as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: if history { &PREVIOUS } else { &CURRENT },
    }
}

impl Pipelines {
    pub(super) fn pipeline_compiler(
        &self,
        key: &super::MaterialPipelineKey,
        batch: &super::telemetry::Batch,
        passes: &[PassPipeline],
    ) -> PipelineCompiler {
        PipelineCompiler {
            batch: batch.clone(),
            tier: key.tier,
            device: self.device.clone(),
            pipeline_cache: self.pipeline_cache.clone(),
            material: passes.iter().any(|p| p.uses_material_group()).then(|| {
                if key.bindless {
                    self.material_lean_bindless_layout
                        .as_ref()
                        .expect("admitted bindless material")
                } else {
                    self.material_layout(key.tier)
                }
                .clone()
            }),
            // The group has already passed the layout check. Sky uses only group zero.
            geometry: passes
                .iter()
                .any(|p| !matches!(p, PassPipeline::Sky(..)))
                .then(|| self.geometry().expect("admitted mesh layout").clone()),
        }
    }
}

pub(super) struct PipelineCompiler {
    batch: super::telemetry::Batch,
    tier: MaterialLayoutTier,
    pub(super) device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    material: Option<wgpu::BindGroupLayout>,
    geometry: Option<wgpu::BindGroupLayout>,
}

impl PipelineCompiler {
    pub(super) fn create(
        &self,
        kind: PassPipeline,
        view_layout: &wgpu::BindGroupLayout,
        shader: &wgpu::ShaderModule,
        group: Option<&wgpu::BindGroupLayout>,
        replay: Option<&ReplayShader>,
    ) -> wgpu::RenderPipeline {
        let device = &self.device;
        let uses_material = kind.uses_material_group();
        let mesh = kind.mesh();
        let indirect = mesh.is_some_and(|key| key.indirect);
        let has_aux = mesh.is_some_and(|key| key.has_aux);
        let stream = mesh.map_or_else(Default::default, |key| key.stream);
        use PassPipeline::*;
        let vertex = match kind {
            Sky(..) => "vs_sky",
            Shadow(..) => "vs_shadow",
            _ if kind.uses_motion() => "vs",
            _ => "vs_mesh",
        };
        let fragment = kind.fragment();
        let primitive = match kind {
            MToonOutline(key, ..) | BloomMask(key, _, true) => key.mtoon_outline_primitive(),
            _ => mesh.map_or_else(Default::default, |key| key.primitive()),
        };
        let write = match kind {
            Mesh(_, _, _, layer, ..) => matches!(
                layer,
                DrawLayer::SceneColorOpaque | DrawLayer::TransparentWithZWrite
            ),
            MToonOutline(_, _, _, layer, _) => layer < DrawLayer::Transparent,
            Depth(..)
            | Shadow(_)
            | SurfaceReplay(_, _, reflectance::SurfaceReplay::Center, _)
            | XRaySilhouette(..) => true,
            _ => false,
        };
        use wgpu::CompareFunction::*;
        let compare = match kind {
            Sky(..) | Outline(_, _, true) => Always,
            Mesh(_, _, _, DrawLayer::Opaque, ..) | Motion(_, _, false) => Equal,
            BloomMask(key, ..) if key.alpha.blend().is_none() => Equal,
            SurfaceReplay(_, _, reflectance::SurfaceReplay::Reactive, _) => GreaterEqual,
            SurfaceReplay(..) if !write => Equal,
            _ => GreaterEqual,
        };
        let mrt = kind.mrt();
        let vertex = nara_pbr_shader::replay::vertex_entry(vertex, indirect, has_aux);
        use super::VertexStream;
        let history = kind.uses_motion() && stream == VertexStream::History;
        let fallback = kind.uses_motion() && stream == VertexStream::Deformed;
        let suffix = if history {
            "_history"
        } else if fallback {
            "_deformed"
        } else {
            ""
        };
        let replay_vertex = replay
            .filter(|_| kind.uses_motion())
            .map(|shader| format!("{}{}{suffix}", shader.prefix, vertex));
        let replay_fragment = replay.zip(fragment).map(|(shader, entry)| {
            let suffix = if mrt == OpaqueMrt::COLOR { "" } else { "mrt_" };
            format!("{}{suffix}{entry}", shader.prefix)
        });
        let shader = replay.map_or(shader, |replay| &replay.module);
        let vertex = replay_vertex.as_deref().unwrap_or(vertex);
        let fragment = replay_fragment.as_deref().or(fragment);
        let (mesh_buffers, vertex_count) = kind.vertex_layouts();
        let (samples, targets, count) = kind.targets();
        let sky = matches!(kind, PassPipeline::Sky(..));
        let bind_groups = [
            Some(view_layout),
            self.geometry.as_ref().filter(|_| !sky),
            self.material.as_ref().filter(|_| uses_material),
            group,
        ];
        let group_count = bind_groups.iter().rposition(Option::is_some).unwrap() + 1;
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_pbr"),
            bind_group_layouts: &bind_groups[..group_count],
            immediate_size: 0,
        });
        let constants = kind.specialization().constants();
        let fragment_constants = kind.fragment_constants(self.tier, &constants);
        self.batch.create(kind, || {
            RasterPipeline {
                label: "nara_3d_pbr",
                vertex: (shader, vertex),
                fragment: fragment.map(|entry| (shader, entry)),
                layout: Some(&layout),
                buffers: &mesh_buffers[..vertex_count],
                primitive,
                depth: Some(wgpu::DepthStencilState {
                    // Reverse-Z needs negative bias. WebGPU only permits this for triangles.
                    bias: match kind {
                        Shadow(key) | Depth(key, _, true)
                            if key.topology == wgpu::PrimitiveTopology::TriangleList =>
                        {
                            wgpu::DepthBiasState {
                                constant: if matches!(kind, Shadow(_)) { -1 } else { -2 },
                                slope_scale: -1.5,
                                clamp: 0.0,
                            }
                        }
                        _ => Default::default(),
                    },
                    ..depth_state(DEPTH_FORMAT, write, compare)
                }),
                samples: samples.count(),
                colors: &targets[..count],
                cache: self.pipeline_cache.as_ref(),
            }
            .create_with_fragment_constants(device, fragment_constants)
        })
    }
}

pub(super) struct ReplayShader {
    pub(super) module: wgpu::ShaderModule,
    prefix: String,
}

#[derive(Default)]
pub(super) struct ReplayShaders {
    has_surface_view: bool,
    motion: [Option<ReplayShader>; 2],
    mrt: [Option<ReplayShader>; 5],
    surface: [Option<ReplayShader>; 2],
    transparent: Option<ReplayShader>,
    oit: Option<ReplayShader>,
}

impl ReplayShaders {
    pub(super) fn for_material(shader: &CompiledMaterial3d) -> Self {
        Self {
            has_surface_view: shader.options().supports_transmission(),
            ..Self::default()
        }
    }

    #[cfg(feature = "shader-reflect")]
    pub(super) fn parameter_motion(
        &mut self,
        device: &wgpu::Device,
        shader: &CompiledMaterial3d,
        source: &str,
        pass: PassPipeline,
    ) -> GpuResult<&ReplayShader> {
        let (replay, extension) = self.motion_variant(pass, self.has_surface_view);
        if replay.is_none() {
            let (prefix, source) =
                nara_pbr_shader::replay::append_source(source, "nara_motion_", extension);
            let source = shader
                .motion_parameter_source(&source, &prefix)
                .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
            *replay = Some(ReplayShader::new(device, prefix, Cow::Owned(source)));
        }
        Ok(replay
            .as_ref()
            .expect("material motion replay was compiled"))
    }

    fn motion_variant(
        &mut self,
        pass: PassPipeline,
        glass: bool,
    ) -> (&mut Option<ReplayShader>, &'static str) {
        if let PassPipeline::Motion(_, samples, _) = pass {
            let msaa = samples == MsaaSamples::X4;
            return (&mut self.motion[usize::from(msaa)], motion_extension(msaa));
        }
        let mrt = pass.mrt();
        let (index, source) = match (mrt.normal, mrt.velocity) {
            (true, false) if glass => (3, crate::shader::builtin::mrt_glass_normal()),
            (true, true) if glass => (4, crate::shader::builtin::mrt_glass_both()),
            (true, false) => (0, crate::shader::builtin::mrt_normal()),
            (false, true) => (1, crate::shader::builtin::mrt_velocity()),
            (true, true) => (2, crate::shader::builtin::mrt_both()),
            _ => unreachable!("color-only mesh has no MRT extension"),
        };
        (&mut self.mrt[index], source)
    }

    pub(super) fn mrt_shader(
        &mut self,
        device: &wgpu::Device,
        pass: PassPipeline,
        source: &str,
        glass: bool,
    ) -> &ReplayShader {
        let (slot, extension) = self.motion_variant(pass, glass);
        slot.get_or_insert_with(|| ReplayShader::append(device, source, "nara_motion_", extension))
    }

    pub(super) fn for_pass(
        &mut self,
        device: &wgpu::Device,
        pass: PassPipeline,
        tier: MaterialLayoutTier,
        source: &str,
        stock_motion: bool,
    ) -> Option<&ReplayShader> {
        match pass {
            PassPipeline::Motion(_, samples, _) => {
                let per_sample = samples == MsaaSamples::X4;
                Some(self.motion[usize::from(per_sample)].get_or_insert_with(|| {
                    ReplayShader::motion(device, (!stock_motion).then_some(source), per_sample)
                }))
            }
            PassPipeline::SurfaceReplay(_, _, output, _) => {
                let extension = match output {
                    SurfaceReplay::Reflectance | SurfaceReplay::Center => {
                        crate::gpu::reflectance::reflectance_replay(tier)
                    }
                    SurfaceReplay::Normals | SurfaceReplay::Reactive => {
                        if tier == MaterialLayoutTier::FullPbr {
                            crate::shader::builtin::normal_material_full()
                        } else {
                            crate::shader::builtin::normal_material()
                        }
                    }
                };
                Some(
                    self.surface[usize::from(matches!(
                        output,
                        SurfaceReplay::Normals | SurfaceReplay::Reactive
                    ))]
                    .get_or_insert_with(|| {
                        ReplayShader::append(device, source, "nara_surface_", extension)
                    }),
                )
            }
            PassPipeline::Mesh(..) if pass.mrt() != OpaqueMrt::COLOR => {
                Some(self.mrt_shader(device, pass, source, self.has_surface_view))
            }
            PassPipeline::Mesh(_, _, _, DrawLayer::Oit, ..)
            | PassPipeline::MToonOutline(_, _, _, DrawLayer::Oit, _) => {
                Some(self.oit.get_or_insert_with(|| {
                    ReplayShader::append(
                        device,
                        source,
                        "nara_surface_",
                        nara_pbr_shader::builtin::oit_material(),
                    )
                }))
            }
            PassPipeline::Mesh(key, ..) | PassPipeline::MToonOutline(key, ..)
                if key.alpha.blend().is_some() =>
            {
                Some(self.transparent.get_or_insert_with(|| {
                    ReplayShader::append(
                        device,
                        source,
                        "nara_surface_",
                        crate::shader::builtin::transparent_material(),
                    )
                }))
            }
            _ => None,
        }
    }
}

fn motion_extension(per_sample: bool) -> &'static str {
    if per_sample {
        crate::shader::builtin::motion_material_msaa()
    } else {
        crate::shader::builtin::motion_material()
    }
}

impl ReplayShader {
    fn motion(device: &wgpu::Device, material: Option<&str>, per_sample: bool) -> Self {
        const PREFIX: &str = "nara_motion_";
        if let Some(material) = material {
            return Self::append(device, material, PREFIX, motion_extension(per_sample));
        }
        let stock = if per_sample {
            crate::shader::builtin::MOTION_MESH_MSAA()
        } else {
            crate::shader::builtin::MOTION_MESH()
        };
        Self::new(device, PREFIX.to_owned(), Cow::Borrowed(stock))
    }

    fn append(device: &wgpu::Device, material: &str, base_prefix: &str, extension: &str) -> Self {
        let (prefix, source) =
            nara_pbr_shader::replay::append_source(material, base_prefix, extension);
        Self::new(device, prefix, Cow::Owned(source))
    }

    fn new(device: &wgpu::Device, prefix: String, source: Cow<'_, str>) -> Self {
        let module = bindings::shader(device, "nara_3d_material_replay", source);
        Self { module, prefix }
    }
}

impl PassPipeline {
    pub(super) fn fragment_constants<'a>(
        self,
        tier: MaterialLayoutTier,
        constants: &'a [(&'static str, f64); 8],
    ) -> &'a [(&'static str, f64)] {
        match (self, tier) {
            (Self::Mesh(..), MaterialLayoutTier::FullPbr) => &constants[..],
            (Self::Mesh(..), MaterialLayoutTier::LeanPbr) => &constants[1..],
            _ => &[],
        }
    }
}

fn oit_target(
    format: wgpu::TextureFormat,
    src_factor: wgpu::BlendFactor,
    dst_factor: wgpu::BlendFactor,
) -> wgpu::ColorTargetState {
    let component = wgpu::BlendComponent {
        src_factor,
        dst_factor,
        operation: wgpu::BlendOperation::Add,
    };
    wgpu::ColorTargetState {
        format,
        blend: Some(wgpu::BlendState {
            color: component,
            alpha: component,
        }),
        write_mask: wgpu::ColorWrites::ALL,
    }
}

fn color_target(format: wgpu::TextureFormat, blend: Option<BlendMode>) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format,
        blend: blend.map(nara_render_core::gpu::material_blend_state),
        write_mask: wgpu::ColorWrites::ALL,
    }
}

impl PassPipeline {
    pub(super) fn mesh(self) -> Option<super::MeshPipeline> {
        use PassPipeline::*;
        match self {
            Sky(..) => None,
            Mesh(k, ..)
            | Wireframe(k, ..)
            | Depth(k, ..)
            | Motion(k, ..)
            | SurfaceReplay(k, ..)
            | Outline(k, ..)
            | MToonOutline(k, ..)
            | XRaySilhouette(k, ..)
            | BloomMask(k, ..)
            | Shadow(k) => Some(k),
        }
    }

    pub(super) fn vertex_layouts(self) -> ([Option<wgpu::VertexBufferLayout<'static>>; 4], usize) {
        use super::VertexStream::*;
        let Some(super::MeshPipeline {
            stream,
            indirect,
            has_aux,
            ..
        }) = self.mesh()
        else {
            return Default::default();
        };
        let baked = stream != Rest;
        debug_assert!(!baked || !indirect);
        let history = self.uses_motion() && stream == History;
        let fallback = self.uses_motion() && stream == Deformed;
        // Slot 1 is shared by mutually exclusive indirect and deformed draws.
        // On a history miss, fetch the prior pose's base from the same rest buffer.
        let mut rest = Vertex::LAYOUT;
        const ATTRIBUTES: [wgpu::VertexAttribute; 8] = {
            let [
                mut position,
                mut normal,
                mut tangent,
                uv0,
                uv1,
                color,
                joints,
                weights,
            ] = *Vertex::LAYOUT.attributes
            else {
                panic!("rest vertex layout")
            };
            position.shader_location = 12;
            normal.shader_location = 13;
            tangent.shader_location = 14;
            [uv0, uv1, color, joints, weights, position, normal, tangent]
        };
        if baked {
            rest.attributes = &ATTRIBUTES[..if fallback { 8 } else { 5 }];
        }
        let slots = [
            Some(rest),
            if baked {
                Some(deformed_layout(false))
            } else {
                indirect.then_some(wgpu::VertexBufferLayout {
                    array_stride: crate::gpu::gpu_driven::INDIRECT_INSTANCE_STRIDE,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![8 => Uint32x4],
                })
            },
            has_aux.then_some(AuxVertex::LAYOUT),
            history.then(|| deformed_layout(true)),
        ];
        let occupied = slots.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
        (slots, occupied)
    }

    fn fragment(self) -> Option<&'static str> {
        use PassPipeline::*;
        if let Sky(_, _, atmosphere, mrt) = self {
            return Some(mrt.background_entry(if atmosphere {
                BackgroundPass::Atmosphere
            } else {
                BackgroundPass::Skybox
            }));
        }
        let key = self.mesh()?;
        let mask = key.alpha == PsoAlphaMode::Mask;
        let lod = usize::from(key.dithered);
        Some(match self {
            Sky(..) => unreachable!(),
            Wireframe(..) => ["fs_wireframe", "fs_wireframe_lod"][lod],
            Shadow(_) if mask => "fs_shadow_mask",
            Shadow(_) => return key.dithered.then_some("fs_shadow_lod"),
            Depth(..) if mask => ["fs_depth_mask", "fs_depth_mask_lod"][lod],
            Depth(..) => return key.dithered.then_some("fs_depth_lod"),
            Outline(..) if mask => ["fs_outline_mask", "fs_outline_mask_lod"][lod],
            Outline(..) if key.alpha.blend().is_some() => {
                ["fs_outline_blend", "fs_outline_blend_lod"][lod]
            }
            Outline(..) => ["fs_outline", "fs_outline_lod"][lod],
            XRaySilhouette(..) if mask => ["fs_xray_mask", "fs_xray_mask_lod"][lod],
            XRaySilhouette(..) => ["fs_xray", "fs_xray_lod"][lod],
            BloomMask(..) if mask => ["fs_bloom_mask_mask", "fs_bloom_mask_mask_lod"][lod],
            BloomMask(..) if key.alpha.blend().is_some() => {
                ["fs_bloom_mask_blend", "fs_bloom_mask_blend_lod"][lod]
            }
            BloomMask(..) => ["fs_bloom_mask", "fs_bloom_mask_lod"][lod],
            SurfaceReplay(_, _, reflectance::SurfaceReplay::Reactive, _) if mask => {
                ["fs_reactive_mask", "fs_reactive_mask_lod"][lod]
            }
            SurfaceReplay(_, _, reflectance::SurfaceReplay::Reactive, _) => {
                ["fs_reactive", "fs_reactive_lod"][lod]
            }
            SurfaceReplay(_, _, reflectance::SurfaceReplay::Normals, _) if mask => {
                ["fs_normal_mask", "fs_normal_mask_lod"][lod]
            }
            SurfaceReplay(_, _, reflectance::SurfaceReplay::Normals, _) => {
                ["fs_normal_opaque", "fs_normal_opaque_lod"][lod]
            }
            Mesh(..) | MToonOutline(..) if key.alpha.blend().is_some() => {
                ["fs_blend", "fs_blend_lod"][lod]
            }
            _ if mask => ["fs_mask", "fs_mask_lod"][lod],
            _ => ["fs_opaque", "fs_opaque_lod"][lod],
        })
    }

    /// Single source for the compiler's formats, blend states and attachment admission.
    pub(super) fn targets(self) -> (MsaaSamples, [Option<wgpu::ColorTargetState>; 3], usize) {
        use PassPipeline::*;
        let mut targets = [None, None, None];
        let mrt = self.mrt();
        let (samples, first) = match self {
            Shadow(_) => return (MsaaSamples::Off, targets, 0),
            Depth(_, s, _) => return (s, targets, 0),
            Mesh(_, _, s, DrawLayer::Oit, ..) | MToonOutline(_, _, s, DrawLayer::Oit, _) => {
                use wgpu::BlendFactor::*;
                targets[0] = Some(oit_target(oit::ACCUM_FORMAT, One, One));
                targets[1] = Some(oit_target(oit::REVEAL_FORMAT, Zero, OneMinusSrc));
                return (s, targets, 2);
            }
            Mesh(k, f, s, ..) | MToonOutline(k, f, s, ..) => (s, color_target(f, k.alpha.blend())),
            Wireframe(_, f, s) => (s, f.into()),
            Sky(f, s, atmosphere, _) => {
                targets = mrt.background_targets(f);
                (
                    s,
                    color_target(f, (!atmosphere).then_some(BlendMode::Premultiplied)),
                )
            }
            Motion(_, s, _) => (
                s,
                if s == MsaaSamples::X4 {
                    motion::MSAA_FORMAT
                } else {
                    motion::FORMAT
                }
                .into(),
            ),
            SurfaceReplay(_, s, reflectance::SurfaceReplay::Reactive, _) => {
                let max = wgpu::BlendComponent {
                    operation: wgpu::BlendOperation::Max,
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                };
                (
                    s,
                    wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::R8Unorm,
                        blend: Some(wgpu::BlendState {
                            color: max,
                            alpha: max,
                        }),
                        write_mask: wgpu::ColorWrites::RED,
                    },
                )
            }
            SurfaceReplay(_, s, output, _) => {
                targets[..output.target_count()].fill(Some(reflectance::FORMAT.into()));
                return (s, targets, output.target_count());
            }
            Outline(_, s, _) => (
                s,
                wgpu::ColorTargetState {
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    ..OUTLINE_FORMAT.into()
                },
            ),
            XRaySilhouette(_, f, s) => (s, f.into()),
            BloomMask(key, s, _) => {
                let blend = key.alpha.blend().map(|_| {
                    let min = wgpu::BlendComponent {
                        operation: wgpu::BlendOperation::Min,
                        src_factor: wgpu::BlendFactor::One,
                        dst_factor: wgpu::BlendFactor::One,
                    };
                    wgpu::BlendState {
                        color: min,
                        alpha: min,
                    }
                });
                (
                    s,
                    wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::R8Unorm,
                        blend,
                        write_mask: wgpu::ColorWrites::RED,
                    },
                )
            }
        };
        targets[0] = Some(first);
        if mrt.normal {
            targets[1].get_or_insert(reflectance::FORMAT.into());
        }
        if mrt.velocity {
            targets[mrt.count() - 1].get_or_insert(motion::FORMAT.into());
        }
        (samples, targets, mrt.count())
    }
}
