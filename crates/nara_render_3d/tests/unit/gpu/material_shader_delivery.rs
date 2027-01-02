use super::*;
use nara_asset::{
    cooked::{NpakCompression, NpakInput, encode_npak},
    model::MeshTopology,
};
use nara_pbr_shader::{MaterialLayoutTier, PsoPassMask};

#[test]
fn material_shader_resolves_resident_wesl_product_for_prewarm() {
    let bytes = include_bytes!("../../fixtures/tint.nm3s");
    let id = "77777777-0000-4000-a000-000000000001".parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let archive = encode_npak(&[NpakInput::new(
        id,
        NpakEntryKind::Shader3d,
        bytes,
        NpakCompression::None,
    )])
    .unwrap();
    let source = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
    let digest = Shader3dAsset::from_cooked(bytes)
        .unwrap()
        .compiled()
        .digest();
    let row = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: Some(reference),
        shader_digest: Some(digest),
        passes: PsoPassMask::MESH,
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest(PsoManifest::new([row]).unwrap(), &source);
    let warm = pass.startup_prewarm.as_mut().unwrap();
    assert_eq!(warm.shader_counts(), (0, 1));
    assert_eq!(warm.inventory[&row.into()], [row]);
    warm.resolve_resident();
    assert_eq!(warm.shader_counts(), (1, 0));
    assert_eq!(warm.shaders[&digest].compiled().digest(), digest);
}

#[test]
fn prewarm_plans_shadow_cull_oit_and_msaa_surface_resolves() {
    let opaque = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH | PsoPassMask::SHADOW,
    };
    let transparent = PsoManifestEntry {
        alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Straight),
        passes: PsoPassMask::MESH,
        ..opaque
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([opaque, transparent]).unwrap(), []);
    let format = wgpu::TextureFormat::Rgba16Float;
    let mut demand = PsoPrewarmDemand::default();
    demand.mrt.normal = true;
    pass.queue_background_pso_view(format, MsaaSamples::X4, Default::default());
    let warm = pass.startup_prewarm.as_ref().unwrap();
    assert!(
        !warm
            .background
            .auxiliary
            .borrow()
            .iter()
            .any(|key| matches!(key, Auxiliary::SurfaceResolve(_)))
    );
    for samples in [MsaaSamples::Off, MsaaSamples::X4, MsaaSamples::X4] {
        for entry in [opaque, transparent] {
            pass.queue_startup_pso_material(format, samples, demand, entry);
        }
        let warm = pass.startup_prewarm.as_ref().unwrap();
        let steps = warm.critical.auxiliary.borrow();
        assert_eq!(steps.len(), if samples == MsaaSamples::Off { 4 } else { 7 });
        for stage in [
            ShadowCullStage::Clear,
            ShadowCullStage::Cull,
            ShadowCullStage::Finalize,
        ] {
            assert!(steps.contains(&Auxiliary::ShadowCull(stage)));
        }
        assert!(steps.contains(&Auxiliary::OitComposite(format, samples.count())));
        for output in [SurfaceReplay::Reflectance, SurfaceReplay::Normals] {
            assert_eq!(
                steps.contains(&Auxiliary::SurfaceResolve(output)),
                samples == MsaaSamples::X4
            );
        }
    }
}

#[test]
fn epoch_invalidation_clears_both_reports_and_replays_declared_demands() {
    use nara_render_core::gpu::RenderViewPass;

    let request = || {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop.enable = true;
        GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap()
    };
    let first = request();
    let next = request();
    let row = PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH,
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([row]).unwrap(), []);
    let format = wgpu::TextureFormat::Rgba16Float;
    pass.queue_startup_pso_material(format, MsaaSamples::Off, Default::default(), row);
    pass.queue_background_pso_view(format, MsaaSamples::X4, Default::default());
    let warm = |pass: &mut Gpu3dPass, gpu: &GpuContext| {
        pass.step_startup_prewarm(gpu, None).unwrap();
        pass.step_background_prewarm(gpu, 2).unwrap();
        assert!(pass.startup_prewarm_report().unwrap().resident > 0);
        assert!(
            pass.startup_prewarm
                .as_ref()
                .unwrap()
                .background
                .report
                .resident
                > 0
        );
    };
    let assert_reset = |pass: &Gpu3dPass| {
        assert_eq!(
            pass.startup_prewarm_report(),
            Some(PsoPrewarmReport::default())
        );
        assert_eq!(
            pass.startup_prewarm.as_ref().unwrap().background.report,
            PsoPrewarmReport::default()
        );
    };
    warm(&mut pass, &first);
    pass.prewarm_pso_manifest(&next, &Default::default(), &Default::default(), |_| None)
        .unwrap();
    assert_reset(&pass);
    warm(&mut pass, &next);
    pass.clear_caches();
    assert_reset(&pass);
    warm(&mut pass, &next);
}

#[test]
fn constrained_prewarm_keeps_depth_and_skips_unsupported_variants() {
    use crate::PipelineSkip3d;
    use nara_render_core::gpu::GpuDeviceRequirements;
    let manifest = PsoManifest::new([PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
    }])
    .unwrap();
    for (colors, storage, format, samples) in [
        (1, 2, wgpu::TextureFormat::Rgba16Float, MsaaSamples::Off),
        (2, 2, wgpu::TextureFormat::Rgba16Float, MsaaSamples::Off),
        (3, 0, wgpu::TextureFormat::Rgba16Float, MsaaSamples::Off),
        (3, 2, wgpu::TextureFormat::Rgba32Float, MsaaSamples::X4),
    ] {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop.enable = true;
        let buffers = if storage == 0 { 6 } else { 7 };
        let limits = wgpu::Limits {
            max_color_attachments: colors,
            max_storage_buffers_per_shader_stage: buffers,
            max_storage_buffers_in_vertex_stage: buffers,
            max_storage_buffers_in_fragment_stage: buffers,
            max_storage_textures_per_shader_stage: storage,
            max_storage_textures_in_vertex_stage: storage,
            max_storage_textures_in_fragment_stage: storage,
            ..Default::default()
        };
        descriptor.backend_options.noop.limits = Some(limits.clone());
        let gpu = GpuContext::request_with_requirements(
            wgpu::Instance::new(descriptor),
            None,
            GpuDeviceRequirements {
                contract: nara_render_settings::GpuShaderContract::Restricted,
                required_limits: limits,
                max_feature_tier: (colors == 1)
                    .then_some(nara_render_core::gpu::GpuFeatureTier::DownlevelNoCompute),
                optional_features: wgpu::Features::empty(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            gpu.device().limits().max_storage_buffers_per_shader_stage,
            buffers
        );
        assert_eq!(
            gpu.device().limits().max_storage_textures_per_shader_stage,
            storage
        );
        gpu.device()
            .on_uncaptured_error(std::sync::Arc::new(|error| panic!("{error}")));
        let mut pass = Gpu3dPass::default();
        let mut demand = PsoPrewarmDemand::default();
        demand.mrt.normal = true;
        demand.mrt.velocity = true;
        let target = PsoPrewarmTarget {
            color_formats: vec![format],
            sample_counts: vec![samples],
        };
        let report = pass
            .prewarm_pso_view(&gpu, &manifest, &target, Some(demand), |_| None)
            .unwrap();
        let stats = pass.frame_pso_stats();
        pass.gpu
            .as_mut()
            .unwrap()
            .pipelines
            .assert_physical_reservations(colors, samples);
        if colors == 2 {
            assert!(report.unsupported >= 2, "{report:?}");
        }
        if colors == 1 {
            let pipelines = &mut pass.gpu.as_mut().unwrap().pipelines;
            assert!(pipelines.admit_auxiliary(Auxiliary::Scalar).is_none());
            assert!(pipelines.admit_auxiliary(Auxiliary::Exposure(0)).is_none());
            assert!(pipelines.admit_auxiliary(Auxiliary::Driven(0)).is_none());
            assert_eq!(
                pipelines.stats.skipped["scalar_packer"],
                PipelineSkip3d::Layout(
                    nara_render_core::gpu::PipelineRequirementViolation::Compute
                )
            );
        }
        assert!(
            stats.prewarm_creations_by_pass.contains_key("depth"),
            "{stats:?}"
        );
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(
            report.resident > 0 && report.unsupported > 0,
            "{report:?} {stats:?}"
        );
        assert!(
            stats.skipped.values().any(|reason| match reason {
                PipelineSkip3d::Msaa(f) => samples == MsaaSamples::X4 && *f == format,
                PipelineSkip3d::Layout(_) => samples == MsaaSamples::Off,
                _ => false,
            }),
            "{stats:?}"
        );
    }
}
