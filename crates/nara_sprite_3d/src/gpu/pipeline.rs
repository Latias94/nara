use super::*;
use nara_render_core::gpu::{
    RasterPipeline, bind_group, depth_state, sampler_binding, texture_binding,
};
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
    fn groups(self) -> usize {
        if self == Self::Color { 3 } else { 2 }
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
        vec![
            entry(
                0,
                Binding::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
            ),
            entry(1, Binding::Sampler(wgpu::SamplerBindingType::Comparison)),
            texture(2, false),
            nara_render_3d::contact_shadow_layout(3),
            texture(4, true),
        ],
    ]
}

pub(super) struct Pipelines {
    pub layouts: [wgpu::BindGroupLayout; 3],
    shader: wgpu::ShaderModule,
    sample_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    depth_map_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    depth_map_sample_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    variants: HashMap<(Pass, Option<Format>, u32, bool, bool), wgpu::RenderPipeline>,
    pub linear: wgpu::Sampler,
    compare: wgpu::Sampler,
    empty: wgpu::TextureView,
    screen: ScreenLightingFallbacks,
    pub lighting_groups: nara_render_core::gpu::ResidencyBindGroupCache<[wgpu::TextureView; 4]>,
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
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SPRITE_3D().into()),
        });
        let sampler = |compare| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(LABEL),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                compare,
                ..Default::default()
            })
        };
        let empty = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some(LABEL),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 3,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: Format::Depth32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&Default::default());
        Self {
            layouts,
            shader,
            sample_shader: Default::default(),
            depth_map_shader: Default::default(),
            depth_map_sample_shader: Default::default(),
            variants: HashMap::new(),
            linear: sampler(None),
            compare: sampler(Some(wgpu::CompareFunction::GreaterEqual)),
            empty,
            screen: ScreenLightingFallbacks::for_pass(gpu),
            lighting_groups: Default::default(),
        }
    }
    pub fn pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        spec: PipelineSpec,
    ) -> wgpu::RenderPipeline {
        let PipelineSpec {
            kind,
            attachment,
            samples,
            mirrored,
            has_depth_map,
        } = spec;
        let format = kind.format(attachment);
        let depth_enabled =
            has_depth_map && !matches!(kind, Pass::OccludedSilhouette | Pass::ReactiveSilhouette);
        let module = match (depth_enabled, samples > 1) {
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
        self.variants
            .entry((kind, format, samples, mirrored, depth_enabled))
            .or_insert_with(|| {
                let groups = self.layouts.each_ref().map(Some);
                let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(LABEL),
                    bind_group_layouts: &groups[..kind.groups()],
                    immediate_size: 0,
                });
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
                    layout: Some(&layout),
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
    pub fn lighting(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        board: &ViewBlackboard<'_, '_>,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let (cloud, cloud_id) = match board.optional_read(CLOUD)? {
            Some((texture, id)) => (texture.clone(), Some(id)),
            None => (gpu.white_image()?, None),
        };
        let residency = [
            view.shadow_cascades_residency,
            view.screen_indirect_ao_residency,
            view.contact_shadows_residency,
            cloud_id,
        ]
        .map(|id| id.and_then(draw::tracked));
        let textures = [
            view.shadow_cascades.map_or(&self.empty, |c| c.shadow_map),
            view.screen_indirect_ao.unwrap_or(&self.screen.indirect),
            view.contact_shadows.unwrap_or(&self.screen.contact_shadows),
            &cloud,
        ];
        Ok(self
            .lighting_groups
            .optional(textures.map(Clone::clone), residency, || {
                bind_group(
                    gpu.device(),
                    "sprite lighting",
                    &self.layouts[2],
                    &[
                        texture_binding(0, textures[0]),
                        sampler_binding(1, &self.compare),
                        texture_binding(2, textures[1]),
                        texture_binding(3, textures[2]),
                        texture_binding(4, textures[3]),
                    ],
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
        let groups = entries.each_ref().map(Vec::as_slice);
        let groups = &groups[..kind.groups()];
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
                let expect_frag_depth = has_depth_map
                    && !matches!(kind, Pass::OccludedSilhouette | Pass::ReactiveSilhouette);
                assert_eq!(
                    writes_frag_depth, expect_frag_depth,
                    "{label}: unexpected frag_depth presence (Early-Z contract)"
                );
            }
            let used = info.get_entry_point(index);
            for (handle, var) in module.global_variables.iter() {
                if !used[handle].is_empty()
                    && let Some(b) = var.binding.as_ref()
                {
                    let entry = &groups[b.group as usize][b.binding as usize];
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
                                ..
                            },
                        ) => assert_eq!(*span as usize, size_of::<Uniform>()),
                        (
                            naga::TypeInner::Array { stride, .. },
                            Binding::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                ..
                            },
                        ) => assert_eq!(*stride as usize, size_of::<SpriteInstanceGpu>()),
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
