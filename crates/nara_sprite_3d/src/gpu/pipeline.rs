use super::*;
use nara_render_core::gpu::{RasterPipeline, bind_group, depth_state, texture_binding};
use wgpu::{
    BindGroupLayoutEntry as Entry, BindingType as Binding, ShaderStages as Stages,
    TextureFormat as Format,
};

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub(super) struct PipelineSpec {
    pub kind: Pass,
    pub attachment: Format,
    pub samples: u32,
    pub mirrored: bool,
    pub has_depth_map: bool,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub(super) enum Pass {
    Color,
    Depth,
    Shadow,
    Normals,
    Velocity,
    Reactive,
    BloomMask,
    OccludedSilhouette,
    ReactiveSilhouette,
}
impl From<FeatureSurfaceOutputs> for Pass {
    fn from(output: FeatureSurfaceOutputs) -> Self {
        match output {
            FeatureSurfaceOutputs::Normals => Self::Normals,
            FeatureSurfaceOutputs::Velocity => Self::Velocity,
            FeatureSurfaceOutputs::ReactiveMask => Self::Reactive,
            FeatureSurfaceOutputs::BloomMask => Self::BloomMask,
        }
    }
}
impl Pass {
    fn entry(self) -> &'static str {
        match self {
            Self::Color => "fs_main",
            Self::Depth => "fs_depth",
            Self::Shadow => "fs_shadow",
            Self::Normals => "fs_normals",
            Self::Velocity => "fs_velocity",
            Self::Reactive => "fs_reactive",
            Self::BloomMask => "fs_bloom_mask",
            Self::ReactiveSilhouette => "fs_silhouette_reactive",
            Self::OccludedSilhouette => "fs_occluded_silhouette",
        }
    }
    fn vertex(self) -> &'static str {
        if matches!(self, Self::OccludedSilhouette | Self::ReactiveSilhouette) {
            "vs_silhouette"
        } else {
            "vs_main"
        }
    }
    fn format(self, attachment: Format) -> Option<Format> {
        match self {
            Self::Depth | Self::Shadow => None,
            _ => Some(attachment),
        }
    }
    fn uses_scene_lighting(self) -> bool {
        self == Self::Color
    }
}
fn entry(binding: u32, ty: Binding) -> Entry {
    Entry {
        binding,
        visibility: Stages::FRAGMENT,
        ty,
        count: None,
    }
}
fn texture(binding: u32, filterable: bool) -> Entry {
    entry(
        binding,
        Binding::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
    )
}
fn layouts() -> [Vec<Entry>; 3] {
    let buffer = |binding, ty, size| Entry {
        visibility: Stages::VERTEX_FRAGMENT,
        ..entry(
            binding,
            Binding::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size),
            },
        )
    };
    [
        vec![
            buffer(
                0,
                wgpu::BufferBindingType::Uniform,
                size_of::<Uniform>() as u64,
            ),
            buffer(
                1,
                wgpu::BufferBindingType::Storage { read_only: true },
                size_of::<SpriteInstanceGpu>() as u64,
            ),
        ],
        vec![
            texture(0, true),
            texture(1, true),
            entry(2, Binding::Sampler(wgpu::SamplerBindingType::Filtering)),
            texture(3, false),
        ],
        vec![texture(0, true)],
    ]
}

pub(super) fn non_color_pipeline_requirements() -> nara_render_core::gpu::PipelineRequirements {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    let entries = layouts();
    PipelineRequirements::from_bind_group_layouts(&[&entries[0], &entries[1]])
}

pub(super) fn color_pipeline_requirements() -> nara_render_core::gpu::PipelineRequirements {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    let entries = layouts();
    let scene_lighting = nara_render_3d::scene_lighting_layout_entries();
    PipelineRequirements::from_bind_group_layouts(&[
        &entries[0],
        &entries[1],
        &entries[2],
        &scene_lighting,
    ])
}

pub(super) struct Pipelines {
    pub layouts: [wgpu::BindGroupLayout; 3],
    non_color_layout: wgpu::PipelineLayout,
    color_layout: Option<wgpu::PipelineLayout>,
    shader: wgpu::ShaderModule,
    sample_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    depth_map_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    depth_map_sample_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    variants: HashMap<(Pass, Option<Format>, u32, bool, bool), wgpu::RenderPipeline>,
    pub linear: wgpu::Sampler,
    pub cloud_groups: nara_render_core::gpu::ResidencyBindGroupCache<wgpu::TextureView>,
}
impl Pipelines {
    pub fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = gpu.device();
        let layouts = layouts().map(|entries| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(LABEL),
                entries: &entries,
            })
        });
        let non_color_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[Some(&layouts[0]), Some(&layouts[1])],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SPRITE_3D().into()),
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some(LABEL),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            layouts,
            non_color_layout,
            color_layout: None,
            shader,
            sample_shader: Default::default(),
            depth_map_shader: Default::default(),
            depth_map_sample_shader: Default::default(),
            variants: HashMap::new(),
            linear,
            cloud_groups: Default::default(),
        }
    }
    pub fn pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        spec: PipelineSpec,
        scene_lighting_layout: Option<&wgpu::BindGroupLayout>,
    ) -> wgpu::RenderPipeline {
        let PipelineSpec {
            kind,
            attachment,
            samples,
            mirrored,
            has_depth_map,
        } = spec;
        let format = kind.format(attachment);
        let module = match (has_depth_map, samples > 1) {
            (false, false) => &self.shader,
            (false, true) => self.sample_shader.get_or_init(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(LABEL),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader::builtin::SPRITE_3D_MSAA().into(),
                    ),
                })
            }),
            (true, false) => self.depth_map_shader.get_or_init(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("nara_sprite_3d.depth_map"),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader::builtin::SPRITE_3D_DEPTH_MAP().into(),
                    ),
                })
            }),
            (true, true) => self.depth_map_sample_shader.get_or_init(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("nara_sprite_3d.depth_map.msaa"),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader::builtin::SPRITE_3D_DEPTH_MAP_MSAA().into(),
                    ),
                })
            }),
        };
        let layout = if kind.uses_scene_lighting() {
            let scene_lighting = scene_lighting_layout
                .expect("Pass::Color requires the stock PBR scene lighting layout");
            self.color_layout.get_or_insert_with(|| {
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("nara_sprite_3d.color"),
                    bind_group_layouts: &[
                        Some(&self.layouts[0]),
                        Some(&self.layouts[1]),
                        Some(&self.layouts[2]),
                        Some(scene_lighting),
                    ],
                    immediate_size: 0,
                })
            })
        } else {
            &self.non_color_layout
        };
        self.variants
            .entry((kind, format, samples, mirrored, has_depth_map))
            .or_insert_with(|| {
                let max = wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Max,
                };
                let target = format.map(|format| wgpu::ColorTargetState {
                    format,
                    blend: match kind {
                        Pass::Reactive | Pass::ReactiveSilhouette => Some(wgpu::BlendState {
                            color: max,
                            alpha: max,
                        }),
                        Pass::OccludedSilhouette => Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::SrcAlpha,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: wgpu::BlendOperation::Add,
                            },
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::Zero,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }),
                        _ => None,
                    },
                    write_mask: if kind == Pass::BloomMask {
                        wgpu::ColorWrites::RED
                    } else {
                        wgpu::ColorWrites::ALL
                    },
                });
                let count = usize::from(target.is_some());
                let targets = [target];
                let depth = depth_state(
                    Format::Depth32Float,
                    matches!(kind, Pass::Depth | Pass::Shadow | Pass::Color),
                    if kind == Pass::BloomMask {
                        wgpu::CompareFunction::Equal
                    } else if matches!(kind, Pass::OccludedSilhouette | Pass::ReactiveSilhouette) {
                        wgpu::CompareFunction::Less
                    } else {
                        wgpu::CompareFunction::GreaterEqual
                    },
                );
                RasterPipeline {
                    layout: Some(layout),
                    vertex: (module, kind.vertex()),
                    primitive: wgpu::PrimitiveState {
                        front_face: if mirrored {
                            wgpu::FrontFace::Cw
                        } else {
                            wgpu::FrontFace::Ccw
                        },
                        ..Default::default()
                    },
                    depth: Some(depth),
                    samples,
                    cache,
                    ..RasterPipeline::fullscreen(LABEL, module, kind.entry(), &targets[..count])
                }
                .create(device)
            })
            .clone()
    }
    pub fn clouds(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &ViewBlackboard<'_, '_>,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let (cloud, cloud_id) = match board.optional_read(CLOUD)? {
            Some((texture, id)) => (texture.clone(), Some(id)),
            None => (gpu.white_image()?, None),
        };
        let residency = [cloud_id.and_then(draw::tracked)];
        Ok(self.cloud_groups.optional(cloud.clone(), residency, || {
            bind_group(
                gpu.device(),
                "sprite clouds",
                &self.layouts[2],
                &[texture_binding(0, &cloud)],
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_color_attachments_specialize_the_format() {
        for format in [
            Format::Rgba8Unorm,
            Format::Rgba16Float,
            Format::Rg16Float,
            Format::R8Unorm,
        ] {
            for kind in [
                Pass::Color,
                Pass::Normals,
                Pass::Velocity,
                Pass::Reactive,
                Pass::OccludedSilhouette,
            ] {
                assert_eq!(kind.format(format), Some(format));
            }
            assert_eq!(Pass::Depth.format(format), None);
            assert_eq!(Pass::Shadow.format(format), None);
        }
    }

    fn check_variant(kind: Pass, has_depth_map: bool) {
        let entries = layouts();
        let scene_lighting = nara_render_3d::scene_lighting_layout_entries();
        let groups_vec: Vec<&[Entry]> = if kind.uses_scene_lighting() {
            vec![&entries[0], &entries[1], &entries[2], &scene_lighting]
        } else {
            vec![&entries[0], &entries[1]]
        };
        let groups = groups_vec.as_slice();
        let label = if has_depth_map {
            format!("{}_depth_map", kind.entry())
        } else {
            kind.entry().to_owned()
        };
        nara_render_3d::assert_webgpu_core_layout(&label, groups);
        let source = if has_depth_map {
            crate::shader::builtin::SPRITE_3D_DEPTH_MAP()
        } else {
            crate::shader::builtin::SPRITE_3D()
        };
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::default(),
        )
        .validate(&module)
        .unwrap();
        for (name, stage) in [
            (kind.vertex(), Stages::VERTEX),
            (kind.entry(), Stages::FRAGMENT),
        ] {
            let index = module
                .entry_points
                .iter()
                .position(|entry| entry.name == name)
                .unwrap();
            let ep = &module.entry_points[index];
            if stage == Stages::FRAGMENT {
                let writes_frag_depth = entry_writes_frag_depth(&module, ep);
                assert_eq!(
                    writes_frag_depth, has_depth_map,
                    "{label}: unexpected frag_depth presence (Early-Z contract)"
                );
            }
            let used = info.get_entry_point(index);
            for (handle, var) in module.global_variables.iter() {
                if !used[handle].is_empty()
                    && let Some(b) = var.binding.as_ref()
                {
                    let entry = groups[b.group as usize]
                        .iter()
                        .find(|e| e.binding == b.binding)
                        .unwrap_or_else(|| panic!("missing layout entry in {name} at {b:?}"));
                    assert_eq!(entry.binding, b.binding);
                    assert!(entry.visibility.contains(stage));
                    match (&module.types[var.ty].inner, entry.ty) {
                        (
                            naga::TypeInner::Image {
                                class: naga::ImageClass::Storage { format, access },
                                ..
                            },
                            Binding::StorageTexture {
                                format: Format::R32Float,
                                access: wgpu::StorageTextureAccess::ReadOnly,
                                ..
                            },
                        ) => {
                            assert_eq!(*format, naga::StorageFormat::R32Float);
                            assert_eq!(*access, naga::StorageAccess::LOAD);
                        }
                        (
                            naga::TypeInner::Image {
                                class: naga::ImageClass::Sampled { .. },
                                ..
                            },
                            Binding::Texture {
                                sample_type: wgpu::TextureSampleType::Float { .. },
                                ..
                            },
                        )
                        | (
                            naga::TypeInner::Image {
                                class: naga::ImageClass::Depth { .. },
                                ..
                            },
                            Binding::Texture {
                                sample_type: wgpu::TextureSampleType::Depth,
                                ..
                            },
                        ) => {}
                        (naga::TypeInner::Sampler { comparison }, Binding::Sampler(ty)) => {
                            assert_eq!(*comparison, ty == wgpu::SamplerBindingType::Comparison)
                        }
                        (
                            naga::TypeInner::Struct { span, .. },
                            Binding::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                min_binding_size,
                                ..
                            },
                        ) => {
                            if b.group == 0 && b.binding == 0 {
                                assert_eq!(*span as usize, size_of::<Uniform>());
                            } else if let Some(min_size) = min_binding_size {
                                assert_eq!(u64::from(*span), min_size.get());
                            }
                        }
                        (
                            naga::TypeInner::Array {
                                size: naga::ArraySize::Constant(count),
                                stride,
                                ..
                            },
                            Binding::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                min_binding_size: Some(min_size),
                                ..
                            },
                        ) => {
                            assert_eq!(u64::from(count.get()) * u64::from(*stride), min_size.get());
                        }
                        (
                            naga::TypeInner::Array { stride, .. },
                            Binding::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                ..
                            },
                        ) => {
                            if b.group == 0 && b.binding == 1 {
                                assert_eq!(*stride as usize, size_of::<SpriteInstanceGpu>());
                            }
                        }
                        _ => panic!("binding type mismatch in {name} at {b:?}"),
                    }
                }
            }
        }
    }
    fn entry_writes_frag_depth(module: &naga::Module, ep: &naga::EntryPoint) -> bool {
        let Some(result) = &ep.function.result else {
            return false;
        };
        if result.binding == Some(naga::Binding::BuiltIn(naga::BuiltIn::FragDepth)) {
            return true;
        }
        if let naga::TypeInner::Struct { members, .. } = &module.types[result.ty].inner {
            return members
                .iter()
                .any(|m| m.binding == Some(naga::Binding::BuiltIn(naga::BuiltIn::FragDepth)));
        }
        false
    }
    fn check(kind: Pass) {
        check_variant(kind, false);
        check_variant(kind, true);
    }
    #[test]
    fn webgpu_core_silhouette() {
        check(Pass::OccludedSilhouette)
    }
    #[test]
    fn webgpu_core_reactive_silhouette() {
        check(Pass::ReactiveSilhouette)
    }
    #[test]
    fn webgpu_core_color() {
        check(Pass::Color)
    }
    #[test]
    fn webgpu_core_depth_prepass() {
        check(Pass::Depth)
    }
    #[test]
    fn webgpu_core_shadow() {
        check(Pass::Shadow)
    }
    #[test]
    fn webgpu_core_normals() {
        check(Pass::Normals)
    }
    #[test]
    fn webgpu_core_velocity() {
        check(Pass::Velocity)
    }
    #[test]
    fn webgpu_core_reactive_mask() {
        check(Pass::Reactive)
    }
    #[test]
    fn webgpu_core_bloom_mask() {
        check(Pass::BloomMask)
    }
}
