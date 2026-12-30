use super::*;
use crate::gpu::GpuResult;
use crate::gpu::binding_budget::{add_group, colors};
use nara_render_core::gpu::{GpuContext, PipelineRequirementViolation, PipelineRequirements};
use wgpu::TextureFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineSkip3d {
    Layout(PipelineRequirementViolation),
    Attachment(TextureFormat),
    Msaa(TextureFormat),
    Bindless,
    Workgroup([u32; 3]),
    Indirect,
    Quality,
}

impl PassPipeline {
    pub(super) fn requirements(
        self,
        material: &MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
    ) -> PipelineRequirements {
        let (_, targets, count) = self.targets();
        let formats = targets.map(|t| t.map_or(DEPTH_FORMAT, |t| t.format));
        let mut req = colors(&formats[..count]);
        req.vertex_buffers = self.vertex_count() as u32;
        if let Self::Sky(_, _, atmosphere, _) = self {
            if atmosphere {
                add_group(&mut req, &atmosphere_entries());
            } else {
                add_group(&mut req, &sky_entries());
            }
            return req;
        }
        let resources = shader
            .map(CompiledMaterial3d::view_resources)
            .unwrap_or_default();
        let key = self.view_key(material.tier, resources, material.transmission);
        add_group(&mut req, &key.entries());
        add_group(&mut req, &geometry_entries());
        if self.uses_material_group() {
            if material.bindless {
                // Binding arrays have dedicated device limits checked by MaterialSubmissionCaps.
                req.bind_groups += 1;
                req.fragment.storage_buffers += 1;
            } else {
                add_group(&mut req, &stock_material_entries(material.tier));
            }
        }
        if material.transmission {
            add_group(&mut req, &TRANSMISSION_ENTRIES);
        }
        if let Some(shader) = shader {
            let mut entries = custom_entries(shader.resource_layout());
            if let Some(binding) = groups::previous_parameters(self, shader) {
                entries.push(buffer_entry::<u32>(
                    binding,
                    wgpu::ShaderStages::VERTEX,
                    wgpu::BufferBindingType::Uniform,
                ));
            }
            if !entries.is_empty() {
                req.bind_groups = 3;
                add_group(&mut req, &entries);
            }
        }
        req
    }
}

pub(in crate::gpu) fn attachment(
    gpu: &GpuContext,
    format: TextureFormat,
    samples: MsaaSamples,
    blend: bool,
) -> Result<(), PipelineSkip3d> {
    let features = gpu.device().features();
    let adapter = gpu.adapter();
    let caps = if features.contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::WEBGPU_TEXTURE_FORMAT_SUPPORT)
    {
        adapter.get_texture_format_features(format)
    } else {
        format.guaranteed_format_features(features)
    };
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
    pub(super) fn check(
        &self,
        pass: PassPipeline,
        key: &MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
    ) -> Result<(), PipelineSkip3d> {
        if key.bindless && self.material_lean_bindless_layout.is_none() {
            return Err(PipelineSkip3d::Bindless);
        }
        pass.requirements(key, shader)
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

pub(in crate::gpu) fn bindless_requirements() -> PipelineRequirements {
    let mut req = PipelineRequirements {
        vertex_buffers: 1,
        ..Default::default()
    };
    add_group(&mut req, &scene_lighting_layout_entries());
    add_group(&mut req, &geometry_entries());
    req.fragment.storage_buffers += 1;
    req.bind_groups += 1;
    req
}

pub(in crate::gpu) fn motion_requirements() -> PipelineRequirements {
    let mut req = colors(&[crate::gpu::motion::FORMAT]);
    add_group(&mut req, &geometry_entries());
    add_group(
        &mut req,
        &PbrViewLayoutKey::new(PbrViewPass::Motion, false, false).entries(),
    );
    req
}

impl OpaqueMrt {
    fn colors(self, format: TextureFormat) -> PipelineRequirements {
        let targets = self
            .background_targets(format)
            .map(|t| t.map_or(format, |t| t.format));
        colors(&targets[..self.count()])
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

impl Pipelines {
    pub(in crate::gpu) fn admit_auxiliary(
        &mut self,
        key: crate::gpu::pso_delivery::Auxiliary,
    ) -> Option<&'static str> {
        use crate::gpu::{binding_budget, motion, oit, pso_delivery::Auxiliary::*, reflectance};
        use MsaaSamples::{Off, X4};
        let limits = &self.limits;
        let check = |req: PipelineRequirements| req.check(limits).map_err(PipelineSkip3d::Layout);
        let target = |format, samples| attachment(&self.gpu, format, samples, false);
        let hdr = reflectance::FORMAT;
        let (name, result) = match key {
            Scalar => ("scalar_packer", binding_budget::scalar(&self.gpu)),
            Gtao(i) => ("gtao", check(binding_budget::gtao(i))),
            Exposure(_) => ("auto_exposure", binding_budget::exposure(&self.gpu)),
            Driven(i) => (
                "gpu_driven",
                check(binding_budget::culling()[if i < 4 { 0 } else { 2 }]),
            ),
            ShadowCull(_) => ("shadow_cull", check(binding_budget::culling()[1])),
            SurfaceResolve(output) => (
                "surface_resolve",
                target(hdr, X4).and_then(|_| {
                    if output.target_count() == 1 {
                        check(colors(&[hdr]))
                    } else {
                        reflectance::check(limits).map_err(PipelineSkip3d::Layout)
                    }
                }),
            ),
            SsrDelta => (
                "ssr_delta",
                target(hdr, X4)
                    .and_then(|_| reflectance::check(limits).map_err(PipelineSkip3d::Layout)),
            ),
            Motion(mode) => (
                "motion_surface",
                if matches!(
                    mode,
                    motion::Fullscreen::SurfaceMsaa | motion::Fullscreen::Resolve
                ) {
                    target(motion::MSAA_FORMAT, X4).and_then(|_| target(DEPTH_FORMAT, X4))
                } else {
                    target(motion::FORMAT, Off)
                },
            ),
            DepthResolve => ("depth_resolve", target(DEPTH_FORMAT, X4)),
            Color(f, s, _) => ("msaa_color", target(f, if s == 4 { X4 } else { Off })),
            OitComposite(f, s) => (
                "oit_composite",
                check(colors(&[oit::ACCUM_FORMAT, oit::REVEAL_FORMAT]))
                    .and_then(|_| attachment(&self.gpu, f, if s == 4 { X4 } else { Off }, true)),
            ),
            MrtClear(f, mrt) => (
                "mrt_clear",
                target(f, Off).and_then(|_| check(mrt.colors(f))),
            ),
            FeatureSurface(n, v) => (
                "feature_surface",
                check(colors(
                    &[hdr, motion::FORMAT][usize::from(!n)..1 + usize::from(v)],
                )),
            ),
            Normal => ("normal", target(hdr, Off)),
            DepthClear => ("depth_clear", target(DEPTH_FORMAT, Off)),
            OutlineClear => ("outline_clear", target(OUTLINE_FORMAT, Off)),
        };
        if let Err(reason) = result {
            self.stats.skipped.insert(name, reason);
            return None;
        }
        Some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{binding_budget as budget, reflectance};
    use PipelineRequirementViolation::*;
    use nara_render_core::gpu::{
        PipelineStage, StageLimit, StageLimitViolation, device_capability_limits,
    };
    const HDR: TextureFormat = TextureFormat::Rgba16Float;
    const BOTH: OpaqueMrt = OpaqueMrt {
        normal: true,
        velocity: true,
    };
    fn requirements(pass: DrawPass, tier: MaterialLayoutTier) -> PipelineRequirements {
        let mesh = MeshPipeline {
            topology: wgpu::PrimitiveTopology::TriangleList,
            alpha: PsoAlphaMode::Opaque,
            dithered: false,
            double_sided: false,
            reflected: false,
            indirect: false,
            has_aux: false,
            stream: VertexStream::Rest,
        };
        PassPipeline::new(pass, mesh, false, DrawLayer::Opaque)
            .requirements(&MaterialPipelineKey::stock(tier, false, true), None)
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
                budget::cluster().check(&caps),
                storage(PipelineStage::Compute, 3)
            );
            for req in &budget::culling()[..2] {
                assert_eq!(req.check(&caps), storage(PipelineStage::Compute, 6));
            }
            assert!(budget::gtao(0).check(&caps).is_ok());
            assert_eq!(reflectance::check(&caps).is_ok(), c >= 3);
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
        assert_eq!(reflectance::check(&caps), Err(Compute));
        assert_eq!(budget::cluster().check(&caps), Err(Compute));
        caps.compute = true;
        caps.per_stage.storage_textures = 0;
        for check in [
            reflectance::check(&caps),
            budget::storage_image(2, 1).check(&caps),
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
            assert_eq!(budget::gtao(2).check(&caps).is_ok(), n == 3);
            assert!(budget::gtao(1).check(&caps).is_ok());
        }
        caps.color_bytes_per_sample = 8;
        assert_eq!(BOTH.admitted(HDR, &caps, |_| {}), OpaqueMrt::COLOR);
    }
}
