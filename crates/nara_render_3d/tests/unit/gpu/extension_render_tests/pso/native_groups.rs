use std::{
    sync::mpsc::{Sender, channel},
    task::{Wake, Waker},
    time::{Duration, Instant},
};

use nara_asset::{AssetProductRef, model::MeshTopology};
use nara_pbr_shader::{
    Material3dShaderAsset, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
    compile_material_3d,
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
    let shader = Material3dShaderAsset::from_compiled(compiled.as_ref().clone());
    let material = MaterialPipelineKey::custom(&compiled);
    let format = wgpu::TextureFormat::Rgba16Float;
    let first = mesh_variant(format, false);
    let reflected = mesh_variant(format, true);
    let mut pipelines = Pipelines::new(gpu.device(), None);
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
    assert_eq!(
        (report.compiled, report.pending, report.failed),
        (32, 32, 0)
    );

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
                (0, 64, 0, 0)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "native prewarming did not finish"
        );
        std::thread::sleep(Duration::from_millis(2));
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
    let compiled = compiled_shader();
    let material = MaterialPipelineKey::custom(&compiled);
    let pass = mesh_variant(wgpu::TextureFormat::Depth32Float, false);
    let group_key = GroupKey {
        material: material.clone(),
        passes: PassSet(HashSet::from([pass])),
    };
    let (finished, completion) = channel();
    let mut pipelines = Pipelines::new(gpu.device(), None);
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
    let mut pipelines = Pipelines::new(gpu.device(), None);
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_groups_share_modules_without_expanding_mrt_outputs() {
    let gpu = request_gpu();
    let shader = compiled_shader();
    let mut pipelines = Pipelines::new(gpu.device(), None);
    let mut modules = Vec::new();
    for reflected in [false, true] {
        let pass = mesh_variant(wgpu::TextureFormat::Rgba16Float, reflected);
        let Poll::Ready(Ok(group)) = pipelines.material_group(
            GroupShader::Custom(&shader),
            &HashSet::from([pass]),
            None,
            1,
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
    pipelines.begin_frame(5);
    assert!(pipelines.custom_shaders.is_empty());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn live_mrt_keeps_last_good_while_both_validations_are_pending() {
    let gpu = request_gpu();
    let mut pipelines = Pipelines::new(gpu.device(), None);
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
    let mut pipelines = Pipelines::new(gpu.device(), None);
    let pass = mesh_variant(wgpu::TextureFormat::Rgba16Float, false);
    let key = MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false);
    assert_eq!(
        pipelines.prewarm_one(key.clone(), None, pass, 1, false),
        nara_render_core::gpu::PsoPrewarmOutcome::Resident { cache_hit: false }
    );
    assert_eq!(pipelines.creations.get(), 1);
    pipelines
        .stock_pipeline(pass, key.tier, key.fallback, key.transmission, 1)
        .unwrap();
    assert_eq!(pipelines.creations.get(), 1);
    assert_eq!(pipelines.stock_draw_misses, 0);
}
