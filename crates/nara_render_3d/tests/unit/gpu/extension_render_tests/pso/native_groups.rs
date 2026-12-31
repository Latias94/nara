use crate::Material3dOptions;
use std::{
    future::poll_fn,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Sender, channel},
    },
    task::{Wake, Waker},
    time::{Duration, Instant},
};

use nara_asset::{AssetProductRef, model::MeshTopology};
use nara_pbr_shader::{
    PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask, Shader3dAsset, compile_material_3d,
};
use nara_render_core::gpu::GpuContext;

use super::*;
use crate::{
    MsaaSamples, PsoPrewarmTarget,
    gpu::pipeline::{DrawLayer, MeshPipeline},
};

fn request_gpu() -> GpuContext {
    GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap()
}

fn compiled_shader() -> Arc<CompiledMaterial3d> {
    Arc::new(
        compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 1.0, 0.0); }",
            None,
            Material3dOptions { tier: MaterialLayoutTier::UnlitCustom, ..Default::default() },
        ).unwrap(),
    )
}

fn mesh_variant(format: wgpu::TextureFormat, reflected: bool) -> PassPipeline {
    PassPipeline::Mesh(
        MeshPipeline {
            topology: wgpu::PrimitiveTopology::TriangleList,
            alpha: PsoAlphaMode::Opaque,
            dithered: false,
            double_sided: false,
            reflected,
            indirect: false,
            stream: crate::gpu::pipeline::VertexStream::Rest,
            has_aux: false,
        },
        format,
        MsaaSamples::Off,
        DrawLayer::Opaque,
        Default::default(),
        crate::gpu::pipeline::OpaqueMrt::COLOR,
        false,
    )
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_replacement_prewarm_publishes_and_releases_completed_groups() {
    let gpu = request_gpu();
    let compiled = compiled_shader();
    let shader = Shader3dAsset::from_compiled(compiled.as_ref().clone());
    let material = MaterialPipelineKey::custom(&compiled);
    let format = wgpu::TextureFormat::Rgba16Float;
    let first = mesh_variant(format, false);
    let reflected = mesh_variant(format, true);
    let mut pipelines = Pipelines::new(&gpu, None);
    let (finished, completion) = channel();
    pipelines.redraw_waker = Some(Waker::from(Arc::new(CompileFinished(finished))));
    assert!(matches!(
        pipelines.ensure_group(
            material.clone(),
            GroupShader::NativeReplacement(&compiled),
            HashSet::from([first]),
            None,
            (0, false),
        ),
        Poll::Pending
    ));

    let observed_shader = GroupShader::Custom(&compiled);
    assert!(matches!(
        pipelines.ensure_group(
            material.clone(),
            observed_shader,
            HashSet::from([first, reflected]),
            None,
            (0, false),
        ),
        Poll::Pending
    ));
    assert_eq!(
        pipelines.groups.len(),
        1,
        "overlapping passes share the first job"
    );
    assert!(matches!(
        pipelines.ensure_group(
            material.clone(),
            observed_shader,
            HashSet::from([reflected]),
            None,
            (0, false),
        ),
        Poll::Pending
    ));

    let manifest = PsoManifest::new([PsoManifestEntry {
        tier: compiled.options().tier,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: Some(AssetProductRef::primary(
            "77777777-0000-4000-a000-000000000002".parse().unwrap(),
        )),
        shader_digest: Some(compiled.digest()),
        passes: PsoPassMask::MESH,
    }])
    .unwrap();
    let target = PsoPrewarmTarget {
        color_formats: vec![format],
        sample_counts: vec![MsaaSamples::Off],
    };
    let prewarm = |pipelines: &mut Pipelines, frame| {
        let mut plan = crate::gpu::pipeline::WarmPlan::default();
        plan.collect(manifest.entries(), &target, |_, _| Ok(&shader), false, None);
        pipelines.submit_prewarm(plan, frame, &mut Default::default())
    };
    let report = prewarm(&mut pipelines, 0);
    assert_eq!((report.compiled, report.pending, report.failed), (0, 32, 0));

    pipelines.clear_material_groups();
    let first_passes = HashSet::from([first]);
    let draw_key = GroupKey {
        material: material.clone(),
        passes: PassSet(first_passes.clone()),
    };
    assert!(matches!(
        pipelines.ensure_group(material, observed_shader, first_passes, None, (0, false)),
        Poll::Pending
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_draw_unpinned = false;
    for frame in 1.. {
        pipelines.poll_groups(frame);
        if let Some(group) = pipelines.groups.get(&draw_key)
            && matches!(group.validation, ValidationState::Ready(Ok(_)))
        {
            assert!(!group.prewarm);
            saw_draw_unpinned = true;
        }
        if pipelines
            .groups
            .values()
            .all(|group| !group.validation.is_pending())
        {
            assert!(saw_draw_unpinned);
            assert!(pipelines.groups.keys().all(|key| *key == draw_key));
            let report = prewarm(&mut pipelines, frame);
            assert_eq!(report.resident, report.planned, "{report:?}");
            assert_eq!(
                (
                    report.compiled,
                    report.cache_hits,
                    report.pending,
                    report.failed
                ),
                (0, 32, 0, 0)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "native prewarming did not finish"
        );
        completion
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("native prewarm compilation did not signal completion");
    }
}

struct CompileFinished(Sender<()>);

impl Wake for CompileFinished {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send(());
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn failed_native_prewarm_yields_one_frame_and_expires_after_reporting() {
    let gpu = request_gpu();
    // Pair a FullPbr shader with an UnlitCustom pipeline key so per-pipeline admission succeeds
    // on a valid color target while the background wgpu validation fails on the mismatched layout.
    let compiled = Arc::new(
        compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 1.0, 0.0); }",
            None,
            Material3dOptions {
                tier: MaterialLayoutTier::FullPbr,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let mut material = MaterialPipelineKey::custom(&compiled);
    material.tier = MaterialLayoutTier::UnlitCustom;
    let pass = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let group_key = GroupKey {
        material: material.clone(),
        passes: PassSet(HashSet::from([pass])),
    };
    let (finished, completion) = channel();
    let mut pipelines = Pipelines::new(&gpu, None);
    pipelines.redraw_waker = Some(Waker::from(Arc::new(CompileFinished(finished))));
    assert!(matches!(
        pipelines.ensure_group(
            material.clone(),
            GroupShader::NativeReplacement(&compiled),
            HashSet::from([pass]),
            None,
            (0, true),
        ),
        Poll::Pending
    ));
    completion
        .recv_timeout(Duration::from_secs(10))
        .expect("native pipeline compilation finished");
    for _ in 0..2 {
        pipelines.poll_groups(0);
        let group = &pipelines.groups[&group_key];
        assert!(matches!(
            group.validation,
            ValidationState::Compiling { last_poll: 0, .. }
        ));
        assert!(group.prewarm);
    }

    pipelines.poll_groups(1);
    let group = &pipelines.groups[&group_key];
    assert!(matches!(
        group.validation,
        ValidationState::Ready(Err(WgpuRenderError::Validation(_)))
    ));
    assert!(!group.prewarm);
    assert!(
        pipelines
            .cache(pass)
            .resident(&PipelineKey(pass, material.clone()), 1)
            .is_none()
    );
    for frame in [1, 4] {
        pipelines.poll_groups(frame);
        let mut remaining = HashSet::from([pass]);
        assert_eq!(
            pipelines.tracked_prewarm_passes(&material, &mut remaining, frame),
            (1, 0)
        );
        assert!(remaining.is_empty());
        assert!(!pipelines.groups[&group_key].prewarm);
    }
    pipelines.poll_groups(8);
    assert!(!pipelines.groups.contains_key(&group_key));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mrt_native_replacement_promotes_every_demand_together() {
    let gpu = request_gpu();
    let mut pipelines = Pipelines::new(&gpu, None);
    let shader = compiled_shader();
    let color = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let passes = HashSet::from([color]);
    let (tx, rx) = channel();
    pipelines.redraw_waker = Some(Waker::from(Arc::new(CompileFinished(tx))));
    let replacement = GroupShader::NativeReplacement(&shader);
    assert!(
        pipelines
            .material_group(replacement, &passes, None, 0)
            .is_pending()
    );
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    pipelines.poll_groups(1);
    let Poll::Ready(Ok(active)) = pipelines.material_group(replacement, &passes, None, 1) else {
        panic!("replacement did not validate");
    };
    assert_eq!(active.passes.len(), 4);
    for pass in color.mrt_variants() {
        let changed = HashSet::from([pass]);
        let result =
            pipelines.material_group(GroupShader::Custom(&shader), &changed, Some(&active), 2);
        assert!(matches!(result, Poll::Ready(Ok(group)) if Arc::ptr_eq(&group, &active)));
    }
}

fn startup_with_shader(shader: &CompiledMaterial3d) -> crate::Gpu3dPass {
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000002".parse().unwrap());
    let row = PsoManifestEntry {
        tier: shader.options().tier,
        custom_shader: Some(reference),
        shader_digest: Some(shader.digest()),
        ..stock_row()
    };
    let mut pass = crate::Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(
        PsoManifest::new([row]).unwrap(),
        [(reference, Shader3dAsset::from_compiled(shader.clone()))],
    );
    pass
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_groups_share_modules_without_expanding_mrt_outputs() {
    let gpu = request_gpu();
    let shader = compiled_shader();
    let mut pipelines = Pipelines::new(&gpu, None);
    let startup = startup_with_shader(&shader);
    let mut modules = Vec::new();
    for (frame, reflected) in [(1, false), (80, true)] {
        pipelines.begin_frame(frame, startup.startup_prewarm.as_ref());
        let pass = mesh_variant(wgpu::TextureFormat::Rgba16Float, reflected);
        let Poll::Ready(Ok(group)) = pipelines.material_group(
            GroupShader::Custom(&shader),
            &HashSet::from([pass]),
            None,
            frame,
        ) else {
            panic!()
        };
        assert_eq!(group.passes.len(), 1);
        assert!(group.passes.contains_key(&pass));
        modules.push(
            pipelines.custom_shaders[&(shader.digest(), false)]
                .module
                .clone(),
        );
    }
    assert_eq!(modules[0], modules[1]);
    assert_eq!(pipelines.creations.get(), 2);
    pipelines.begin_frame(144, None);
    assert_eq!(pipelines.custom_shaders.len(), 1);
    pipelines.begin_frame(145, None);
    assert!(pipelines.custom_shaders.is_empty());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_uncommitted_frames_bound_shader_churn_and_keep_startup_and_promoted_modules() {
    let gpu = request_gpu();
    let shader = compiled_shader();
    let startup = startup_with_shader(&shader);
    let mut renderer = crate::gpu::extension_render_tests::renderer_with_promoted_material(&gpu);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<crate::Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let pipelines = &mut pass.gpu.as_mut().unwrap().pipelines;
    let promoted = pipelines
        .promotions
        .values()
        .find_map(|state| state.promotion.active.as_ref())
        .unwrap();
    let active = promoted.material.shader().digest();
    let warm = shader.digest();
    assert_ne!(active, warm);
    let mesh = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    assert!(matches!(
        pipelines.material_group(
            GroupShader::Custom(&shader),
            &HashSet::from([mesh]),
            None,
            1
        ),
        Poll::Ready(Ok(_))
    ));
    let module = pipelines.custom_shaders[&(warm, false)].module.clone();
    let promoted_module = pipelines.custom_shaders[&(active, false)].module.clone();
    for frame in 2..=101u64 {
        // Reuse a GPU handle to stress cache ownership without compiling 800 shaders.
        for id in frame * 8..frame * 8 + 8 {
            let mut digest = [0; 32];
            digest[..8].copy_from_slice(&id.to_le_bytes());
            pipelines.custom_shaders.insert(
                (digest, false),
                CustomShaderEntry {
                    source: String::new(),
                    module: module.clone(),
                    replays: ReplayShaders::for_material(&shader),
                    used: frame - 1,
                },
            );
        }
        pipelines.begin_frame(frame, startup.startup_prewarm.as_ref());
        assert!(pipelines.custom_shaders.len() <= 256 + 2);
        assert_eq!(pipelines.custom_shaders[&(warm, false)].module, module);
        assert_eq!(
            pipelines.custom_shaders[&(active, false)].module,
            promoted_module
        );
    }
    assert_eq!(pipelines.custom_shaders.len(), 258);
    assert!(
        pipelines
            .custom_shaders
            .values()
            .all(|entry| entry.used >= 69)
    );
    pipelines.begin_frame(166, startup.startup_prewarm.as_ref());
    assert_eq!(pipelines.custom_shaders.len(), 2);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn live_mrt_keeps_last_good_while_both_validations_are_pending() {
    let gpu = request_gpu();
    let mut pipelines = Pipelines::new(&gpu, None);
    let shader = compiled_shader();
    let candidate = compile_material_3d(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(1.0); }",
        None,
        shader.options(),
    )
    .unwrap();
    let color = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let Poll::Ready(Ok(active)) =
        pipelines.material_group(GroupShader::Live(&shader), &HashSet::from([color]), None, 1)
    else {
        panic!()
    };
    assert_eq!(active.passes.len(), 4);
    // Even after cache eviction the active group owns the new MRT. Concurrent browser
    // validations for both shaders must not displace the last-good selection.
    pipelines.groups.clear();
    pipelines.entries.clear();
    let motion = color.mrt_variants().nth(2).unwrap();
    for source in [&candidate, shader.as_ref()] {
        pipelines.test_validation = Some(Box::pin(std::future::pending()));
        assert!(
            pipelines
                .material_group(GroupShader::Live(source), &HashSet::from([motion]), None, 2)
                .is_pending()
        );
    }
    assert_eq!(
        pipelines
            .groups
            .values()
            .filter(|g| g.validation.is_pending())
            .count(),
        2
    );
    for pass in color.mrt_variants() {
        let Poll::Ready(Ok(selected)) = pipelines.material_group(
            GroupShader::Live(&shader),
            &HashSet::from([pass]),
            Some(&active),
            2,
        ) else {
            panic!()
        };
        assert!(Arc::ptr_eq(&active, &selected));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn incremental_stock_prewarm_populates_the_same_frame_draw_cache() {
    assert!(GroupShader::IncrementalStock.synchronous_web_stock(true));
    assert!(!GroupShader::Stock.synchronous_web_stock(true));
    assert!(GroupShader::Stock.synchronous_web_stock(false));
    let gpu = request_gpu();
    let mut pipelines = Pipelines::new(&gpu, None);
    let pass = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let key = MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false);
    assert_eq!(
        pipelines.prewarm_one(key.clone(), None, pass, 1, false),
        nara_render_core::gpu::PsoPrewarmOutcome::Resident { cache_hit: false }
    );
    assert_eq!(pipelines.creations.get(), 1);
    pipelines.stock_pipeline(pass, key, 1).unwrap();
    assert_eq!(pipelines.creations.get(), 1);
    assert_eq!(pipelines.stock_draw_misses, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn prewarm_missing_replay_blocks_custom_promotion_until_validation_and_live_mrt_are_complete() {
    use crate::gpu::reflectance::SurfaceReplay;
    let gpu = request_gpu();
    let shader = compiled_shader();
    let mut pipelines = Pipelines::new(&gpu, None);
    let color = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let PassPipeline::Mesh(mesh, ..) = color else {
        unreachable!()
    };
    let mut passes = HashSet::from([color]);
    let Poll::Ready(Ok(active)) =
        pipelines.material_group(GroupShader::Live(&shader), &passes, None, 1)
    else {
        panic!()
    };
    assert!(
        color
            .mrt_variants()
            .all(|pass| active.passes.contains_key(&pass))
    );
    let ready = Arc::new(AtomicBool::new(false));
    let gate = ready.clone();
    pipelines.test_validation = Some(Box::pin(poll_fn(move |_| {
        if gate.load(Ordering::Relaxed) {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    })));
    for output in [SurfaceReplay::Reflectance, SurfaceReplay::Normals] {
        passes.insert(PassPipeline::SurfaceReplay(
            mesh,
            MsaaSamples::X4,
            output,
            false,
        ));
    }
    assert!(!active.covers(&shader, &passes, true, &pipelines));
    assert!(
        pipelines
            .material_group(GroupShader::Live(&shader), &passes, Some(&active), 2)
            .is_pending()
    );
    assert_eq!(pipelines.stats.replay_missing_keys, 2);
    ready.store(true, Ordering::Relaxed);
    pipelines.poll_groups(3);
    let Poll::Ready(Ok(next)) =
        pipelines.material_group(GroupShader::Live(&shader), &passes, Some(&active), 3)
    else {
        panic!()
    };
    assert!(next.covers(&shader, &passes, true, &pipelines));
    assert_eq!(next.passes.len(), 6);
    assert_eq!(pipelines.creations.get(), 6);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn prewarm_mixed_format_failure_does_not_reject_valid_stock_or_custom_siblings() {
    let gpu = request_gpu();
    let shader = compiled_shader();
    let valid = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let invalid = mesh_variant(wgpu::TextureFormat::Depth32Float, false);
    for (material, source) in [
        (
            MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false),
            GroupShader::Stock,
        ),
        (
            MaterialPipelineKey::custom(&shader),
            GroupShader::Custom(&shader),
        ),
    ] {
        let mut pipelines = Pipelines::new(&gpu, None);
        assert!(matches!(
            pipelines.ensure_group(
                material.clone(),
                source,
                HashSet::from([valid, invalid]),
                None,
                (1, true)
            ),
            Poll::Ready(Err(_))
        ));
        let key = material.clone().physical(valid);
        assert!(pipelines.failed_singleton(&key).is_none());
        assert!(!pipelines.is_resident(&key, 1));
        let draw = pipelines.ensure_group(
            material.clone(),
            source,
            HashSet::from([valid]),
            None,
            (2, false),
        );
        assert!(matches!(draw, Poll::Ready(Ok(_))));
        assert!(pipelines.is_resident(&key, 2));
        assert!(!pipelines.is_resident(&material.physical(invalid), 2));
    }
}

fn stock_row() -> PsoManifestEntry {
    PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH,
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn prewarm_resource_fallback_waits_for_stock_validation_and_never_publishes_rejection() {
    let gpu = request_gpu();
    let mut pass = crate::Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
    pass.step_startup_prewarm(&gpu, None).unwrap();
    let key = MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, true, false)
        .physical(mesh_variant(wgpu::TextureFormat::Rgba16Float, false));
    let ready = Arc::new(AtomicBool::new(false));
    let release = ready.clone();
    pass.device_data(&gpu)
        .unwrap()
        .pipelines
        .test_stock_validation = Some(Box::pin(poll_fn(move |_| {
        if release.load(Ordering::Relaxed) {
            Poll::Ready(Err(WgpuRenderError::Validation("rejected fallback".into())))
        } else {
            Poll::Pending
        }
    })));
    assert!(matches!(
        pass.prepare_fallbacks(&gpu, HashSet::from([key.clone()])),
        Err(WgpuRenderError::GpuBoundaryBusy)
    ));
    assert!(
        !pass
            .device_data(&gpu)
            .unwrap()
            .pipelines
            .is_resident(&key, 0)
    );
    assert_eq!(pass.startup_prewarm_report().unwrap().validating, 1);
    ready.store(true, Ordering::Relaxed);
    pass.frame += 1;
    assert!(matches!(
        pass.prepare_fallbacks(&gpu, HashSet::from([key.clone()])),
        Err(WgpuRenderError::Validation(_))
    ));
    let report = pass.startup_prewarm_report().unwrap();
    assert_eq!((report.failed, report.resident, report.pending), (1, 0, 0));
    let pipelines = &mut pass.device_data(&gpu).unwrap().pipelines;
    assert!(pipelines.stock_pipeline(key.0, key.1.clone(), 1).is_err());
    assert!(!pipelines.is_resident(&key, 1));
    let stats = pass.frame_pso_stats();
    let mesh = &stats.epoch["mesh"];
    assert_eq!((mesh.attempts, mesh.validated, mesh.failed), (1, 0, 1));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn prewarm_critical_background_and_resource_fallback_share_capacity_and_repair_evictions() {
    let gpu = request_gpu();
    let row = stock_row();
    let format = wgpu::TextureFormat::Rgba16Float;
    let mut pass = crate::Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([row]).unwrap(), []);
    pass.device_data(&gpu).unwrap().pipelines.entries =
        nara_render_core::gpu::RenderPipelineCache::new(gpu.device(), 1);
    pass.queue_startup_pso_material(format, MsaaSamples::Off, Default::default(), row);
    pass.queue_background_pso_view(format, MsaaSamples::X4, Default::default());
    let layouts = crate::gpu::extension_render_tests::lean_mesh_layouts(&pass);
    let critical = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
    let lazy = pass.step_background_prewarm(&gpu, 1).unwrap().unwrap();
    for report in [critical, lazy] {
        assert_eq!(
            (report.planned, report.dispatched, report.compiled),
            (layouts, 1, 1)
        );
        assert_eq!(report.queued, layouts - 1);
    }
    let stock = MaterialPipelineKey::stock(row.tier, false, false);
    let fallback = stock.clone().physical(mesh_variant(format, true));
    pass.prepare_fallbacks(&gpu, HashSet::from([fallback.clone()]))
        .unwrap();
    let pipelines = &mut pass.device_data(&gpu).unwrap().pipelines;
    pipelines
        .stock_pipeline(mesh_variant(format, false), stock, 1)
        .unwrap();
    assert_eq!(pipelines.stats.stock_draw_misses, 0);
    assert!(pipelines.is_resident(&fallback, 1));
    // Fallback preparation drains the critical lane but leaves the lazy lane sliced.
    let required = layouts + 1;
    assert_eq!(pipelines.creations.get(), required + 1);
    pipelines.entries.clear();
    let repaired = pass.step_startup_prewarm(&gpu, None).unwrap().unwrap();
    assert_eq!(
        (repaired.planned, repaired.resident, repaired.dispatched),
        (required, required, required)
    );
    for remaining in (0..layouts).rev() {
        let step = pass.step_background_prewarm(&gpu, 1).unwrap().unwrap();
        assert_eq!((step.dispatched, step.queued), (1, remaining));
        assert_eq!(step.resident, layouts - remaining);
    }
    assert!(pass.step_background_prewarm(&gpu, 1).unwrap().is_none());
}
