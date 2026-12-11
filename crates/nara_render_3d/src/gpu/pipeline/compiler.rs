use std::borrow::Cow;

use nara_render_core::shader::builtin::PBR;

use super::{
    Alpha, DEPTH_FORMAT, DrawLayer, MaterialLayoutTier, MsaaSamples, OUTLINE_FORMAT, PassPipeline,
    Pipelines, RasterPipeline, depth_state,
};
use crate::gpu::{
    mesh::Vertex,
    motion,
    reflectance::{self, SurfaceReplay},
};

impl Pipelines {
    pub(super) fn pipeline_compiler(
        &self,
        tier: MaterialLayoutTier,
        motion: bool,
    ) -> PipelineCompiler {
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

pub(super) struct PipelineCompiler {
    pub(super) device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pub(super) view: wgpu::BindGroupLayout,
    material: wgpu::BindGroupLayout,
    depth: wgpu::BindGroupLayout,
    motion: Option<wgpu::BindGroupLayout>,
    geometry: wgpu::BindGroupLayout,
    shadow: wgpu::BindGroupLayout,
    sky: wgpu::BindGroupLayout,
    atmosphere: wgpu::BindGroupLayout,
}

impl PipelineCompiler {
    pub(super) fn create(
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
            PassPipeline::SurfaceReplay(key, _, output) => (
                &self.view,
                true,
                "vs_mesh",
                Some(match (output, key.alpha == Alpha::Mask, key.dithered) {
                    (SurfaceReplay::Reflectance, false, false) => "fs_opaque",
                    (SurfaceReplay::Reflectance, true, false) => "fs_mask",
                    (SurfaceReplay::Reflectance, false, true) => "fs_opaque_lod",
                    (SurfaceReplay::Reflectance, true, true) => "fs_mask_lod",
                    (SurfaceReplay::Normals, false, false) => "fs_normal_opaque",
                    (SurfaceReplay::Normals, true, false) => "fs_normal_mask",
                    (SurfaceReplay::Normals, false, true) => "fs_normal_opaque_lod",
                    (SurfaceReplay::Normals, true, true) => "fs_normal_mask_lod",
                }),
                key.primitive(),
                false,
                wgpu::CompareFunction::Equal,
                Some(color_target(reflectance::FORMAT, false)),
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
        let target_count = match kind {
            PassPipeline::SurfaceReplay(_, _, output) => output.target_count(),
            _ => 1,
        };
        let samples = match kind {
            PassPipeline::Mesh(_, _, samples, _)
            | PassPipeline::Wireframe(_, _, samples)
            | PassPipeline::Sky(_, samples, _)
            | PassPipeline::Depth(_, samples, _)
            | PassPipeline::Motion(_, samples, _)
            | PassPipeline::SurfaceReplay(_, samples, _)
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
        .create(device)
    }
}

pub(super) struct ReplayShader {
    pub(super) module: wgpu::ShaderModule,
    prefix: String,
}

#[derive(Default)]
pub(super) struct ReplayShaders {
    motion: [Option<ReplayShader>; 2],
    reflectance: Option<ReplayShader>,
    transparent: Option<ReplayShader>,
}

impl ReplayShaders {
    pub(super) fn for_pass(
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
            PassPipeline::SurfaceReplay(..) => Some(self.reflectance.get_or_insert_with(|| {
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

    pub(super) fn reflectance(tier: MaterialLayoutTier, material: &str) -> (String, String) {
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

fn color_target(format: wgpu::TextureFormat, blend: bool) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format,
        blend: blend.then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    }
}
