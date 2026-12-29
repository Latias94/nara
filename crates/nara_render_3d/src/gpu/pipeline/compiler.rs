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
    ) -> PipelineCompiler {
        PipelineCompiler {
            batch: batch.clone(),
            tier: key.tier,
            device: self.device.clone(),
            pipeline_cache: self.pipeline_cache.clone(),
            material: if key.bindless {
                self.material_lean_bindless_layout
                    .as_ref()
                    .expect("admitted bindless material")
            } else {
                self.material_layout(key.tier)
            }
            .clone(),
            geometry: self.geometry_layout.clone(),
            sky: self.sky_view_layout.clone(),
            atmosphere: self.atmospheric_sky_layout.clone(),
        }
    }
}

pub(super) struct PipelineCompiler {
    batch: super::telemetry::Batch,
    tier: MaterialLayoutTier,
    pub(super) device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    material: wgpu::BindGroupLayout,
    geometry: wgpu::BindGroupLayout,
    sky: wgpu::BindGroupLayout,
    atmosphere: wgpu::BindGroupLayout,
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
        let (view, uses_material, vertex, fragment, primitive, write, compare, target) = match kind
        {
            PassPipeline::Mesh(key, format, _, layer, ..) => (
                view_layout,
                true,
                "vs_mesh",
                Some(match (key.alpha, key.dithered) {
                    (PsoAlphaMode::Opaque, false) => "fs_opaque",
                    (PsoAlphaMode::Mask, false) => "fs_mask",
                    (PsoAlphaMode::Blend(_), false) => "fs_blend",
                    (PsoAlphaMode::Opaque, true) => "fs_opaque_lod",
                    (PsoAlphaMode::Mask, true) => "fs_mask_lod",
                    (PsoAlphaMode::Blend(_), true) => "fs_blend_lod",
                }),
                key.primitive(),
                matches!(
                    layer,
                    DrawLayer::SceneColorOpaque | DrawLayer::TransparentWithZWrite
                ),
                if layer == DrawLayer::Opaque {
                    wgpu::CompareFunction::Equal
                } else {
                    wgpu::CompareFunction::GreaterEqual
                },
                Some(color_target(format, key.alpha.blend())),
            ),
            PassPipeline::Wireframe(key, format, _) => (
                view_layout,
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
                Some(color_target(format, None)),
            ),
            PassPipeline::Sky(format, _, atmosphere, mrt) => (
                if atmosphere {
                    &self.atmosphere
                } else {
                    &self.sky
                },
                false,
                "vs_sky",
                Some(mrt.background_entry(if atmosphere {
                    BackgroundPass::Atmosphere
                } else {
                    BackgroundPass::Skybox
                })),
                wgpu::PrimitiveState::default(),
                false,
                wgpu::CompareFunction::Always,
                Some(color_target(
                    format,
                    (!atmosphere).then_some(BlendMode::Premultiplied),
                )),
            ),
            PassPipeline::Depth(key, _, _) => (
                view_layout,
                key.alpha == PsoAlphaMode::Mask,
                "vs_mesh",
                match (key.alpha == PsoAlphaMode::Mask, key.dithered) {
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
            PassPipeline::Motion(key, samples, wireframe) => (
                view_layout,
                key.alpha == PsoAlphaMode::Mask,
                "vs",
                Some(match (key.alpha == PsoAlphaMode::Mask, key.dithered) {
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
                Some(color_target(
                    if samples == MsaaSamples::X4 {
                        motion::MSAA_FORMAT
                    } else {
                        motion::FORMAT
                    },
                    None,
                )),
            ),
            PassPipeline::SurfaceReplay(key, _, output, _) => (
                view_layout,
                true,
                "vs_mesh",
                Some(
                    match (output, key.alpha == PsoAlphaMode::Mask, key.dithered) {
                        (SurfaceReplay::Reflectance | SurfaceReplay::Center, false, false) => {
                            "fs_opaque"
                        }
                        (SurfaceReplay::Reflectance | SurfaceReplay::Center, true, false) => {
                            "fs_mask"
                        }
                        (SurfaceReplay::Reflectance | SurfaceReplay::Center, false, true) => {
                            "fs_opaque_lod"
                        }
                        (SurfaceReplay::Reflectance | SurfaceReplay::Center, true, true) => {
                            "fs_mask_lod"
                        }
                        (SurfaceReplay::Normals, false, false) => "fs_normal_opaque",
                        (SurfaceReplay::Normals, true, false) => "fs_normal_mask",
                        (SurfaceReplay::Normals, false, true) => "fs_normal_opaque_lod",
                        (SurfaceReplay::Normals, true, true) => "fs_normal_mask_lod",
                    },
                ),
                key.primitive(),
                output == SurfaceReplay::Center,
                if output == SurfaceReplay::Center {
                    wgpu::CompareFunction::GreaterEqual
                } else {
                    wgpu::CompareFunction::Equal
                },
                Some(color_target(reflectance::FORMAT, None)),
            ),
            PassPipeline::Outline(key, _, occluded) => (
                view_layout,
                key.alpha != PsoAlphaMode::Opaque,
                "vs_mesh",
                Some(match (key.alpha, key.dithered) {
                    (PsoAlphaMode::Opaque, false) => "fs_outline",
                    (PsoAlphaMode::Mask, false) => "fs_outline_mask",
                    (PsoAlphaMode::Blend(_), false) => "fs_outline_blend",
                    (PsoAlphaMode::Opaque, true) => "fs_outline_lod",
                    (PsoAlphaMode::Mask, true) => "fs_outline_mask_lod",
                    (PsoAlphaMode::Blend(_), true) => "fs_outline_blend_lod",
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
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                }),
            ),
            PassPipeline::MToonOutline(key, format, _, layer, _) => (
                view_layout,
                true,
                "vs_mesh",
                Some(match (key.alpha, key.dithered) {
                    (PsoAlphaMode::Opaque, false) => "fs_opaque",
                    (PsoAlphaMode::Mask, false) => "fs_mask",
                    (PsoAlphaMode::Blend(_), false) => "fs_blend",
                    (PsoAlphaMode::Opaque, true) => "fs_opaque_lod",
                    (PsoAlphaMode::Mask, true) => "fs_mask_lod",
                    (PsoAlphaMode::Blend(_), true) => "fs_blend_lod",
                }),
                key.mtoon_outline_primitive(),
                layer < DrawLayer::Transparent,
                wgpu::CompareFunction::GreaterEqual,
                Some(color_target(format, key.alpha.blend())),
            ),
            PassPipeline::Shadow(key) => (
                view_layout,
                key.alpha == PsoAlphaMode::Mask,
                "vs_shadow",
                match (key.alpha == PsoAlphaMode::Mask, key.dithered) {
                    (true, _) => Some("fs_shadow_mask"),
                    (false, true) => Some("fs_depth_lod"),
                    (false, false) => None,
                },
                key.primitive(),
                true,
                wgpu::CompareFunction::GreaterEqual,
                None,
            ),
        };
        let indirect = matches!(
            kind,
            PassPipeline::Mesh(key, ..)
                | PassPipeline::Depth(key, ..)
                | PassPipeline::Motion(key, ..)
                | PassPipeline::SurfaceReplay(key, ..)
                | PassPipeline::MToonOutline(key, ..)
                | PassPipeline::Shadow(key)
                if key.indirect
        );
        let (has_aux, stream) = match kind {
            PassPipeline::Mesh(key, ..)
            | PassPipeline::Depth(key, ..)
            | PassPipeline::Wireframe(key, ..)
            | PassPipeline::Motion(key, ..)
            | PassPipeline::SurfaceReplay(key, ..)
            | PassPipeline::Outline(key, ..)
            | PassPipeline::MToonOutline(key, ..)
            | PassPipeline::Shadow(key) => (key.has_aux, key.stream),
            PassPipeline::Sky(..) => (false, super::VertexStream::Rest),
        };
        let mrt = kind.mrt();
        let vertex = if mrt.velocity && !matches!(kind, PassPipeline::Sky(..)) {
            "vs"
        } else {
            vertex
        };
        let vertex = nara_pbr_shader::replay::vertex_entry(vertex, indirect, has_aux);
        use super::VertexStream;
        let baked = stream != VertexStream::Rest;
        let history = kind.uses_motion() && stream == VertexStream::History;
        let fallback = kind.uses_motion() && stream == VertexStream::Deformed;
        debug_assert!(!baked || !indirect);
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
        // Slot 1 is shared by mutually exclusive indirect and deformed draws.
        // On a history miss, fetch the prior pose's base from the same rest buffer.
        let mut rest = Vertex::LAYOUT;
        let mut attributes = [Vertex::LAYOUT.attributes[0]; 8];
        if baked {
            attributes[..5].copy_from_slice(&Vertex::LAYOUT.attributes[3..]);
            for (i, attr) in attributes[5..].iter_mut().enumerate() {
                *attr = Vertex::LAYOUT.attributes[i];
                attr.shader_location = 12 + i as u32;
            }
            rest.attributes = &attributes[..if fallback { 8 } else { 5 }];
        }
        let mesh_buffers = [
            Some(rest),
            if baked {
                Some(deformed_layout(false))
            } else {
                indirect.then_some(wgpu::VertexBufferLayout {
                    array_stride: crate::gpu::gpu_driven::INDIRECT_INSTANCE_STRIDE,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![8 => Uint32x3],
                })
            },
            has_aux.then_some(AuxVertex::LAYOUT),
            history.then(|| deformed_layout(true)),
        ];
        let vertex_count = if history {
            4
        } else if has_aux {
            AuxVertex::BUFFER_SLOT as usize + 1
        } else {
            usize::from(!matches!(kind, PassPipeline::Sky(..))) + usize::from(indirect || baked)
        };
        let has_color = target.is_some();
        let mut targets = [target.clone(), target.clone(), target];
        if let PassPipeline::Sky(format, ..) = kind {
            targets = mrt.background_targets(format);
        } else {
            if mrt.normal {
                targets[1] = Some(reflectance::FORMAT.into());
            }
            if mrt.velocity {
                targets[mrt.count() - 1] = Some(motion::FORMAT.into());
            }
        }
        let target_count = match kind {
            PassPipeline::Mesh(_, _, _, DrawLayer::Oit, ..)
            | PassPipeline::MToonOutline(_, _, _, DrawLayer::Oit, _) => {
                targets[0] = Some(oit_target(
                    oit::ACCUM_FORMAT,
                    wgpu::BlendFactor::One,
                    wgpu::BlendFactor::One,
                ));
                targets[1] = Some(oit_target(
                    oit::REVEAL_FORMAT,
                    wgpu::BlendFactor::Zero,
                    wgpu::BlendFactor::OneMinusSrc,
                ));
                2
            }
            PassPipeline::SurfaceReplay(_, _, output, _) => output.target_count(),
            _ => mrt.count(),
        };
        let samples = match kind {
            PassPipeline::Mesh(_, _, samples, ..)
            | PassPipeline::Wireframe(_, _, samples)
            | PassPipeline::Sky(_, samples, ..)
            | PassPipeline::Depth(_, samples, _)
            | PassPipeline::Motion(_, samples, _)
            | PassPipeline::SurfaceReplay(_, samples, ..)
            | PassPipeline::Outline(_, samples, _)
            | PassPipeline::MToonOutline(_, _, samples, ..) => samples,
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
                    ..depth_state(DEPTH_FORMAT, write, compare)
                }),
                samples: samples.count(),
                colors: if has_color {
                    &targets[..target_count]
                } else {
                    &[]
                },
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
    ) -> Result<&ReplayShader, WgpuRenderError> {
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
                    SurfaceReplay::Normals => crate::shader::builtin::normal_material(),
                };
                Some(
                    self.surface[usize::from(output == SurfaceReplay::Normals)].get_or_insert_with(
                        || ReplayShader::append(device, source, "nara_surface_", extension),
                    ),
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
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_material_replay"),
            source: wgpu::ShaderSource::Wgsl(source),
        });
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
