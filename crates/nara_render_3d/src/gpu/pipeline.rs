use std::{borrow::Cow, mem::size_of};

use nara_asset::model::MeshTopology;
use nara_render_core::gpu::{
    RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
    validate_custom_pipeline,
};
use nara_render_core::shader::builtin::PBR;

use crate::{Material3d, MsaaSamples, material::MATERIAL_UNIFORM_BINDING};

use super::{
    ibl::VIEW_LAYOUT_ENTRIES,
    instances::DrawData,
    lighting::LightData,
    local_shadows::TileData,
    material::{Alpha, SurfaceData, TEXTURE_SLOTS},
    mesh::Vertex,
    reflections::ReflectionData,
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
}

impl MeshPipeline {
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PipelineKind {
    Mesh(
        MeshPipeline,
        wgpu::TextureFormat,
        MsaaSamples,
        Option<[u8; 32]>,
    ),
    Wireframe(MeshPipeline, wgpu::TextureFormat, MsaaSamples),
    Sky(wgpu::TextureFormat, MsaaSamples),
    Depth(MeshPipeline, MsaaSamples, bool),
    Outline(MeshPipeline, MsaaSamples, bool),
    Shadow(MeshPipeline),
}

pub(super) struct Pipelines {
    shader: wgpu::ShaderModule,
    mesh_pipeline_layout: wgpu::PipelineLayout,
    parameterized_mesh_layout: wgpu::PipelineLayout,
    sky_pipeline_layout: wgpu::PipelineLayout,
    depth_pipeline_layout: wgpu::PipelineLayout,
    masked_depth_pipeline_layout: wgpu::PipelineLayout,
    shadow_pipeline_layout: wgpu::PipelineLayout,
    masked_shadow_pipeline_layout: wgpu::PipelineLayout,
    pub(super) view_layout: wgpu::BindGroupLayout,
    pub(super) sky_view_layout: wgpu::BindGroupLayout,
    pub(super) depth_view_layout: wgpu::BindGroupLayout,
    pub(super) geometry_layout: wgpu::BindGroupLayout,
    pub(super) material_layout: wgpu::BindGroupLayout,
    pub(super) parameter_layout: wgpu::BindGroupLayout,
    pub(super) shadow_camera_layout: wgpu::BindGroupLayout,
    pub(super) shadow_sampler: wgpu::Sampler,
    entries: RenderPipelineCache<PipelineKind>,
    depth_entries: RenderPipelineCache<PipelineKind>,
}

impl Pipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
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
                storage_entry::<ReflectionData>(16, FRAGMENT),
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
                storage_entry::<ReflectionData>(16, FRAGMENT),
            ],
        );
        let depth_view_layout = layout(
            "nara_3d_depth_view",
            &[buffer_entry::<ViewData>(
                0,
                VERTEX,
                wgpu::BufferBindingType::Uniform,
            )],
        );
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
        let material_layout = layout("nara_3d_material", &material_entries);
        let parameter_layout = layout(
            "nara_3d_material_parameters",
            &[wgpu::BindGroupLayoutEntry {
                binding: MATERIAL_UNIFORM_BINDING,
                visibility: FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        );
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
        let mesh_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_mesh"),
            bind_group_layouts: &[
                Some(&view_layout),
                Some(&geometry_layout),
                Some(&material_layout),
            ],
            immediate_size: 0,
        });
        let parameterized_mesh_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_3d_mesh_with_parameters"),
                bind_group_layouts: &[
                    Some(&view_layout),
                    Some(&geometry_layout),
                    Some(&material_layout),
                    Some(&parameter_layout),
                ],
                immediate_size: 0,
            });
        let sky_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_sky"),
            bind_group_layouts: &[Some(&sky_view_layout)],
            immediate_size: 0,
        });
        let depth_only_layout = |label, camera, masked| {
            let layouts = [Some(camera), Some(&geometry_layout), Some(&material_layout)];
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &layouts[..2 + usize::from(masked)],
                immediate_size: 0,
            })
        };
        let depth_pipeline_layout = depth_only_layout("nara_3d_depth", &depth_view_layout, false);
        let masked_depth_pipeline_layout =
            depth_only_layout("nara_3d_depth_mask", &depth_view_layout, true);
        let shadow_pipeline_layout =
            depth_only_layout("nara_3d_shadow", &shadow_camera_layout, false);
        let masked_shadow_pipeline_layout =
            depth_only_layout("nara_3d_shadow_mask", &shadow_camera_layout, true);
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
            shader,
            mesh_pipeline_layout,
            parameterized_mesh_layout,
            sky_pipeline_layout,
            depth_pipeline_layout,
            masked_depth_pipeline_layout,
            shadow_pipeline_layout,
            masked_shadow_pipeline_layout,
            view_layout,
            sky_view_layout,
            depth_view_layout,
            geometry_layout,
            material_layout,
            parameter_layout,
            shadow_camera_layout,
            shadow_sampler,
            entries: RenderPipelineCache::new(device, 128),
            depth_entries: RenderPipelineCache::new(device, 48),
        }
    }

    pub(super) fn mesh(
        &mut self,
        key: MeshPipeline,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        frame: u64,
        custom: Option<&Material3d>,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(
            PipelineKind::Mesh(key, format, samples, custom.map(Material3d::digest)),
            frame,
            custom,
        )
    }

    pub(super) fn sky(
        &mut self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(PipelineKind::Sky(format, samples), frame, None)
    }

    pub(super) fn wireframe(
        &mut self,
        mesh: MeshPipeline,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let key = MeshPipeline {
            topology: match mesh.topology {
                wgpu::PrimitiveTopology::TriangleList => wgpu::PrimitiveTopology::LineList,
                other => other,
            },
            alpha: Alpha::Opaque,
            dithered: mesh.dithered,
            double_sided: true,
            reflected: false,
        };
        self.get(PipelineKind::Wireframe(key, format, samples), frame, None)
    }

    pub(super) fn shadow(
        &mut self,
        key: MeshPipeline,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(PipelineKind::Shadow(key), frame, None)
    }

    pub(super) fn depth(
        &mut self,
        key: MeshPipeline,
        samples: MsaaSamples,
        biased: bool,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(PipelineKind::Depth(key, samples, biased), frame, None)
    }

    pub(super) fn outline(
        &mut self,
        key: MeshPipeline,
        samples: MsaaSamples,
        occluded: bool,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(PipelineKind::Outline(key, samples, occluded), frame, None)
    }

    fn get(
        &mut self,
        kind: PipelineKind,
        frame: u64,
        custom: Option<&Material3d>,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let entries = if matches!(kind, PipelineKind::Depth(..)) {
            &mut self.depth_entries
        } else {
            &mut self.entries
        };
        let (pipeline, ()) = entries.get_or_try_create(kind, frame, |device| {
            let (layout, vertex, fragment, primitive, write, compare, target) = match kind {
                PipelineKind::Mesh(key, format, _, _) => (
                    if custom.and_then(Material3d::uniform_data).is_some() {
                        &self.parameterized_mesh_layout
                    } else {
                        &self.mesh_pipeline_layout
                    },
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
                    false,
                    if key.alpha == Alpha::Blend {
                        wgpu::CompareFunction::GreaterEqual
                    } else {
                        wgpu::CompareFunction::Equal
                    },
                    Some(color_target(format, key.alpha == Alpha::Blend)),
                ),
                PipelineKind::Wireframe(key, format, _) => (
                    &self.depth_pipeline_layout,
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
                PipelineKind::Sky(format, _) => (
                    &self.sky_pipeline_layout,
                    "vs_sky",
                    Some("fs_sky"),
                    wgpu::PrimitiveState::default(),
                    false,
                    wgpu::CompareFunction::Always,
                    Some(color_target(format, true)),
                ),
                PipelineKind::Depth(key, _, _) => (
                    if key.alpha == Alpha::Mask {
                        &self.masked_depth_pipeline_layout
                    } else {
                        &self.depth_pipeline_layout
                    },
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
                PipelineKind::Outline(key, _, occluded) => (
                    if key.alpha == Alpha::Opaque {
                        &self.depth_pipeline_layout
                    } else {
                        &self.masked_depth_pipeline_layout
                    },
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
                PipelineKind::Shadow(key) => (
                    if key.alpha == Alpha::Mask {
                        &self.masked_shadow_pipeline_layout
                    } else {
                        &self.shadow_pipeline_layout
                    },
                    "vs_shadow",
                    (key.alpha == Alpha::Mask).then_some("fs_shadow_mask"),
                    key.primitive(),
                    true,
                    wgpu::CompareFunction::GreaterEqual,
                    None,
                ),
            };
            let mesh_buffers = [Some(Vertex::LAYOUT)];
            let has_color = target.is_some();
            let targets = [target];
            let samples = match kind {
                PipelineKind::Mesh(_, _, samples, _)
                | PipelineKind::Wireframe(_, _, samples)
                | PipelineKind::Sky(_, samples)
                | PipelineKind::Depth(_, samples, _)
                | PipelineKind::Outline(_, samples, _) => samples,
                PipelineKind::Shadow(_) => MsaaSamples::Off,
            };
            let create = |shader: &wgpu::ShaderModule| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("nara_3d_pbr"),
                    layout: Some(layout),
                    vertex: wgpu::VertexState {
                        module: shader,
                        entry_point: Some(vertex),
                        compilation_options: Default::default(),
                        buffers: if matches!(kind, PipelineKind::Sky(..)) {
                            &[]
                        } else {
                            &mesh_buffers
                        },
                    },
                    primitive,
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: DEPTH_FORMAT,
                        depth_write_enabled: Some(write),
                        depth_compare: Some(compare),
                        stencil: Default::default(),
                        bias: match kind {
                            PipelineKind::Shadow(key)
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
                            PipelineKind::Depth(key, _, true)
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
                    cache: None,
                })
            };
            let pipeline = if let Some(custom) = custom {
                validate_custom_pipeline(device, || {
                    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("nara_custom_material_3d"),
                        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(custom.source())),
                    });
                    create(&shader)
                })?
            } else {
                create(&self.shader)
            };
            Ok((pipeline, ()))
        })?;
        Ok(pipeline)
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
    use crate::gpu::{clusters::ClusterView, fog::ViewFog, reflections::ProbeData};

    #[test]
    fn pbr_permutations_preserve_entry_points_coverage_and_invariant_position() {
        let material = Material3d::from_wgsl(
            "fn material_color(input: MaterialInput) -> vec3f { return input.shaded_color; }",
        )
        .unwrap();
        let mut expected = vec![
            ("vs_mesh", ShaderStage::Vertex),
            ("vs_shadow", ShaderStage::Vertex),
            ("vs_sky", ShaderStage::Vertex),
            ("fs_opaque", ShaderStage::Fragment),
            ("fs_mask", ShaderStage::Fragment),
            ("fs_blend", ShaderStage::Fragment),
            ("fs_shadow_mask", ShaderStage::Fragment),
            ("fs_sky", ShaderStage::Fragment),
            ("fs_opaque_lod", ShaderStage::Fragment),
            ("fs_mask_lod", ShaderStage::Fragment),
            ("fs_blend_lod", ShaderStage::Fragment),
            ("fs_depth_lod", ShaderStage::Fragment),
            ("fs_depth_mask_lod", ShaderStage::Fragment),
            ("fs_wireframe_lod", ShaderStage::Fragment),
            ("fs_outline_lod", ShaderStage::Fragment),
            ("fs_outline_mask_lod", ShaderStage::Fragment),
            ("fs_outline_blend_lod", ShaderStage::Fragment),
        ];
        for (source, stock) in [(material.source(), false), (PBR, true)] {
            if stock {
                expected.extend([
                    ("fs_depth_mask", ShaderStage::Fragment),
                    ("fs_wireframe", ShaderStage::Fragment),
                    ("fs_outline", ShaderStage::Fragment),
                    ("fs_outline_mask", ShaderStage::Fragment),
                    ("fs_outline_blend", ShaderStage::Fragment),
                ]);
            }
            let module = parse_wgsl(source).unwrap();
            let info = validate_wgsl(&module, source).unwrap();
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
                if entry.name == "vs_mesh" {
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
            assert!(sampled <= 14, "{name} uses {sampled} sampled textures");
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
            ("ReflectionData", size_of::<ReflectionData>()),
            ("ReflectionProbeData", size_of::<ProbeData>()),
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
