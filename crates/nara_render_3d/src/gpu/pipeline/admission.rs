use super::*;
use crate::gpu::GpuResult;
use crate::gpu::binding_budget::{self as budget, formats, raster, storage};
use nara_render_core::gpu::{GpuContext, PipelineRequirementViolation, PipelineRequirements};
use nara_render_core::gpu::{LayoutEntries as L, PipelineRequirementsExt, mesh_asset::Vertex};
use wgpu::TextureFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineSkip3d {
    Layout(PipelineRequirementViolation),
    Attachment(TextureFormat),
    Msaa(TextureFormat),
    Bindless,
    Storage(TextureFormat, wgpu::StorageTextureAccess),
    Indirect,
    Quality,
    Budget,
}

impl PassPipeline {
    pub(super) fn requirements(
        self,
        material: &MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
        caps: impl Fn(TextureFormat) -> wgpu::TextureFormatFeatures,
    ) -> Result<PipelineRequirements, PipelineSkip3d> {
        let (_, targets, count) = self.targets();
        let colors = targets.map(|t| t.map_or(DEPTH_FORMAT, |t| t.format));
        let colors = &colors[..count];
        if let Self::Sky(_, _, atmosphere, _) = self {
            return Ok(if atmosphere {
                raster(colors, &[&atmosphere_entries()])
            } else {
                raster(colors, &[&sky_entries()])
            });
        }
        let resources = shader
            .map(CompiledMaterial3d::view_resources)
            .unwrap_or_default();
        let view = self
            .view_key(material.tier, resources, material.transmission)
            .entries();
        let geometry = geometry_entries();
        let stock = if !self.uses_material_group() {
            vec![]
        } else if material.bindless {
            // Descriptor array lengths are checked separately by MaterialSubmissionCaps.
            bindless_entries(1, 1).to_vec()
        } else {
            stock_material_entries(material.tier)
        };
        let mut custom = if material.transmission {
            TRANSMISSION_ENTRIES.to_vec()
        } else {
            vec![]
        };
        if let Some(shader) = shader {
            custom = custom_entries(shader.resource_layout());
            if let Some(binding) = groups::previous_parameters(self, shader) {
                custom.push(L(wgpu::ShaderStages::VERTEX).at(binding, L::uniform::<u32>(false)));
            }
        }
        let groups = [view.as_slice(), &geometry, &stock, &custom];
        let groups = &groups[..if !custom.is_empty() {
            4
        } else if !stock.is_empty() {
            3
        } else {
            2
        }];
        for entries in groups {
            storage(entries, &caps)?;
        }
        let (slots, occupied) = self.vertex_layouts();
        let layouts = slots.map(|slot| {
            slot.unwrap_or(wgpu::VertexBufferLayout {
                array_stride: 0,
                attributes: &[],
                ..Vertex::LAYOUT
            })
        });
        Ok(raster(colors, groups).with_vertex_layouts(&layouts[..occupied]))
    }
}

pub(in crate::gpu) fn attachment(
    gpu: &GpuContext,
    format: TextureFormat,
    samples: MsaaSamples,
    blend: bool,
) -> Result<(), PipelineSkip3d> {
    let features = gpu.device().features();
    let caps = formats(gpu, format);
    if !features.contains(format.required_features())
        || !caps
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        || blend
            && !caps
                .flags
                .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE)
    {
        return Err(PipelineSkip3d::Attachment(format));
    }
    if samples == MsaaSamples::X4 && !gpu.supports_msaa_4x(&[format]) {
        return Err(PipelineSkip3d::Msaa(format));
    }
    Ok(())
}

impl Pipelines {
    pub(in crate::gpu) fn admit_auxiliary(&mut self, key: Auxiliary) -> Option<&'static str> {
        let (name, result) = key.check(&self.gpu, &self.limits);
        if let Err(reason) = result {
            self.stats.skipped.insert(name, reason);
            return None;
        }
        Some(name)
    }
    pub(super) fn check(
        &self,
        pass: PassPipeline,
        key: &MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
    ) -> Result<(), PipelineSkip3d> {
        if key.bindless && self.material_lean_bindless_layout.is_none() {
            return Err(PipelineSkip3d::Bindless);
        }
        pass.requirements(key, shader, |f| formats(&self.gpu, f))?
            .check(&self.limits)
            .map_err(PipelineSkip3d::Layout)?;
        let (samples, targets, _) = pass.targets();
        for target in targets.into_iter().flatten() {
            if target.format.is_depth_stencil_format() {
                return Err(PipelineSkip3d::Attachment(target.format));
            }
            attachment(&self.gpu, target.format, samples, target.blend.is_some())?;
        }
        attachment(&self.gpu, DEPTH_FORMAT, samples, false)
    }

    pub(super) fn admit(
        &mut self,
        pass: PassPipeline,
        key: &MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
    ) -> GpuResult {
        self.check(pass, key, shader).map_err(|cause| {
            let name = self.telemetry.name(pass, key.digest());
            self.stats.skipped.insert(name, cause);
            WgpuRenderError::Device(format!("3D {name} ({:?}): {cause:?}", key.tier))
        })
    }
}

pub(super) fn bindless_entries(textures: u32, samplers: u32) -> [wgpu::BindGroupLayoutEntry; 3] {
    use nara_render_core::gpu::{BindlessLeanSlots, bindless_material_group_layout_entries};
    bindless_material_group_layout_entries(
        textures,
        samplers,
        size_of::<BindlessLeanSlots>() as u64,
    )
}
pub(in crate::gpu) fn bindless_requirements() -> PipelineRequirements {
    PipelineRequirements::from_bind_group_layouts(&[
        &scene_lighting_layout_entries(),
        &geometry_entries(),
        &bindless_entries(1, 1),
    ])
    .with_vertex_layouts(&[Vertex::LAYOUT])
}

pub(in crate::gpu) fn motion_requirements() -> PipelineRequirements {
    raster(
        &[crate::gpu::motion::FORMAT],
        &[
            &geometry_entries(),
            &PbrViewLayoutKey::new(PbrViewPass::Motion, false, false).entries(),
        ],
    )
    .with_vertex_layouts(&[Vertex::LAYOUT])
}

impl OpaqueMrt {
    fn colors(self, format: TextureFormat) -> PipelineRequirements {
        let targets = self
            .background_targets(format)
            .map(|t| t.map_or(format, |t| t.format));
        raster(&targets[..self.count()], &[])
    }

    /// Motion capability is resolved during extraction. Split excess attachments into replays.
    pub(in crate::gpu) fn admitted(
        self,
        format: TextureFormat,
        limits: &nara_render_core::gpu::DeviceCapabilityLimits,
        mut skip: impl FnMut(PipelineSkip3d),
    ) -> Self {
        if let Err(error) = self.colors(format).check(limits) {
            skip(PipelineSkip3d::Layout(error));
            let velocity = Self {
                normal: false,
                ..self
            };
            if velocity.colors(format).check(limits).is_ok() {
                return velocity;
            }
            return Self::COLOR;
        }
        self
    }
}

use crate::gpu::{gpu_driven, gtao, motion, pso_delivery::Auxiliary};
use wgpu::{BindGroupLayoutEntry as Entry, TextureViewDimension::D2};

// The same description drives layout creation and admission. Core owns the MSAA builders.
struct Fullscreen {
    name: &'static str,
    fragment: &'static str,
    entries: Vec<Entry>,
    colors: Vec<TextureFormat>,
    samples: MsaaSamples,
    depth: bool,
}
impl Fullscreen {
    fn requirements(&self) -> PipelineRequirements {
        let groups = [self.entries.as_slice()];
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &self.colors,
            depth: self.depth.then_some(DEPTH_FORMAT),
            samples: self.samples.count(),
            vertex_buffers: 0,
        }
        .requirements(&groups[..usize::from(!self.entries.is_empty())])
    }
}
impl Auxiliary {
    fn raster(self) -> Fullscreen {
        use Auxiliary::*;
        use TextureFormat::{R32Float, Rgba16Float as Hdr};
        use motion::Fullscreen::*;
        let f = L(wgpu::ShaderStages::FRAGMENT);
        let depth = |i, ms| f.at(i, L::depth(D2, ms));
        let sample = |i, ms| {
            f.at(
                i,
                L::sampled(wgpu::TextureSampleType::Float { filterable: false }, D2, ms),
            )
        };
        let uniform = |i| f.at(i, L::uniform::<[f32; 4]>(false));
        let view = f.at(
            motion::VIEW_BINDING,
            L::uniform::<motion::MotionUniform>(false),
        );
        let mut samples = 1;
        let mut z = false;
        let (name, fragment, colors, entries) = match self {
            Motion(mode) => {
                let (entry, format, layout) = match mode {
                    Sky => ("fs_background", motion::FORMAT, vec![view]),
                    Surface => {
                        z = true;
                        ("fs_surface", motion::FORMAT, vec![view, depth(2, false)])
                    }
                    SurfaceMsaa => {
                        z = true;
                        samples = 4;
                        (
                            "fs_surface_msaa",
                            motion::MSAA_FORMAT,
                            vec![view, depth(1, true)],
                        )
                    }
                    Resolve => (
                        "fs_resolve",
                        motion::FORMAT,
                        vec![sample(0, true), depth(1, true)],
                    ),
                };
                ("motion_surface", entry, vec![format], layout)
            }
            SurfaceResolve(output) => {
                let n = output.target_count();
                let mut entries = vec![depth(0, true)];
                entries.extend((1..=n).map(|i| sample(i as u32, true)));
                (
                    "surface_resolve",
                    if n == 1 { "fs_normal" } else { "fs_main" },
                    vec![Hdr; n],
                    entries,
                )
            }
            OitComposite(format, s) => {
                samples = s;
                (
                    "oit_composite",
                    if format == wgpu::TextureFormat::R8Unorm {
                        "fs_reactive"
                    } else {
                        "fs_composite"
                    },
                    vec![format],
                    vec![
                        texture_layout_entry(0),
                        texture_layout_entry(1),
                        sampler_layout_entry(2),
                    ],
                )
            }
            XRayComposite(format, s) => {
                samples = s;
                let msaa = s == 4;
                let base = if msaa { 3 } else { 0 };
                (
                    "xray_composite",
                    if msaa {
                        "fs_composite_msaa"
                    } else {
                        "fs_composite"
                    },
                    vec![format],
                    vec![
                        sample(base, msaa),
                        depth(base + 1, msaa),
                        depth(base + 2, msaa),
                    ],
                )
            }
            SsrDelta => {
                samples = 4;
                ("ssr_delta", "fs_color", vec![Hdr], vec![sample(0, false)])
            }
            Gtao(i) => {
                let entry = ["fs_gtao", "fs_gtao_blur", "fs_opaque_history"][i];
                (
                    "gtao",
                    entry,
                    if i == 2 {
                        vec![Hdr, R32Float, Hdr]
                    } else {
                        vec![Hdr]
                    },
                    gtao::layout_entries(entry),
                )
            }
            Normal => (
                "normal",
                "fs_view_normal",
                vec![Hdr],
                gtao::layout_entries("fs_view_normal"),
            ),
            FeatureSurface(n, v) => {
                let mut entries = vec![depth(1, false), depth(8, false)];
                let mut colors = vec![];
                if n {
                    entries.push(gtao::layout_entries("fs_view_normal")[0]);
                    colors.push(Hdr);
                }
                if v {
                    entries.push(view);
                    colors.push(motion::FORMAT);
                }
                (
                    "feature_surface",
                    if n && v {
                        "fs_both"
                    } else if n {
                        "fs_normal"
                    } else {
                        "fs_velocity"
                    },
                    colors,
                    entries,
                )
            }
            MrtClear(format, mrt) => {
                z = true;
                let colors = mrt
                    .background_targets(format)
                    .into_iter()
                    .flatten()
                    .map(|t| t.format)
                    .collect();
                (
                    "mrt_clear",
                    mrt.background_entry(BackgroundPass::Clear),
                    colors,
                    vec![uniform(17)],
                )
            }
            Color(format, s, clear) => {
                z = clear == Some(true);
                samples = s;
                let (entry, input) = if clear.is_some() {
                    ("fs_clear_color", uniform(2))
                } else {
                    ("fs_color", sample(0, false))
                };
                ("msaa_color", entry, vec![format], vec![input])
            }
            DepthResolve => {
                z = true;
                ("depth_resolve", "fs_depth", vec![], vec![depth(1, true)])
            }
            DepthClear => {
                z = true;
                ("depth_clear", "fs_clear_depth", vec![], vec![])
            }
            OutlineClear => (
                "outline_clear",
                "fs_clear_outline",
                vec![OUTLINE_FORMAT],
                vec![],
            ),
            _ => unreachable!("compute pipeline"),
        };
        Fullscreen {
            name,
            fragment,
            entries,
            colors,
            samples: if samples == 4 {
                MsaaSamples::X4
            } else {
                MsaaSamples::Off
            },
            depth: z,
        }
    }

    pub(in crate::gpu) fn build(
        self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &wgpu::ShaderModule,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        self.build_with_target(device, cache, shader, None)
    }

    pub(in crate::gpu) fn build_with_target(
        self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &wgpu::ShaderModule,
        target: Option<wgpu::ColorTargetState>,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        let spec = self.raster();
        let group = crate::gpu::bindings::layout(device, spec.name, &spec.entries);
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(spec.name),
            bind_group_layouts: &[Some(&group)],
            immediate_size: 0,
        });
        let mut targets: Vec<_> = spec
            .colors
            .into_iter()
            .map(|f| Some(wgpu::ColorTargetState::from(f)))
            .collect();
        if let Some(target) = target {
            debug_assert_eq!(targets[0].as_ref().unwrap().format, target.format);
            targets[0] = Some(target);
        }
        if matches!(self, Self::OitComposite(wgpu::TextureFormat::R8Unorm, _)) {
            let max = wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            };
            targets[0].as_mut().unwrap().blend = Some(wgpu::BlendState {
                color: max,
                alpha: max,
            });
        } else if matches!(self, Self::OitComposite(..)) {
            targets[0].as_mut().unwrap().blend = Some(wgpu::BlendState::ALPHA_BLENDING);
        } else if matches!(self, Self::XRayComposite(..)) {
            targets[0].as_mut().unwrap().blend =
                Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
        }
        if let Self::MrtClear(format, mrt) = self {
            targets = mrt.background_targets(format)[..mrt.count()].to_vec();
        }
        let vertex = match self {
            Self::MrtClear(..) => "vs_sky",
            Self::SurfaceResolve(_) => "vs_main",
            Self::Motion(motion::Fullscreen::SurfaceMsaa) => "vs_fullscreen_msaa",
            _ => "vs_fullscreen",
        };
        let pipeline = RasterPipeline {
            vertex: (shader, vertex),
            layout: Some(&layout),
            cache,
            samples: spec.samples.count(),
            depth: spec
                .depth
                .then(|| depth_state(DEPTH_FORMAT, false, wgpu::CompareFunction::Always)),
            ..RasterPipeline::fullscreen(spec.name, shader, spec.fragment, &targets)
        }
        .create(device);
        (pipeline, group)
    }

    pub(in crate::gpu) fn check(
        self,
        gpu: &GpuContext,
        limits: &nara_render_core::gpu::DeviceCapabilityLimits,
    ) -> (&'static str, Result<(), PipelineSkip3d>) {
        use Auxiliary::*;
        let check = |req: PipelineRequirements| req.check(limits).map_err(PipelineSkip3d::Layout);
        match self {
            Scalar => ("scalar_packer", budget::scalar(gpu)),
            Exposure(i) => {
                let (entries, req) = crate::gpu::auto_exposure::stage(i);
                (
                    "auto_exposure",
                    check(req).and_then(|_| storage(&entries, |f| formats(gpu, f))),
                )
            }
            Driven(i) => (
                "gpu_driven",
                check(gpu_driven::driven(i)).and_then(|_| {
                    if i < 4 {
                        Ok(())
                    } else {
                        gpu_driven::hiz_storage(gpu)
                    }
                }),
            ),
            ShadowCull(stage) => ("shadow_cull", check(stage.requirements())),
            _ => {
                let spec = self.raster();
                let result = check(spec.requirements()).and_then(|_| {
                    if spec.depth {
                        attachment(gpu, DEPTH_FORMAT, spec.samples, false)?;
                    }
                    let blend = matches!(self, OitComposite(..) | XRayComposite(..) | SsrDelta);
                    spec.colors
                        .iter()
                        .try_for_each(|&f| attachment(gpu, f, spec.samples, blend))
                });
                (spec.name, result)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{clusters::GpuClusterCuller, reflectance};
    use PipelineRequirementViolation::*;
    use nara_render_core::gpu::{
        PipelineStage, StageLimit, StageLimitViolation, device_capability_limits,
    };
    const HDR: TextureFormat = TextureFormat::Rgba16Float;
    const BOTH: OpaqueMrt = OpaqueMrt {
        normal: true,
        velocity: true,
    };
    fn mesh() -> MeshPipeline {
        MeshPipeline {
            topology: wgpu::PrimitiveTopology::TriangleList,
            alpha: PsoAlphaMode::Opaque,
            dithered: false,
            double_sided: false,
            reflected: false,
            indirect: false,
            has_aux: false,
            stream: VertexStream::Rest,
        }
    }
    fn requirements(pass: DrawPass, tier: MaterialLayoutTier) -> PipelineRequirements {
        PassPipeline::new(pass, mesh(), false, DrawLayer::Opaque)
            .requirements(&MaterialPipelineKey::stock(tier, false, true), None, |f| {
                f.guaranteed_format_features(wgpu::Features::empty())
            })
            .unwrap()
    }
    #[test]
    fn adr_022_pipeline_matrix() {
        use MaterialLayoutTier::*;
        use MsaaSamples::Off;
        let depth = requirements(DrawPass::Depth(Off, false), LeanPbr);
        let shadow = requirements(DrawPass::Shadow, LeanPbr);
        let unlit = requirements(DrawPass::Scene(HDR, Off, OpaqueMrt::COLOR), UnlitCustom);
        let opaque = requirements(DrawPass::Scene(HDR, Off, OpaqueMrt::COLOR), LeanPbr);
        let motion = requirements(DrawPass::Scene(HDR, Off, BOTH), LeanPbr);
        assert_eq!(
            (
                motion.vertex.storage_buffers,
                motion.fragment.storage_buffers,
                motion.fragment.storage_textures
            ),
            (7, 7, 2)
        );
        for (name, b, t, c) in [
            ("Restricted-2", 2, 1, 2),
            ("Mali-like-3", 3, 2, 3),
            ("Mobile-4", 4, 2, 4),
            ("Native-6", 6, 2, 4),
            ("Native-7", 7, 2, 4),
            ("Portable-Core", 8, 4, 8),
        ] {
            let limits = wgpu::Limits {
                max_storage_buffers_per_shader_stage: b,
                max_storage_textures_per_shader_stage: t,
                max_sampled_textures_per_shader_stage: 16,
                max_color_attachments: c,
                ..Default::default()
            };
            let caps = device_capability_limits(
                &limits,
                wgpu::DownlevelFlags::all(),
                wgpu::Features::empty(),
            );
            let storage = |stage, required| {
                if b >= required {
                    Ok(())
                } else {
                    Err(Stage(
                        stage,
                        StageLimitViolation {
                            limit: StageLimit::StorageBuffers,
                            required,
                            available: b,
                        },
                    ))
                }
            };
            let vertex = |required| storage(PipelineStage::Vertex, required);
            let fragment = |required| storage(PipelineStage::Fragment, required);
            for req in [depth, shadow, unlit] {
                assert_eq!(req.check(&caps), vertex(5), "{name}");
            }
            assert_eq!(opaque.check(&caps), vertex(5).and(fragment(7)), "{name}");
            assert_eq!(
                motion.check(&caps),
                if c < 3 {
                    Err(ColorAttachments {
                        required: 3,
                        available: c,
                    })
                } else {
                    vertex(7)
                },
                "{name}"
            );
            assert_eq!(
                bindless_requirements().check(&caps),
                vertex(5).and(fragment(8)),
                "{name}"
            );
            assert_eq!(
                GpuClusterCuller::requirements()[2].check(&caps),
                storage(PipelineStage::Compute, 3)
            );
            for req in [
                gpu_driven::driven(0),
                gpu_driven::ShadowCullStage::Cull.requirements(),
            ] {
                assert_eq!(req.check(&caps), storage(PipelineStage::Compute, 6));
            }
            assert!(
                Auxiliary::Gtao(0)
                    .raster()
                    .requirements()
                    .check(&caps)
                    .is_ok()
            );
            assert_eq!(reflectance::check_layout(&caps).is_ok(), c >= 3);
        }
    }
    #[test]
    fn auxiliary_and_mrt_fallbacks_are_independent() {
        let mut caps = device_capability_limits(
            &wgpu::Limits::default(),
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        );
        caps.vertex_storage = false;
        let depth = requirements(
            DrawPass::Depth(MsaaSamples::Off, false),
            MaterialLayoutTier::LeanPbr,
        );
        assert_eq!(depth.check(&caps), Err(VertexStorage));
        caps.vertex_storage = true;
        caps.fragment_storage = false;
        assert_eq!(depth.check(&caps), Err(FragmentStorage));
        caps.fragment_storage = true;
        caps.compute = false;
        assert_eq!(reflectance::check_layout(&caps), Err(Compute));
        assert_eq!(
            GpuClusterCuller::requirements()[2].check(&caps),
            Err(Compute)
        );
        caps.compute = true;
        caps.per_stage.storage_textures = 0;
        for check in [
            reflectance::check_layout(&caps),
            gpu_driven::driven(6).check(&caps),
        ] {
            assert_eq!(
                check,
                Err(Stage(
                    PipelineStage::Compute,
                    StageLimitViolation {
                        limit: StageLimit::StorageTextures,
                        required: 1,
                        available: 0
                    }
                ))
            );
        }
        assert!(
            requirements(DrawPass::Shadow, MaterialLayoutTier::LeanPbr)
                .check(&caps)
                .is_ok()
        );
        for n in 1..=3 {
            caps.color_attachments = n;
            assert_eq!(BOTH.admitted(HDR, &caps, |_| {}).count() as u32, n);
            assert_eq!(
                Auxiliary::Gtao(2)
                    .raster()
                    .requirements()
                    .check(&caps)
                    .is_ok(),
                n == 3
            );
            assert!(
                Auxiliary::Gtao(1)
                    .raster()
                    .requirements()
                    .check(&caps)
                    .is_ok()
            );
        }
        caps.color_bytes_per_sample = 8;
        assert_eq!(BOTH.admitted(HDR, &caps, |_| {}), OpaqueMrt::COLOR);
    }

    fn caps() -> nara_render_core::gpu::DeviceCapabilityLimits {
        device_capability_limits(
            &Default::default(),
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        )
    }
    #[test]
    fn vertex_limits_include_sparse_history_and_auxiliary_slots() {
        let mut limits = caps();
        let req = |stream, has_aux| {
            PassPipeline::Motion(
                MeshPipeline {
                    stream,
                    has_aux,
                    ..mesh()
                },
                MsaaSamples::Off,
                false,
            )
            .requirements(
                &MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false),
                None,
                |f| f.guaranteed_format_features(wgpu::Features::empty()),
            )
            .unwrap()
        };
        let rest = req(VertexStream::Rest, false);
        assert_eq!(req(VertexStream::Rest, true).vertex_buffers, 3);
        limits.vertex_attributes = 7;
        assert_eq!(
            rest.check(&limits),
            Err(VertexAttributes {
                required: 8,
                available: 7
            })
        );
        limits.vertex_attributes = 14;
        for stream in [VertexStream::Deformed, VertexStream::History] {
            let motion = req(stream, false);
            assert_eq!(
                motion.vertex_buffers,
                if stream == VertexStream::History {
                    4
                } else {
                    2
                }
            );
            assert_eq!(
                motion.check(&limits),
                Err(VertexLocation {
                    location: 14,
                    exclusive_limit: 14
                })
            );
        }
        limits.vertex_stride = 32;
        assert_eq!(
            rest.check(&limits),
            Err(VertexStride {
                required: Vertex::LAYOUT.array_stride,
                available: 32
            })
        );
    }
    #[test]
    fn storage_requires_both_usage_and_access() {
        let entries = [crate::gpu::fog::froxel_lut_layout(21)];
        let mut features = HDR.guaranteed_format_features(wgpu::Features::empty());
        let error = Err(PipelineSkip3d::Storage(
            HDR,
            wgpu::StorageTextureAccess::ReadOnly,
        ));
        assert!(storage(&entries, |_| features).is_ok());
        features
            .flags
            .remove(wgpu::TextureFormatFeatureFlags::STORAGE_READ_ONLY);
        assert_eq!(storage(&entries, |_| features), error);
        features
            .flags
            .insert(wgpu::TextureFormatFeatureFlags::STORAGE_READ_ONLY);
        features
            .allowed_usages
            .remove(wgpu::TextureUsages::STORAGE_BINDING);
        assert_eq!(storage(&entries, |_| features), error);
    }
    #[test]
    fn motion_resolve_reads_two_textures_and_writes_one_single_sample_target() {
        let mut limits = caps();
        limits.per_stage.sampled_textures = 1;
        let resolve = Auxiliary::Motion(motion::Fullscreen::Resolve).raster();
        assert_eq!(resolve.samples, MsaaSamples::Off);
        assert_eq!(resolve.colors, [motion::FORMAT]);
        assert!(matches!(
            resolve.requirements().check(&limits),
            Err(Stage(
                PipelineStage::Fragment,
                StageLimitViolation {
                    required: 2,
                    available: 1,
                    ..
                }
            ))
        ));
        assert!(
            Auxiliary::Motion(motion::Fullscreen::Surface)
                .raster()
                .requirements()
                .check(&limits)
                .is_ok()
        );
    }
}
