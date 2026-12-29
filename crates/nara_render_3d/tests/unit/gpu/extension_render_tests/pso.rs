use std::{
    fs,
    future::poll_fn,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::Poll,
};

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("nara-{prefix}-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("could not create a PSO scratch directory: {error}"),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

use nara_asset::{AssetProductRef, Assets, allocate_anonymous_handle, model::MeshTopology};
#[cfg(feature = "shader-reflect")]
use nara_pbr_shader::compile_material_3d;
use nara_pbr_shader::{
    PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
};
use nara_render_core::gpu::{PersistentPipelineCache, PsoPrewarmReport, RenderViewPass};

use crate::{
    DirectionalLight, LodGroup3d, LodLevel3d, LodSettings3d, Material3dOptions, MaterialLayoutTier,
    PsoPrewarmTarget, Shader3dAsset, ShaderMaterial3d,
};

use super::*;

pub(super) fn stock() -> PsoManifestEntry {
    PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH
            | PsoPassMask::DEPTH
            | PsoPassMask::SHADOW
            | PsoPassMask::OUTLINE
            | PsoPassMask::WIREFRAME,
    }
}

fn lean_mesh_layouts(pass: &Gpu3dPass) -> usize {
    let pipelines = &pass.gpu.as_ref().unwrap().pipelines;
    1 + usize::from(pipelines.material_lean_bindless_layout.is_some())
}

fn targets() -> PsoPrewarmTarget {
    PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: SAMPLE_MODES.to_vec(),
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_scene_color_manifest_prewarms_the_first_transmissive_draw() {
    let gpu = request_gpu();
    let manifest = PsoManifest::new([PsoManifestEntry {
        uses_scene_color: true,
        shader_digest: Some(nara_pbr_shader::stock_shader_digest(
            MaterialLayoutTier::FullPbr,
        )),
        ..stock()
    }])
    .unwrap();
    let mut pass = Gpu3dPass::default();
    let report = pass
        .prewarm_pso_manifest(&gpu, &manifest, &targets(), |_| None)
        .unwrap();
    assert_eq!(report.resident, report.planned, "{report:?}");
    assert!(report.compiled > 0);
    assert_eq!((report.failed, report.pending), (0, 0));
    let warmed = pass.gpu.as_ref().unwrap().pipelines.creations.get();
    let mut renderer = renderer(&gpu, pass);
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                transmission_factor: 1.0,
                ..Default::default()
            })
            .unwrap(),
        )),
    );
    propagate_scene(&mut world);
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        assert_eq!(
            pass.gpu.as_ref().unwrap().pipelines.creations.get(),
            warmed,
            "cold transmission compile for {samples:?}"
        );
        renderer.check_errors().unwrap();
    }
}

#[cfg(feature = "shader-reflect")]
fn custom_inventory() -> (PsoManifest, Shader3dAsset) {
    let shader = Shader3dAsset::from_compiled(
        compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
            None,
            Material3dOptions::default(),
        )
        .unwrap(),
    );
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    let manifest = PsoManifest::new([PsoManifestEntry {
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
        ..stock()
    }])
    .unwrap();
    (manifest, shader)
}

#[test]
fn cook_state_requires_a_lock_before_reading_an_archive_but_exports_do_not() {
    let temp = TestTempDir::new("pso-delivery");
    let state = nara_core::ProjectWorkspaceLayout::new(temp.path()).cook_dir();
    fs::create_dir_all(&state).unwrap();
    let manifest = PsoManifest::new([stock()]).unwrap();
    let cooked = manifest.encode_cooked();
    let pack = nara_asset::cooked::encode_npak(&[]).unwrap();
    for directory in [temp.path(), state.as_path()] {
        fs::write(directory.join("game.npak"), &pack).unwrap();
        fs::write(directory.join(PSO_MANIFEST_COOKED), &cooked).unwrap();
    }
    let read = |directory: &Path| {
        nara_scene::cooked::boot::open_scene_archive_with(
            &directory.join("game.npak"),
            crate::read_pso_manifest,
        )
    };
    assert_eq!(read(temp.path()).unwrap().1, Some(manifest.clone()));
    assert!(matches!(read(&state), Err(error) if error.kind() == std::io::ErrorKind::NotFound));
    fs::write(state.join("cook.lock"), []).unwrap();
    assert_eq!(read(&state).unwrap().1, Some(manifest));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn invalid_stock_and_fallback_prewarm_variants_stay_out_of_the_shared_cache() {
    let gpu = request_gpu();
    let (custom, _) = custom_inventory();
    let manifest = PsoManifest::new([
        PsoManifestEntry {
            passes: PsoPassMask::MESH,
            ..stock()
        },
        custom.entries()[0],
    ])
    .unwrap();
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Depth32Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let mut pass = Gpu3dPass::default();
    for _ in 0..2 {
        let report = pass
            .prewarm_pso_manifest(&gpu, &manifest, &target, |_| None)
            .unwrap();
        let mesh_variants = 64 * (1 + usize::from(pass.driven.supports_indirect()));
        assert_eq!(
            (
                report.failed,
                report.unsupported,
                report.pending,
                report.resident
            ),
            (
                mesh_variants * (2 + lean_mesh_layouts(&pass)),
                mesh_variants * 2,
                0,
                0
            ),
            "{report:?}"
        );
        assert_eq!((report.compiled, report.cache_hits), (0, 0), "{report:?}");
        Renderer::new(gpu.clone()).check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn async_prewarm_failure_is_reported_without_resubmitting_the_group() {
    let gpu = request_gpu();
    let (manifest, shader) = custom_inventory();
    let target = PsoPrewarmTarget {
        sample_counts: vec![MsaaSamples::Off],
        ..targets()
    };
    let mut pass = Gpu3dPass::default();
    let ready = Arc::new(AtomicBool::new(false));
    let completion = Arc::clone(&ready);
    pass.device_data(&gpu).unwrap().pipelines.test_validation =
        Some(Box::pin(poll_fn(move |_| {
            if completion.load(Ordering::Relaxed) {
                Poll::Ready(Err(WgpuRenderError::Validation("prewarm failure".into())))
            } else {
                Poll::Pending
            }
        })));
    let demand = Some(target.view());
    let first = pass
        .prewarm_pso_view(&gpu, &manifest, &target, demand, |_| Some(&shader))
        .unwrap();
    assert_eq!((first.planned, first.resident), (1, 0));
    let per_group = 1;
    assert_eq!(
        (first.compiled, first.pending, first.failed),
        (0, per_group, 0)
    );
    ready.store(true, Ordering::Relaxed);
    let world = World::new();
    for _ in 0..5 {
        pass.begin_frame(&world, &[]);
    }
    let settled = pass
        .prewarm_pso_view(&gpu, &manifest, &target, demand, |_| Some(&shader))
        .unwrap();
    assert_eq!(
        (
            settled.compiled,
            settled.cache_hits,
            settled.pending,
            settled.failed
        ),
        (per_group, 0, 0, per_group),
        "{settled:?}"
    );
    assert_eq!(
        (settled.planned, settled.resident, settled.failed),
        (2, 1, 1)
    );
    pass.clear_prewarming();
    let retried = pass
        .prewarm_pso_view(&gpu, &manifest, &target, demand, |_| Some(&shader))
        .unwrap();
    assert_eq!(retried.resident, retried.planned, "{retried:?}");
    assert_eq!((retried.compiled, retried.cache_hits), (per_group, 0));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn expanded_prewarm_submits_msaa_delta_while_the_first_variants_are_pending() {
    let gpu = request_gpu();
    let (manifest, shader) = custom_inventory();
    let mut target = PsoPrewarmTarget {
        sample_counts: vec![MsaaSamples::Off],
        ..targets()
    };
    let mut pass = Gpu3dPass::default();
    let ready = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(Mutex::new(None));
    let completion = Arc::clone(&ready);
    let completion_waker = Arc::clone(&waker);
    pass.device_data(&gpu).unwrap().pipelines.test_validation =
        Some(Box::pin(poll_fn(move |cx| {
            if completion.load(Ordering::Relaxed) {
                Poll::Ready(Ok(()))
            } else {
                *completion_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        })));
    let demand = Some(target.view());
    let first = pass
        .prewarm_pso_view(&gpu, &manifest, &target, demand, |_| Some(&shader))
        .unwrap();
    let msaa = 1;
    let single = 1;
    assert_eq!((first.compiled, first.pending), (0, single));
    target.sample_counts.push(MsaaSamples::X4);
    let expanded = pass
        .prewarm_pso_view(&gpu, &manifest, &target, demand, |_| Some(&shader))
        .unwrap();
    assert_eq!(
        (
            expanded.compiled,
            expanded.cache_hits,
            expanded.pending,
            expanded.failed
        ),
        (msaa, 0, single, 0),
        "{expanded:?}"
    );
    ready.store(true, Ordering::Relaxed);
    let registered = waker
        .lock()
        .unwrap()
        .take()
        .expect("validation registered a waker");
    registered.wake();
    let complete = pass
        .prewarm_pso_view(&gpu, &manifest, &target, demand, |_| Some(&shader))
        .unwrap();
    assert_eq!(complete.resident, complete.planned, "{complete:?}");
    assert_eq!(
        (
            complete.compiled,
            complete.cache_hits,
            complete.pending,
            complete.failed
        ),
        (0, msaa + single, 0, 0),
        "{complete:?}"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn startup_prewarm_keeps_polling_an_expanded_target_until_validation_settles() {
    use nara_asset::{NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource};

    let gpu = request_gpu();
    let (manifest, shader) = custom_inventory();
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
        .with_product_overrides(
            [(
                manifest.entries()[0].custom_shader.unwrap(),
                NpakEntryKind::Shader3d,
                shader.encode_cooked().unwrap(),
            )],
            None,
        );
    let mut pass = Gpu3dPass::default();
    let planned = manifest.entries()[0].into();
    pass.set_pso_manifest(manifest.clone(), &source);
    let ready = Arc::new(AtomicBool::new(false));
    let settled = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(Mutex::new(None));
    let release = Arc::clone(&ready);
    let observed = Arc::clone(&settled);
    let release_waker = Arc::clone(&waker);
    pass.device_data(&gpu).unwrap().pipelines.test_validation =
        Some(Box::pin(poll_fn(move |cx| {
            if release.load(Ordering::Relaxed) {
                observed.store(true, Ordering::Relaxed);
                Poll::Ready(Ok(()))
            } else {
                *release_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        })));
    for samples in SAMPLE_MODES {
        pass.startup_prewarm.as_ref().unwrap().plan(
            wgpu::TextureFormat::Rgba16Float,
            samples,
            Default::default(),
            planned,
        );
        pass.prewarm_incremental(&gpu).unwrap();
    }
    let pending = pass.startup_prewarm_report().unwrap();
    assert!(pending.pending > 0);
    assert_eq!(pending.resident + pending.pending, pending.planned);
    pass.prewarm_incremental(&gpu).unwrap();
    let polled = pass.startup_prewarm_report().unwrap();
    assert_eq!(
        (polled.resident, polled.planned),
        (pending.resident, pending.planned)
    );
    ready.store(true, Ordering::Relaxed);
    let registered = waker
        .lock()
        .unwrap()
        .take()
        .expect("validation registered a waker");
    registered.wake();
    pass.prewarm_incremental(&gpu).unwrap();
    assert!(settled.load(Ordering::Relaxed));
    let report = pass.startup_prewarm_report().unwrap();
    assert_eq!(report.planned, pending.planned);
    assert_eq!(
        (report.resident, report.compiled, report.pending),
        (report.planned, report.planned, 0)
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn startup_prewarm_reacts_to_late_residency_once() {
    use nara_asset::{
        AssetLoadError, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
        RuntimeAssetSource,
    };
    use nara_core::AssetId;

    struct ShaderSegment {
        reference: AssetProductRef,
        resident: Arc<AtomicBool>,
        bytes: Vec<u8>,
    }

    impl RuntimeAssetBackend for ShaderSegment {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            _id: AssetId,
            _expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            panic!("startup prewarm must use resident reads");
        }

        fn read_resident(
            &self,
            reference: AssetProductRef,
            kind: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            assert_eq!(kind, Some(NpakEntryKind::Shader3d));
            if reference == self.reference && self.resident.load(Ordering::Relaxed) {
                Ok(RuntimeAssetPayload::new(self.bytes.clone(), self.mode()))
            } else {
                Err(AssetLoadError::NotResident { reference })
            }
        }
    }

    let gpu = request_gpu();
    let (inventory, shader) = custom_inventory();
    let late = inventory.entries()[0];
    let still_cold = PsoManifestEntry {
        custom_shader: Some(AssetProductRef::primary(
            "77777777-0000-4000-a000-000000000002".parse().unwrap(),
        )),
        ..late
    };
    let manifest = PsoManifest::new([late, still_cold]).unwrap();
    let resident = Arc::new(AtomicBool::new(false));
    let source = RuntimeAssetSource::new(ShaderSegment {
        reference: late.custom_shader.unwrap(),
        resident: Arc::clone(&resident),
        bytes: shader.encode_cooked().unwrap(),
    });
    // The scene can supply a verified alias even when the archive still reports
    // NotResident. Resolve both an earlier pending inventory and a fresh one.
    for pending_first in [false, true] {
        let mut mixed = Gpu3dPass::default();
        mixed.set_pso_manifest(manifest.clone(), &source);
        mixed.queue_startup_pso_material(
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            Default::default(),
            late,
        );
        if pending_first {
            let waiting = mixed.step_startup_prewarm(&gpu, None).unwrap().unwrap();
            assert_eq!((waiting.waiting_assets, waiting.compiled), (1, 1));
        }
        let mut renderer = renderer(&gpu, mixed);
        let mut world = World::new();
        world.insert_resource(crate::GpuDrivenConfig::new(crate::GpuDrivenMode::CpuDirect));
        let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
        let camera = world.spawn(Camera::pbr_3d()).id();
        world.spawn((
            quad(Vec2::ONE),
            ShaderMaterial3d::from_cooked(&shader),
            Transform::from_translation(Vec3::NEG_Z * 3.0),
        ));
        propagate_scene(&mut world);
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        let report = pass.startup_prewarm_report().unwrap();
        assert_eq!(
            (
                report.waiting_assets,
                report.pending,
                report.failed,
                report.unsupported
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(report.planned, report.resident);
        assert_eq!(
            pass.startup_prewarm.as_ref().unwrap().shader_counts(),
            (1, 0)
        );
        let stats = pass.frame_pso_stats();
        assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
        assert_eq!(
            pass.startup_prewarm.as_ref().unwrap().stock_mesh_count(),
            usize::from(pending_first),
            "{stats:?}"
        );
    }
    let mut pass = Gpu3dPass::default();
    let planned = manifest.entries()[0].into();
    pass.set_pso_manifest(manifest.clone(), &source);
    drop(source);
    pass.startup_prewarm.as_ref().unwrap().plan(
        wgpu::TextureFormat::Rgba16Float,
        MsaaSamples::Off,
        Default::default(),
        planned,
    );
    let runs = |pass: &Gpu3dPass| pass.startup_prewarm.as_ref().unwrap().runs;
    let creations = |pass: &Gpu3dPass| pass.gpu.as_ref().unwrap().pipelines.creations.get();
    let world = World::new();
    for _ in 0..3 {
        pass.begin_frame(&world, &[]);
        pass.prewarm_incremental(&gpu).unwrap();
    }
    let pending = pass.startup_prewarm_report().unwrap();
    assert_eq!(
        pending,
        PsoPrewarmReport {
            planned: 2,
            resident: 1,
            pending: 1,
            compiled: 1,
            elapsed_ms: pending.elapsed_ms,
            waiting_assets: 1,
            dispatched: 1,
            settled: 1,
            ..Default::default()
        }
    );
    let fallback_creations = creations(&pass);
    assert!(fallback_creations > 0);
    assert_eq!(runs(&pass), 1);

    resident.store(true, Ordering::Relaxed);
    pass.begin_frame(&world, &[]);
    pass.prewarm_incremental(&gpu).unwrap();
    let settled = pass.startup_prewarm_report().unwrap();
    assert_eq!(
        settled,
        PsoPrewarmReport {
            planned: 2,
            resident: 2,
            compiled: 2,
            elapsed_ms: settled.elapsed_ms,
            dispatched: 1,
            settled: 1,
            ..Default::default()
        }
    );
    let warmed_creations = creations(&pass);
    assert!(warmed_creations > fallback_creations);
    assert_eq!(runs(&pass), 2);
    for _ in 0..3 {
        pass.begin_frame(&world, &[]);
        pass.prewarm_incremental(&gpu).unwrap();
    }
    assert_eq!(runs(&pass), 2);
    assert_eq!(creations(&pass), warmed_creations);
    assert_eq!(pass.startup_prewarm_report(), Some(settled));
    Renderer::new(gpu).check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn shared_rejected_unlit_candidate_keeps_the_pbr_members_shadow_inputs() {
    let gpu = request_gpu();
    let image = image_target(64, 64).with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::default(),
    ));
    let unlit_options = Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        ..Default::default()
    };
    let unlit = ShaderMaterial3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(1.0, 0.0, 0.0); }",
        unlit_options,
    )
    .unwrap();
    let pbr = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 0.75, 0.0); }",
    )
    .unwrap();
    let mesh = quad(Vec2::splat(0.3));
    let entities = [
        (unlit, Vec3::new(-0.45, 0.0, -3.0)),
        (pbr, Vec3::new(0.45, 0.0, -4.0)),
    ]
    .map(|(material, position)| {
        world
            .spawn((
                mesh.clone(),
                material,
                Transform::from_translation(position),
            ))
            .id()
    });
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    let candidate = ShaderMaterial3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 0.0, 1.0); }",
        unlit_options,
    )
    .unwrap();
    for entity in entities {
        world.entity_mut(entity).insert(candidate.clone());
    }
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    pass.device_data(&gpu).unwrap().pipelines.test_validation = Some(Box::pin(std::future::ready(
        Err(WgpuRenderError::Validation("candidate failure".into())),
    )));
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    for entity in entities {
        assert!(matches!(
            pass.material_pipeline_error(entity),
            Some(WgpuRenderError::Validation(message)) if message == "candidate failure"
        ));
    }
    let view = pass
        .target_captures
        .active()
        .draws
        .view(packet.views()[0].id)
        .unwrap();
    assert_eq!(view.opaque().len(), 2);
    assert!(view.shadows.cascades.as_ref().is_some());
    renderer.publish_telemetry(&mut world);
    let errors = world.resource::<nara_render_core::gpu::RenderShaderErrors>();
    for entity in entities {
        assert!(matches!(
            errors.material_pipeline_error(entity),
            Some(WgpuRenderError::Validation(message)) if message == "candidate failure"
        ));
    }
    let pixels = ImageReadback::new(&gpu, image.extent()).read(&gpu, &output);
    assert!(pixels.iter().any(|pixel| pixel[0] > 200 && pixel[1] < 10));
    assert!(pixels.iter().any(|pixel| pixel[1] > 100 && pixel[2] < 100));
    super::super::readback::capture_pixels(
        "pso-rejected-unlit",
        MsaaSamples::Off,
        image.extent(),
        &pixels,
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_manifest_prewarms_stock_and_cooked_materials_for_real_draws() {
    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let options = Material3dOptions {
        tier: MaterialLayoutTier::LeanPbr,
        uses_scene_color: true,
        ..Default::default()
    };
    let source = "
        fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
            let light = input.light_radiance * input.shadow_visibility;
            return DirectLightingOutput(light * vec3f(0.0, 0.5, 0.0), vec3f(0.0));
        }
        fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
            return IndirectLightingOutput(input.diffuse_irradiance * vec3f(0.0, 0.25, 0.25), vec3f(0.0));
        }";
    let encoded = Shader3dAsset::from_compiled(compile_material_3d(source, None, options).unwrap())
        .encode_cooked()
        .unwrap();
    let shader = Shader3dAsset::from_cooked(&encoded).unwrap();
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    let custom = PsoManifestEntry {
        tier: options.tier,
        uses_scene_color: true,
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
        ..stock()
    };
    let manifest = PsoManifest::new([stock(), custom]).unwrap();
    let target = targets();
    let mut pass = Gpu3dPass::default();
    let first = pass
        .prewarm_pso_manifest(&gpu, &manifest, &target, |id| {
            (id == reference).then_some(&shader)
        })
        .unwrap();
    assert_eq!(first.resident, first.planned, "{first:?}");
    let indirect = usize::from(pass.driven.supports_indirect());
    // Four Off MRTs and one X4 target, with reflection, dither, auxiliary UVs and clouds.
    let lean_mesh = (4 + 1) * 2 * 2 * 2 * 2 * (1 + indirect);
    assert_eq!(
        first.compiled,
        400 + 208 * indirect + lean_mesh * (lean_mesh_layouts(&pass) - 1)
    );
    assert_eq!((first.cache_hits, first.pending, first.failed), (0, 0, 0));
    let second = pass
        .prewarm_pso_manifest(&gpu, &manifest, &target, |_| Some(&shader))
        .unwrap();
    assert_eq!(second.resident, second.planned, "{second:?}");
    assert_eq!(
        (
            second.compiled,
            second.cache_hits,
            second.pending,
            second.failed
        ),
        (0, first.compiled, 0, 0)
    );
    let unavailable = pass
        .prewarm_pso_manifest(&gpu, &manifest, &target, |_| None)
        .unwrap();
    assert_eq!(
        (
            unavailable.compiled,
            unavailable.cache_hits,
            unavailable.unsupported,
            unavailable.failed
        ),
        (80, first.compiled - 80, 80, 0)
    );

    let before_draw = pass.gpu.as_ref().unwrap().pipelines.creations.get();
    let mut renderer = renderer(&gpu, pass);
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn(DirectionalLight::default());
    world.spawn(crate::AmbientLight {
        intensity: 1.0,
        ..Default::default()
    });
    spawn_quad(
        &mut world,
        Vec2::splat(0.9),
        Vec3::NEG_Z * 5.0,
        unlit(Color::rgb(1.0, 0.0, 0.0), AlphaMode::Opaque),
    );
    let foreground = spawn_quad(
        &mut world,
        Vec2::splat(0.5),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    let mesh = world
        .get::<Mesh3d>(foreground)
        .unwrap()
        .0
        .inline_asset()
        .unwrap()
        .as_ref()
        .clone();
    let handle = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<MeshAsset>>();
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(handle, mesh);
    world.entity_mut(foreground).insert((
        ShaderMaterial3d::from_cooked(&shader),
        Transform {
            translation: Vec3::NEG_Z * 3.0,
            scale: Vec3::new(-1.0, 1.0, 1.0),
            ..Default::default()
        },
        LodGroup3d {
            levels: [Some(3.0), None]
                .map(|max_distance| LodLevel3d {
                    max_distance,
                    mesh: handle.into(),
                    material: None,
                })
                .to_vec(),
            ..Default::default()
        },
        LodSettings3d {
            transition_width: 2.0,
            ..Default::default()
        },
    ));
    propagate_scene(&mut world);
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        assert!(
            pass.scene
                .instances
                .draws
                .iter()
                .any(|draw| draw.entity == foreground && draw.reflected && draw.dithered)
        );
        assert_eq!(
            pass.gpu.as_ref().unwrap().pipelines.creations.get(),
            before_draw,
            "cold compile on first {samples:?} draw: {:?}",
            pass.frame_pso_stats().creations_by_pass
        );
        let pixels = readback.read(&gpu, &output);
        assert_srgb(
            raster_pixel(&pixels, image.extent(), 16, 16),
            Vec3::new(0.0, 0.75, 0.25),
            3,
        );
        assert_srgb(raster_pixel(&pixels, image.extent(), 4, 16), Vec3::X, 3);
        super::super::readback::capture_pixels("pso-prewarmed", samples, image.extent(), &pixels);
        renderer.check_errors().unwrap();
    }
    let after_draws = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .prewarm_pso_manifest(&gpu, &manifest, &target, |_| Some(&shader))
        .unwrap();
    assert_eq!(after_draws.resident, after_draws.planned, "{after_draws:?}");
    assert_eq!(
        (after_draws.compiled, after_draws.cache_hits),
        (0, first.compiled)
    );
    println!("{first:?} then {second:?}");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pipeline_cache_round_trips_on_a_second_vulkan_device_and_recovers_from_corruption() {
    let gpu = request_gpu();
    if gpu.adapter().get_info().backend != wgpu::Backend::Vulkan {
        return;
    }
    assert!(
        gpu.device()
            .features()
            .contains(wgpu::Features::PIPELINE_CACHE)
    );
    let temp = TestTempDir::new("pso-cache");
    let path = temp.path().join("cache.nplc");
    let manifest = PsoManifest::new([PsoManifestEntry {
        passes: PsoPassMask::MESH,
        ..stock()
    }])
    .unwrap();
    let target = PsoPrewarmTarget {
        sample_counts: vec![MsaaSamples::Off],
        ..targets()
    };
    let demand = Some(target.view());
    let fingerprint = Gpu3dPass::default().pso_shader_fingerprint(&manifest);
    let load = |gpu: &GpuContext| {
        // SAFETY: The device and adapter belong to this context. This private scratch directory
        // is used exclusively by the test and the persistent cache writer.
        unsafe {
            PersistentPipelineCache::load_or_create(gpu.device(), gpu.adapter(), &path, fingerprint)
        }
    };
    let compile = |gpu: &GpuContext, cache: PersistentPipelineCache| {
        assert!(cache.pipeline_cache_for(gpu.device()).is_some());
        let mut pass = Gpu3dPass::default();
        pass.set_pipeline_cache(Some(cache));
        let report = pass
            .prewarm_pso_view(gpu, &manifest, &target, demand, |_| None)
            .unwrap();
        assert_eq!(report.resident, report.planned, "{report:?}");
        assert_eq!(report.compiled, lean_mesh_layouts(&pass));
        assert_eq!((report.pending, report.failed), (0, 0));
        Renderer::new(gpu.clone()).check_errors().unwrap();
    };
    let cache = load(&gpu);
    compile(&gpu, cache.clone());
    cache.flush_to_path(&path).unwrap();
    let mut persisted = fs::read(&path).unwrap();
    assert_eq!(&persisted[..8], b"NPLC\x01\0\0\0");
    assert!(persisted.len() > 80);

    let next = request_gpu();
    assert_ne!(next.epoch(), gpu.epoch());
    assert!(cache.pipeline_cache_for(next.device()).is_none());
    let mut pass = Gpu3dPass::default();
    pass.set_pipeline_cache(Some(cache.clone()));
    pass.prewarm_pso_view(&gpu, &manifest, &target, demand, |_| None)
        .unwrap();
    assert!(
        pass.pipeline_cache
            .as_ref()
            .and_then(PersistentPipelineCache::pipeline_cache)
            .is_some()
    );
    let report = pass
        .prewarm_pso_view(&next, &manifest, &target, demand, |_| None)
        .unwrap();
    assert_eq!(report.resident, report.planned, "{report:?}");
    assert_eq!(report.compiled, lean_mesh_layouts(&pass));
    assert!(pass.pipeline_cache.is_none());
    assert_eq!(pass.gpu.as_ref().unwrap().epoch, next.epoch());
    pass.set_pipeline_cache(Some(load(&next)));
    assert!(
        pass.pipeline_cache
            .as_ref()
            .and_then(PersistentPipelineCache::pipeline_cache)
            .is_some()
    );
    pass.clear_caches();
    assert!(pass.pipeline_cache.is_none() && pass.gpu.is_none());
    compile(&next, load(&next));
    *persisted.last_mut().unwrap() ^= 1;
    fs::write(&path, &persisted).unwrap();
    let recovered = load(&next);
    compile(&next, recovered.clone());
    recovered.flush_to_path(&path).unwrap();
    let restored = fs::read(&path).unwrap();
    assert_eq!(&restored[..8], b"NPLC\x01\0\0\0");
    assert_ne!(restored, persisted);
    Renderer::new(next).check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_manifest_candidate_failure_keeps_last_good_shader_and_uniforms() {
    use nara_render_core::gpu::GpuDeviceRequirements;

    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_sampled_textures_per_shader_stage: 14,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        gpu.device().limits().max_sampled_textures_per_shader_stage,
        14
    );
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut startup = Gpu3dPass::default();
    startup.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
    let mut renderer = renderer(&gpu, startup);
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::splat(0.6),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Mask { cutoff: 0.5 }),
    );
    propagate_scene(&mut world);
    let valid = |color: [f32; 4]| {
        let mut material = ShaderMaterial3d::from_wgsl_with_options(
            "struct MaterialParameters { color: vec4f };\n\
             @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;\n\
             fn lighting_custom(input: LightingCustomInput) -> vec3f { return material_parameters.color.xyz; }",
            Material3dOptions { tier: MaterialLayoutTier::UnlitCustom, ..Default::default() },
        ).unwrap();
        material
            .set_uniform_bytes(bytemuck::bytes_of(&color))
            .unwrap();
        material
    };
    let bad = ShaderMaterial3d::from_wgsl(
        "@group(3) @binding(4) var extra_image: texture_2d<f32>;\n\
         fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {\n\
             return VertexDisplacement(vec3f(1.0, 0.0, 0.0), input.world_normal, input.world_tangent);\n\
         }\n\
         fn lighting_custom(input: LightingCustomInput) -> vec3f {
             return textureLoad(extra_image, vec2i(0), 0).xyz * textureLoad(cloud_shadow_map, vec2i(0), 0).r;
         }",
    ).unwrap();
    // The depth layout fits the limit. The hook forces the cloudy color layout, which exceeds it.
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    for (material, expected, rejected, samples) in [
        (bad.clone(), Vec3::ONE, true, MsaaSamples::Off),
        (
            valid([1.0, 0.0, 0.0, 1.0]),
            Vec3::X,
            false,
            MsaaSamples::Off,
        ),
        (bad, Vec3::X, true, MsaaSamples::X4),
        (valid([0.0, 1.0, 0.0, 1.0]), Vec3::Y, false, MsaaSamples::X4),
    ] {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        world.entity_mut(entity).insert(material);
        let input = RenderInput::capture(&world, packet.clone());
        for _ in 0..2 {
            let (output, _) = renderer.render_to_image(&world, &input).unwrap();
            let pixels = readback.read(&gpu, &output);
            assert_srgb(raster_pixel(&pixels, image.extent(), 16, 16), expected, 3);
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap();
            if rejected && samples == MsaaSamples::Off {
                let report = pass.startup_prewarm_report().unwrap();
                assert!(report.failed > 0 && report.resident > 0);
                let stats = pass.frame_pso_stats();
                assert_eq!(stats.stock_draw_misses, 0);
                assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
            }
            let error = pass.material_pipeline_error(entity);
            assert_eq!(error.is_some(), rejected, "{error:?}");
            if rejected {
                assert!(
                    matches!(error, Some(WgpuRenderError::Validation(message)) if message.contains("14")),
                    "{error:?}"
                );
            }
            renderer.check_errors().unwrap();
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_shares_one_validation_and_custom_bind_group_for_instanced_materials() {
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut world = World::new();
    let first = world.spawn(Camera::pbr_3d()).id();
    let mesh = quad(Vec2::splat(0.3));
    let texel = rgba_texel([255, 0, 0, 255]);
    let mut material = array_material();
    material
        .set_custom_image_array(4, vec![texel.clone(), texel])
        .unwrap();
    for x in [-0.5, 0.5] {
        world.spawn((
            mesh.clone(),
            material.clone(),
            Transform::from_translation(Vec3::new(x, 0.0, -3.0)),
        ));
    }
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, first, Mat4::IDENTITY)]);
    for frame in 0..6 {
        let (_, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let target = nara_render_core::RenderFrameTarget::Image(image);
        assert_eq!(report.world_instances(target), 2);
        assert_eq!(
            report.draw_calls(target),
            2,
            "one depth draw and one instanced color draw"
        );
        wait_for_submission(&gpu, report.submission);
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        assert_eq!(
            pass.target_captures
                .active()
                .draws
                .view(packet.views()[0].id)
                .unwrap()
                .opaque()
                .len(),
            1
        );
        let device = pass.gpu.as_ref().unwrap();
        assert_eq!(
            device.pipelines.creations.get(),
            2,
            "one requested color output and one shared tier depth pipeline"
        );
        assert_eq!(device.custom_bindings.creations, 1, "frame {frame}");
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_pending_validation_promotes_the_latest_parameters_on_both_entities() {
    use crate::material::MaterialParameters;

    #[derive(MaterialParameters)]
    struct Parameters {
        #[material(id = "surface.gain")]
        gain: f32,
    }

    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let options = Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        ..Default::default()
    };
    let last_good = ShaderMaterial3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(1.0, 0.0, 0.0); }",
        options,
    )
    .unwrap();
    let mut candidate = ShaderMaterial3d::from_parameters_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, material_parameters.gain, 0.0); }",
        &Parameters { gain: 0.0 },
        options,
    )
    .unwrap();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let mesh = quad(Vec2::splat(0.3));
    let entities = [-0.5, 0.5].map(|position| {
        world
            .spawn((
                mesh.clone(),
                last_good.clone(),
                Transform::from_translation(Vec3::new(position, 0.0, -3.0)),
            ))
            .id()
    });
    propagate_scene(&mut world);
    let second = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut views = ExtractedViews::default();
    for target in [image, second] {
        views.push(full_view(target, camera, Mat4::IDENTITY));
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame, expected| {
        let mut builder = RenderFrameBuilder::new(generation, frame, &views);
        builder.add_image(image);
        builder.add_image(second);
        let frame = builder.build().unwrap();
        let output = renderer.render_frame(world, &frame, &[]).unwrap();
        assert_eq!(output.images.len(), 2);
        for (target, image) in output.images {
            let pixels = readback.read(&gpu, &image);
            for column in [8, 24] {
                assert_srgb(
                    raster_pixel(&pixels, target.extent(), column, 16),
                    expected,
                    2,
                );
            }
        }
        renderer.check_errors().unwrap();
        renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .gpu
            .as_ref()
            .unwrap()
            .pipelines
            .creations
            .get()
    };
    let initial_count = render(&mut renderer, &world, 0, Vec3::X);
    let ready = Arc::new(AtomicBool::new(false));
    let completion = Arc::clone(&ready);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    pass.device_data(&gpu).unwrap().pipelines.test_validation =
        Some(Box::pin(poll_fn(move |_| {
            if completion.load(Ordering::Relaxed) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })));
    for (frame, gain, complete) in [(1, 0.25, false), (2, 0.5, false), (3, 0.75, true)] {
        ready.store(complete, Ordering::Relaxed);
        // Switch output demand while validation is pending and again on promotion.
        world.entity_mut(camera).insert(crate::MotionVectors3d {
            enabled: frame == 2,
        });
        candidate.set_parameters(&Parameters { gain }).unwrap();
        for entity in entities {
            world.entity_mut(entity).insert(candidate.clone());
        }
        let expected = if complete { Vec3::Y * gain } else { Vec3::X };
        assert_eq!(
            render(&mut renderer, &world, frame, expected),
            initial_count + if frame == 1 { 1 } else { 2 }
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn new_live_material_entities_wait_for_reloaded_pass_variants() {
    use std::time::{Duration, Instant};

    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let handle = allocate_anonymous_handle().unwrap();
    let shader = |color| {
        Shader3dAsset::from_compiled(
            compile_material_3d(
                &format!(
                    "fn lighting_custom(input: LightingCustomInput) -> vec3f {{ return {color}; }}"
                ),
                None,
                Material3dOptions {
                    tier: MaterialLayoutTier::UnlitCustom,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    };
    let mut assets = Assets::default();
    for color in ["vec3f(1.0, 0.0, 0.0)", "vec3f(0.0, 0.0, 1.0)"] {
        assets.insert(handle, shader(color));
    }
    let after = ShaderMaterial3d::from_live_asset(handle, &assets).unwrap();
    world.insert_resource(assets);
    for (translation, scale) in [(-0.5, 1.0), (0.5, -1.0)] {
        let entity = spawn_quad(
            &mut world,
            Vec2::splat(0.3),
            Vec3::new(translation, 0.0, -3.0),
            unlit(Color::WHITE, AlphaMode::Opaque),
        );
        world.entity_mut(entity).insert(after.clone());
        world.get_mut::<Transform>(entity).unwrap().scale.x = scale;
    }
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let draw = |renderer: &mut Renderer| {
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let pixels = readback.read(&gpu, &output);
        renderer.check_errors().unwrap();
        [8, 24].map(|x| raster_pixel(&pixels, image.extent(), x, 16))
    };
    let fallback = draw(&mut renderer);
    for pixel in fallback {
        assert_srgb(pixel, Vec3::ONE, 2);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pixels = draw(&mut renderer);
        if pixels.iter().all(|pixel| pixel[2] > 250 && pixel[0] < 3) {
            for pixel in pixels {
                assert_srgb(pixel, Vec3::Z, 2);
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "reloaded pass variants did not promote"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn live_material_math_reload_reuses_the_prepared_uniform_without_gpu_buffer_work() {
    use std::time::{Duration, Instant};

    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
    let mut renderer = renderer(&gpu, pass);
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::splat(0.6),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Opaque),
    );
    let handle = allocate_anonymous_handle().unwrap();
    let options = Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        ..Default::default()
    };
    let shader = |channels| {
        Shader3dAsset::from_compiled(
            compile_material_3d(
                &format!(
                    "struct MaterialParameters {{ color: vec4f }};
                     @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
                     fn lighting_custom(input: LightingCustomInput) -> vec3f {{
                         return material_parameters.color.{channels};
                     }}"
                ),
                None,
                options,
            )
            .unwrap(),
        )
    };
    let mut assets = Assets::default();
    assets.insert(handle, shader("xyz"));
    let mut material = ShaderMaterial3d::from_live_asset(handle, &assets).unwrap();
    material
        .set_uniform_bytes(bytemuck::bytes_of(&[1.0f32, 0.0, 0.0, 1.0]))
        .unwrap();
    world.insert_resource(assets);
    world.entity_mut(entity).insert(material);
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let draw = |renderer: &mut Renderer, world: &World| {
        let (output, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, packet.clone()))
            .unwrap();
        let pixels = readback.read(&gpu, &output);
        renderer.check_errors().unwrap();
        let pipelines = &renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .gpu
            .as_ref()
            .unwrap()
            .pipelines;
        let resources = std::ptr::from_ref(
            pipelines
                .selected_resources((entity, crate::gpu::instances::MaterialVariantKey::Ecs))
                .unwrap(),
        );
        (
            raster_pixel(&pixels, image.extent(), 16, 16),
            resources,
            report.work,
        )
    };

    let (red, original, _) = draw(&mut renderer, &world);
    let before_reload = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .frame_pso_stats();
    assert_srgb(red, Vec3::X, 2);
    world
        .resource_mut::<Assets<Shader3dAsset>>()
        .insert(handle, shader("zyx"));
    let (pending_pixel, pending_resources, pending_work) = draw(&mut renderer, &world);
    assert_eq!(pending_pixel, red);
    assert_eq!(pending_resources, original);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    assert!(pass.gpu.as_ref().unwrap().pipelines.replacement_pending());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (pixel, resources, work) = draw(&mut renderer, &world);
        if pixel != red {
            assert_srgb(pixel, Vec3::Z, 2);
            let after = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap()
                .frame_pso_stats();
            let mesh = &after.epoch["mesh"];
            assert!(mesh.attempts > before_reload.epoch["mesh"].attempts);
            assert_eq!(mesh.attempts, mesh.validated);
            assert!(mesh.compile_ns > before_reload.epoch["mesh"].compile_ns);
            assert_eq!(resources, original);
            assert_eq!(work.created_buffer_calls, pending_work.created_buffer_calls);
            assert_eq!(
                work.issued_buffer_write_calls,
                pending_work.issued_buffer_write_calls
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "shader math replacement did not promote"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_candidate_waits_for_bc_array_upload_and_keeps_last_good_on_resource_rejection() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_render_core::gpu::GpuDeviceErrors;
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    struct SharedErrors;
    impl GpuDeviceErrors for SharedErrors {
        fn observe_error(&self, _: &mut u64) -> Option<String> {
            None
        }
        fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
    }

    let owner = request_gpu();
    let request = owner
        .adapter()
        .request_device(&wgpu::DeviceDescriptor::default());
    let Poll::Ready(Ok((device, queue))) =
        pin!(request).poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("the native adapter must provide a device without BC compression");
    };
    let gpu = GpuContext::from_shared(
        owner.instance().clone(),
        owner.adapter().clone(),
        device,
        queue,
        Arc::new(SharedErrors),
    );
    assert!(
        !gpu.device()
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    );
    let validation = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(nara_render_core::gpu::RenderMemoryBudget {
        staging_bytes_per_frame: Some(4 * 1024 * 1024),
        ..Default::default()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    let green = rgba_texel([0, 255, 0, 255]);
    let mut good = array_material();
    good.set_custom_image_array(4, vec![green.clone(), green])
        .unwrap();
    let entity = world
        .spawn((
            quad(Vec2::splat(0.75)),
            good.clone(),
            Transform::from_translation(Vec3::NEG_Z * 3.0),
        ))
        .id();
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let extent = ImageExtent::new(2048, 2048);
    let blocks = vec![[255u8, 255, 0, 0, 0, 0, 0, 0]; (2048 / 4) * (2048 / 4)];
    let layer = ImageAsset::new(
        extent,
        ImageFormat::Bc4,
        ImageColorSpace::Linear,
        bytemuck::cast_slice(&blocks).to_vec(),
    )
    .unwrap();
    let mut staged = good.clone();
    staged
        .set_custom_image_array(4, vec![layer.clone(), layer])
        .unwrap();
    // A first-frame upload has no active group to retain. Exercise the exact fallback
    // on a separate renderer so its staging cache cannot satisfy the reload test below.
    {
        let mut first_pass = Gpu3dPass::default();
        first_pass.set_pso_manifest_with_shaders(PsoManifest::new([stock()]).unwrap(), []);
        let mut first = super::renderer(&gpu, first_pass);
        world.entity_mut(entity).insert(staged.clone());
        for ready in [false, true] {
            let (output, _) = first
                .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
                .unwrap();
            let pixels = readback.read(&gpu, &output);
            let pass = first
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap();
            let stats = pass.frame_pso_stats();
            assert_eq!(stats.stock_draw_misses, 0);
            assert_eq!(stats.unexpected_fallback_draws, 0);
            assert_eq!(
                pass.gpu
                    .as_ref()
                    .unwrap()
                    .pipelines
                    .selected_resources((entity, crate::gpu::instances::MaterialVariantKey::Ecs))
                    .is_some(),
                ready
            );
            assert!(pass.material_pipeline_error(entity).is_none());
            if ready {
                assert_srgb(raster_pixel(&pixels, image.extent(), 16, 16), Vec3::X, 2);
            } else {
                assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
                let report = pass.startup_prewarm_report().unwrap();
                assert_eq!(report.resident, report.planned);
                let mesh = &stats.frame["mesh"];
                assert_eq!((mesh.attempts, mesh.validated), (2, 2));
                let pixel = raster_pixel(&pixels, image.extent(), 16, 16);
                assert_srgb(pixel, Vec3::ONE, 2);
            }
        }
    }
    let mut rejected = good.clone();
    rejected
        .set_custom_image_array(
            4,
            vec![
                rgba_texel([0, 0, 255, 255]);
                gpu.device().limits().max_texture_array_layers as usize + 1
            ],
        )
        .unwrap();
    for (requested, expected, rejection) in [
        (good, Vec3::Y, false),
        (staged.clone(), Vec3::Y, false),
        (staged, Vec3::X, false),
        (rejected, Vec3::X, true),
    ] {
        world.entity_mut(entity).insert(requested);
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let pixels = readback.read(&gpu, &output);
        assert_srgb(raster_pixel(&pixels, image.extent(), 16, 16), expected, 2);
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        let error = pass.material_pipeline_error(entity);
        assert_eq!(error.is_some(), rejection, "{error:?}");
        if rejection {
            assert!(matches!(
                error,
                Some(WgpuRenderError::Capacity("sampled image array layers"))
            ));
        }
    }
    assert!(matches!(
        pin!(validation.pop()).poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(None)
    ));
}

#[cfg(feature = "shader-reflect")]
fn rgba_texel(bytes: [u8; 4]) -> nara_asset::image::ImageAsset {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        bytes.to_vec(),
    )
    .unwrap()
}

#[cfg(feature = "shader-reflect")]
fn array_material() -> ShaderMaterial3d {
    let mut material = ShaderMaterial3d::from_wgsl_with_options(
        r#"
@group(3) @binding(4) var layers: texture_2d_array<f32>;
@group(3) @binding(5) var layer_sampler: sampler;
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return textureSampleLevel(layers, layer_sampler, input.uv0, 0, 0.0).rgb;
}
"#,
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            ..Default::default()
        },
    )
    .unwrap();
    material
        .set_custom_sampler(5, nara_asset::image::SamplerDescriptor::NEAREST_CLAMP)
        .unwrap();
    material
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn startup_prewarm_reserves_all_custom_depth_keys_across_msaa_demands() {
    use nara_asset::{NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource};
    let gpu = request_gpu();
    let mut pass = Gpu3dPass::default();
    let mut shaders = std::collections::HashMap::new();
    let mut rows = Vec::new();
    for i in 1..=4 {
        let reference =
            AssetProductRef::primary(format!("77777777-0000-4000-a000-{i:012}").parse().unwrap());
        let source = format!("fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {{
            return VertexDisplacement(vec3f(0.0, 0.0, 0.0{i}), input.world_normal, input.world_tangent); }}");
        let shader = compile_material_3d(&source, None, Default::default()).unwrap();
        rows.push(PsoManifestEntry {
            custom_shader: Some(reference),
            shader_digest: Some(shader.digest()),
            passes: PsoPassMask::DEPTH,
            ..stock()
        });
        shaders.insert(reference, Shader3dAsset::from_compiled(shader));
    }
    let manifest = PsoManifest::new(rows).unwrap();
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
        .with_product_overrides(
            shaders.iter().map(|(&id, shader)| {
                (id, NpakEntryKind::Shader3d, shader.encode_cooked().unwrap())
            }),
            None,
        );
    pass.set_pso_manifest(manifest.clone(), &source);
    let format = wgpu::TextureFormat::Rgba16Float;
    let variants = (0..8).map(|i| crate::gpu::PsoPrewarmDemand {
        reflected: i & 1 != 0,
        dithered: i & 2 != 0,
        has_aux: i & 4 != 0,
        ..Default::default()
    });
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        for view in variants.clone() {
            for &row in manifest.entries() {
                pass.startup_prewarm
                    .as_ref()
                    .unwrap()
                    .plan(format, samples, view, row.into());
            }
        }
        pass.prewarm_incremental(&gpu).unwrap();
    }
    pass.prewarm_incremental(&gpu).unwrap();
    let prewarm = pass.startup_prewarm.as_ref().unwrap();
    assert_eq!(prewarm.runs, 2);
    assert_eq!(
        prewarm.rows_processed, 64,
        "only the second MSAA demand is new"
    );
    let target = PsoPrewarmTarget {
        color_formats: vec![format],
        sample_counts: vec![MsaaSamples::Off, MsaaSamples::X4],
    };
    for demand in variants {
        let report = pass
            .prewarm_pso_view(&gpu, &manifest, &target, Some(demand), |id| {
                shaders.get(&id)
            })
            .unwrap();
        assert_eq!(report.resident, report.planned, "{report:?}");
        assert_eq!(
            (
                report.compiled,
                report.cache_hits,
                report.pending,
                report.failed
            ),
            (0, 8, 0, 0)
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn exact_prewarm_promoted_full_lighting_uses_lean_depth_and_shadow() {
    let gpu = request_gpu();
    let (manifest, shader) = custom_inventory();
    let manifest = PsoManifest::new([PsoManifestEntry {
        passes: PsoPassMask::MESH | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
        ..manifest.entries()[0]
    }])
    .unwrap();
    let mut pass = Gpu3dPass::default();
    let target = PsoPrewarmTarget {
        sample_counts: vec![MsaaSamples::Off],
        ..targets()
    };
    let report = pass
        .prewarm_pso_view(&gpu, &manifest, &target, Some(target.view()), |_| {
            Some(&shader)
        })
        .unwrap();
    assert_eq!(report.resident, report.planned, "{report:?}");
    assert_eq!((report.failed, report.pending), (0, 0));
    assert_eq!(pass.stock_draw_pipeline_misses(), 0);
    let mut world = scene_world();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let camera = world
        .spawn(Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    msaa: MsaaSamples::Off,
                    ..Default::default()
                },
            ),

            ..Camera::pbr_3d()
        })
        .id();
    let entity = spawn_quad(
        &mut world,
        Vec2::splat(0.6),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    world
        .entity_mut(entity)
        .insert(ShaderMaterial3d::from_cooked(&shader));
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut renderer = renderer(&gpu, pass);
    renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let pipelines = &mut pass.gpu.as_mut().unwrap().pipelines;
    assert!(
        pipelines
            .selected_resources((entity, crate::gpu::instances::MaterialVariantKey::Ecs))
            .is_some()
    );
    let key = crate::gpu::pipeline::MeshPipeline::for_draw(
        &pass.scene.instances.draws[0],
        PsoAlphaMode::Opaque,
    );
    let before = pipelines.creations.get();
    for kind in [
        crate::gpu::pipeline::PassPipeline::Depth(key, MsaaSamples::Off, false),
        crate::gpu::pipeline::PassPipeline::Shadow(key),
    ] {
        let prepared = pipelines
            .draw(
                kind,
                (entity, crate::gpu::instances::MaterialVariantKey::Ecs),
                (MaterialLayoutTier::FullPbr, true, false),
                1,
            )
            .unwrap();
        assert_eq!(prepared.tier, MaterialLayoutTier::LeanPbr);
    }
    assert_eq!(pipelines.creations.get(), before);
    assert_eq!(pass.stock_draw_pipeline_misses(), 0);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn step_startup_prewarm_slices_queue_and_skips_cache_hits() {
    use nara_asset::{NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource};

    let gpu = request_gpu();
    let (custom_manifest, shader) = custom_inventory();
    let custom_ref = custom_manifest.entries()[0].custom_shader.unwrap();
    let stock_row = PsoManifestEntry {
        passes: PsoPassMask::MESH | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
        ..stock()
    };
    let custom_row = PsoManifestEntry {
        passes: PsoPassMask::MESH | PsoPassMask::DEPTH,
        ..custom_manifest.entries()[0]
    };
    let manifest = PsoManifest::new([stock_row, custom_row]).unwrap();
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
        .with_product_overrides(
            [(
                custom_ref,
                NpakEntryKind::Shader3d,
                shader.encode_cooked().unwrap(),
            )],
            None,
        );
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest(manifest.clone(), &source);
    let format = wgpu::TextureFormat::Rgba16Float;
    let demand = crate::gpu::PsoPrewarmDemand::default();
    for row in [stock_row, custom_row] {
        pass.startup_prewarm
            .as_ref()
            .unwrap()
            .plan(format, MsaaSamples::Off, demand, row.into());
    }
    let zero = pass.step_startup_prewarm(&gpu, Some(0)).unwrap().unwrap();
    assert_eq!(
        (zero.dispatched, zero.resident, zero.queued),
        (0, 0, zero.planned)
    );
    assert!(pass.gpu.as_ref().unwrap().gtao.is_none());
    let mut steps = Vec::new();
    while let Some(progress) = pass.step_startup_prewarm(&gpu, Some(1)).unwrap() {
        steps.push(progress);
        assert!(
            steps.len() <= 32,
            "unexpectedly many prewarm steps: {steps:?}"
        );
    }
    assert!(steps.len() >= 3, "expected multiple slices, got {steps:?}");
    let total = steps[0].planned;
    assert!(total >= steps.len());
    for pair in steps.windows(2) {
        assert!(
            pair[0].resident < pair[1].resident,
            "progress must advance: {steps:?}"
        );
        assert_eq!(pair[0].planned, total);
        assert_eq!(pair[0].resident + pair[0].pending, total);
    }
    assert_eq!(steps.last().unwrap().resident, total);
    assert_eq!(steps.last().unwrap().compiled, total);
    assert_eq!(pass.step_startup_prewarm(&gpu, Some(1)).unwrap(), None);
    let prewarm = pass.startup_prewarm.as_ref().unwrap();
    assert_eq!(prewarm.runs, 1);
    assert_eq!(prewarm.rows_processed, 2);
    // Re-installing the manifest with the same warm cache re-enqueues without consuming compile budget.
    let before = pass.gpu.as_ref().unwrap().pipelines.creations.get();
    pass.set_pso_manifest(manifest, &source);
    for row in [stock_row, custom_row] {
        pass.startup_prewarm
            .as_ref()
            .unwrap()
            .plan(format, MsaaSamples::Off, demand, row.into());
    }
    let warm = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
    assert_eq!(warm.resident, warm.planned, "{warm:?}");
    assert_eq!(
        (warm.resident, warm.cache_hits, warm.compiled),
        (total, total, 0)
    );
    assert_eq!(pass.gpu.as_ref().unwrap().pipelines.creations.get(), before);
}

#[test]
#[cfg(feature = "shader-reflect")]
fn set_pso_manifest_with_shaders_resolves_matching_digest_only() {
    let (manifest, shader) = custom_inventory();
    let custom_ref = manifest.entries()[0].custom_shader.unwrap();
    let unknown_ref = nara_asset::AssetProductRef::named(
        "ca6d2c60-9337-4da3-9fec-e65bb7c43824".parse().unwrap(),
        "other",
    )
    .unwrap();
    let mut mismatched = manifest.entries()[0];
    mismatched.shader_digest = Some([0xAB; 32]);
    let mismatched_manifest = PsoManifest::new([mismatched]).unwrap();

    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(
        manifest,
        [(custom_ref, shader.clone()), (unknown_ref, shader.clone())],
    );
    assert_eq!(
        pass.startup_prewarm.as_ref().unwrap().shader_counts(),
        (1, 0)
    );

    pass.set_pso_manifest_with_shaders(mismatched_manifest, [(custom_ref, shader)]);
    assert_eq!(
        pass.startup_prewarm.as_ref().unwrap().shader_counts(),
        (0, 0)
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn material_shader_prewarm_compiles_resident_nm3s_once() {
    use nara_asset::{NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource};
    let bytes = include_bytes!("../../../fixtures/tint.nm3s");
    let shader = Shader3dAsset::from_cooked(bytes).unwrap();
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    let row = PsoManifestEntry {
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
        ..stock()
    };
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
        .with_product_overrides([(reference, NpakEntryKind::Shader3d, bytes.to_vec())], None);
    let gpu = request_gpu();
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest(PsoManifest::new([row]).unwrap(), &source);
    pass.startup_prewarm.as_ref().unwrap().plan(
        wgpu::TextureFormat::Rgba16Float,
        MsaaSamples::Off,
        Default::default(),
        row.into(),
    );
    pass.prewarm_incremental(&gpu).unwrap();
    assert_eq!(
        pass.startup_prewarm.as_ref().unwrap().shader_counts(),
        (1, 0)
    );
    let compiled = pass.gpu.as_ref().unwrap().pipelines.creations.get();
    // The resolved mesh only needs its custom pipeline.
    assert_eq!(compiled, 1);
    pass.prewarm_incremental(&gpu).unwrap();
    assert_eq!(
        pass.gpu.as_ref().unwrap().pipelines.creations.get(),
        compiled
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_digest_prewarm_reuses_either_alias_for_cold_and_warm_views() {
    let gpu = request_gpu();
    let shader = Shader3dAsset::from_cooked(include_bytes!("../../../fixtures/tint.nm3s")).unwrap();
    let aliases = ["first", "second"].map(|name| {
        AssetProductRef::named(
            "77777777-0000-4000-a000-000000000001".parse().unwrap(),
            name,
        )
        .unwrap()
    });
    let manifest = PsoManifest::new(aliases.map(|reference| PsoManifestEntry {
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
        ..stock()
    }))
    .unwrap();
    let target = PsoPrewarmTarget {
        sample_counts: vec![MsaaSamples::Off],
        ..targets()
    };
    for available in aliases {
        let mut pass = Gpu3dPass::default();
        for hits in [0, 1] {
            let report = pass
                .prewarm_pso_view(&gpu, &manifest, &target, Some(target.view()), |id| {
                    (id == available).then_some(&shader)
                })
                .unwrap();
            assert_eq!(
                report,
                PsoPrewarmReport {
                    planned: 1,
                    resident: 1,
                    cache_hits: hits,
                    compiled: 1 - hits,
                    elapsed_ms: report.elapsed_ms,
                    ..Default::default()
                }
            );
        }
        pass.set_pso_manifest_with_shaders(manifest.clone(), [(available, shader.clone())]);
        pass.startup_prewarm.as_ref().unwrap().plan(
            target.color_formats[0],
            MsaaSamples::Off,
            target.view(),
            manifest.entries()[0].into(),
        );
        let report = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
        assert_eq!(
            report,
            PsoPrewarmReport {
                planned: 1,
                resident: 1,
                cache_hits: 1,
                settled: 1,
                elapsed_ms: report.elapsed_ms,
                ..Default::default()
            }
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn startup_shader_prewarm_separates_permanent_failures_from_unsupported() {
    use nara_asset::{NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource};
    let gpu = request_gpu();
    let bytes = include_bytes!("../../../fixtures/tint.nm3s");
    let shader = Shader3dAsset::from_cooked(bytes).unwrap();
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    for case in [
        "corrupt",
        "mismatch",
        "backend",
        "preloaded mismatch",
        "unsupported",
    ] {
        let row = PsoManifestEntry {
            custom_shader: Some(reference),
            shader_digest: Some(if case.contains("mismatch") {
                [0xAB; 32]
            } else {
                shader.compiled().digest()
            }),
            passes: PsoPassMask::MESH,
            ..stock()
        };
        let manifest = PsoManifest::new([row]).unwrap();
        let mut pass = Gpu3dPass::default();
        let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default());
        match case {
            "unsupported" => pass.set_pso_manifest_with_shaders(manifest, []),
            "preloaded mismatch" => {
                pass.set_pso_manifest_with_shaders(manifest, [(reference, shader.clone())])
            }
            "backend" => pass.set_pso_manifest(manifest, &source),
            _ => {
                let payload = if case == "corrupt" {
                    vec![1, 2, 3]
                } else {
                    bytes.to_vec()
                };
                let source = source
                    .with_product_overrides([(reference, NpakEntryKind::Shader3d, payload)], None);
                pass.set_pso_manifest(manifest, &source);
            }
        }
        pass.startup_prewarm.as_ref().unwrap().plan(
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            Default::default(),
            row.into(),
        );
        let report = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
        assert_eq!(
            report,
            PsoPrewarmReport {
                planned: 2,
                resident: 1,
                compiled: 1,
                failed: usize::from(case != "unsupported"),
                dispatched: 1,
                settled: 1,
                unsupported: usize::from(case == "unsupported"),
                elapsed_ms: report.elapsed_ms,
                ..Default::default()
            },
            "{case}"
        );
        assert_eq!(
            pass.startup_prewarm.as_ref().unwrap().shader_counts(),
            (0, 0)
        );
        assert_eq!(pass.step_startup_prewarm(&gpu, Some(1)).unwrap(), None);
        assert_eq!(pass.startup_prewarm_report(), Some(report));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn startup_critical_rtt_is_isolated_from_background_lazy_and_rebuilt_per_gpu_epoch() {
    let row = PsoManifestEntry {
        passes: PsoPassMask::MESH,
        ..stock()
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([row]).unwrap(), []);
    let format = wgpu::TextureFormat::Rgba16Float;
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        pass.startup_prewarm.as_ref().unwrap().plan(
            format,
            samples,
            Default::default(),
            row.into(),
        );
        pass.queue_background_pso_view(
            format,
            samples,
            crate::gpu::PsoPrewarmDemand::default().fog(true),
        );
    }
    for _ in 0..2 {
        let gpu = request_gpu();
        pass.device_data(&gpu).unwrap();
        let total = SAMPLE_MODES.len() * lean_mesh_layouts(&pass);
        let critical = pass
            .step_startup_prewarm(&gpu, Some(total))
            .unwrap()
            .unwrap();
        assert_eq!(
            (critical.planned, critical.compiled, critical.blocking),
            (total, total, 0)
        );
        pass.prewarm_incremental(&gpu).unwrap();
        assert_eq!(pass.gpu.as_ref().unwrap().pipelines.creations.get(), total);
        for compiled in 1..=total {
            let lazy = pass.step_background_prewarm(&gpu, 1).unwrap().unwrap();
            assert_eq!(
                (lazy.compiled, lazy.queued, lazy.blocking),
                (compiled, total - compiled, 0)
            );
            pass.prewarm_incremental(&gpu).unwrap();
            assert_eq!(
                pass.gpu.as_ref().unwrap().pipelines.creations.get(),
                total + compiled
            );
            assert_eq!(pass.startup_prewarm_report(), Some(critical));
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn gpu_epoch_change_rebuilds_required_inventory_during_async_prewarm() {
    let (manifest, shader) = custom_inventory();
    let row = manifest.entries()[0];
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(manifest, [(row.custom_shader.unwrap(), shader)]);
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        pass.queue_startup_pso_material(
            wgpu::TextureFormat::Rgba16Float,
            samples,
            Default::default(),
            row,
        );
    }
    let first = request_gpu();
    pass.device_data(&first).unwrap().pipelines.test_validation =
        Some(Box::pin(std::future::pending()));
    let old = pass.step_startup_prewarm(&first, Some(2)).unwrap().unwrap();
    assert_eq!((old.validating, old.resident, old.blocking), (1, 1, 1));

    // Neither the resident key nor the unfinished validation belongs to the new device.
    let next = request_gpu();
    let delta = pass.step_startup_prewarm(&next, Some(1)).unwrap().unwrap();
    assert_eq!((delta.compiled, delta.queued, delta.validating), (1, 1, 0));
    let ready = pass.step_startup_prewarm(&next, Some(1)).unwrap().unwrap();
    assert_eq!((ready.planned, ready.compiled, ready.blocking), (2, 2, 0));
    assert_eq!(
        pass.device_data(&next).unwrap().pipelines.creations.get(),
        2
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn invalid_custom_without_last_good_prepares_fallback_after_async_validation() {
    let gpu = request_gpu();
    let (manifest, shader) = custom_inventory();
    let row = manifest.entries()[0];
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(manifest, [(row.custom_shader.unwrap(), shader)]);
    pass.startup_prewarm.as_ref().unwrap().plan(
        wgpu::TextureFormat::Rgba16Float,
        MsaaSamples::Off,
        Default::default(),
        row.into(),
    );
    let polls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&polls);
    pass.device_data(&gpu).unwrap().pipelines.test_validation =
        Some(Box::pin(poll_fn(move |_| {
            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                Poll::Pending
            } else {
                Poll::Ready(Err(WgpuRenderError::Validation(
                    "rejected candidate".into(),
                )))
            }
        })));
    for _ in 0..3 {
        let step = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
        assert_eq!((step.validating, step.resident, step.planned), (1, 0, 1));
    }
    assert_eq!(polls.load(Ordering::Relaxed), 1);
    pass.begin_frame(&World::new(), &[]);
    let rejected = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
    assert_eq!(
        (
            rejected.failed,
            rejected.queued,
            rejected.blocking,
            rejected.resident
        ),
        (1, 1, 1, 0)
    );
    let recovered = pass.step_startup_prewarm(&gpu, Some(1)).unwrap().unwrap();
    assert_eq!(
        (
            recovered.compiled,
            recovered.failed,
            recovered.blocking,
            recovered.planned
        ),
        (1, 1, 0, 2)
    );
    assert_eq!(polls.load(Ordering::Relaxed), 2);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn prewarm_lanes_suppress_duplicate_polls_but_honor_explicit_same_frame_wake() {
    let gpu = request_gpu();
    for background in [false, true] {
        let mut pass = Gpu3dPass::default();
        let (manifest, shader) = custom_inventory();
        let row = manifest.entries()[0];
        pass.set_pso_manifest_with_shaders(manifest, [(row.custom_shader.unwrap(), shader)]);
        let format = wgpu::TextureFormat::Rgba16Float;
        if background {
            pass.queue_background_pso_view(format, MsaaSamples::Off, Default::default());
        } else {
            pass.queue_startup_pso_material(format, MsaaSamples::Off, Default::default(), row);
        }
        let polls = Arc::new(AtomicUsize::new(0));
        let count = polls.clone();
        let waker = Arc::new(Mutex::new(None));
        let signal = waker.clone();
        pass.device_data(&gpu).unwrap().pipelines.test_validation =
            Some(Box::pin(poll_fn(move |cx| {
                if count.fetch_add(1, Ordering::Relaxed) == 0 {
                    *signal.lock().unwrap() = Some(cx.waker().clone());
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(()))
                }
            })));
        let mut step = || {
            if background {
                pass.step_background_prewarm(&gpu, 1)
            } else {
                pass.step_startup_prewarm(&gpu, Some(1))
            }
            .unwrap()
            .unwrap()
        };
        for _ in 0..3 {
            assert_eq!(step().validating, 1);
        }
        assert_eq!(polls.load(Ordering::Relaxed), 1);
        let registered = waker.lock().unwrap().take().unwrap();
        registered.wake();
        let done = step();
        assert_eq!(
            (
                done.resident,
                done.pending,
                done.compiled,
                polls.load(Ordering::Relaxed)
            ),
            (1, 0, 1, 2)
        );
        let stats = pass.frame_pso_stats();
        let mesh = &stats.epoch["mesh"];
        assert_eq!((mesh.attempts, mesh.validated, mesh.cache_hits), (1, 1, 0));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn prewarm_failed_depth_recovers_new_tier_without_warming_an_independent_ready_target() {
    let gpu = request_gpu();
    let shader = Shader3dAsset::from_compiled(compile_material_3d(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement { return VertexDisplacement(vec3f(0.1), input.world_normal, input.world_tangent); }",
        None, Default::default()).unwrap());
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000003".parse().unwrap());
    let depth = PsoManifestEntry {
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::DEPTH,
        ..stock()
    };
    let mesh = PsoManifestEntry {
        double_sided: true,
        passes: PsoPassMask::MESH,
        ..depth
    };
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(
        PsoManifest::new([mesh, depth]).unwrap(),
        [(reference, shader)],
    );
    let format = wgpu::TextureFormat::Rgba16Float;
    pass.queue_startup_pso_material(format, MsaaSamples::X4, Default::default(), mesh);
    let ready = pass.step_startup_prewarm(&gpu, None).unwrap().unwrap();
    assert_eq!(ready.compiled, 1);
    let released = Arc::new(AtomicBool::new(false));
    let signal = released.clone();
    pass.device_data(&gpu).unwrap().pipelines.test_validation =
        Some(Box::pin(poll_fn(move |_| {
            if signal.load(Ordering::Relaxed) {
                Poll::Ready(Err(WgpuRenderError::Validation("depth rejected".into())))
            } else {
                Poll::Pending
            }
        })));
    pass.queue_startup_pso_material(format, MsaaSamples::Off, Default::default(), depth);
    assert_eq!(
        pass.step_startup_prewarm(&gpu, None)
            .unwrap()
            .unwrap()
            .validating,
        1
    );
    released.store(true, Ordering::Relaxed);
    pass.begin_frame(&World::new(), &[]);
    let failed = pass.step_startup_prewarm(&gpu, None).unwrap().unwrap();
    assert_eq!((failed.queued, failed.failed, failed.resident), (1, 1, 1));
    let recovered = pass.step_startup_prewarm(&gpu, None).unwrap().unwrap();
    assert_eq!((recovered.compiled, recovered.failed), (2, 1));
    // Non-mesh specialization drops TIER2. The same rejected custom depth now
    // requires a different stock key for the second view.
    pass.queue_startup_pso_material(
        wgpu::TextureFormat::Rgba8Unorm,
        MsaaSamples::Off,
        crate::gpu::PsoPrewarmDemand::default().tier2(true),
        depth,
    );
    let expanded = pass.step_startup_prewarm(&gpu, None).unwrap().unwrap();
    assert_eq!(
        (
            expanded.planned,
            expanded.compiled,
            expanded.failed,
            expanded.blocking
        ),
        (4, 3, 1, 0)
    );
    let stats = pass.frame_pso_stats();
    assert_eq!(stats.epoch["mesh"].attempts, 1);
    assert_eq!(stats.epoch["depth"].attempts, 3);
    assert_eq!(stats.epoch["depth"].validated, 2);
    assert_eq!(stats.epoch["depth"].failed, 1);
    assert_eq!(stats.frame["depth"].attempts, 2);
    assert!(stats.epoch["depth"].compile_ns >= stats.epoch["depth"].longest_compile_ns);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_two_targets_sharing_one_shader_recover_only_the_rejected_entity() {
    let gpu = request_gpu();
    let (_, shader) = custom_inventory();
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
    // The lighting-only hook runs for mesh, not depth. Reject exactly one mesh key,
    // independent of target order, and verify its sibling still uses the shader.
    pass.device_data(&gpu).unwrap().pipelines.test_validation = Some(Box::pin(std::future::ready(
        Err(WgpuRenderError::Validation("one target".into())),
    )));
    let mut renderer = renderer(&gpu, pass);
    let mut world = World::new();
    world.insert_resource(crate::GpuDrivenConfig::new(crate::GpuDrivenMode::CpuDirect));
    let mut views = ExtractedViews::default();
    let mut entities = Vec::new();
    let images = SAMPLE_MODES.map(|samples| {
        let x = if samples == MsaaSamples::Off { 0. } else { 10. };
        let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
        let mut camera = Camera::pbr_3d();
        camera.pbr_mut().unwrap().msaa = samples;
        let camera = world.spawn(camera).id();
        views.push(full_view(
            image,
            camera,
            Mat4::from_translation(Vec3::X * x),
        ));
        entities.push(
            world
                .spawn((
                    quad(Vec2::ONE),
                    ShaderMaterial3d::from_cooked(&shader),
                    Transform::from_translation(Vec3::new(x, 0., -3.)),
                ))
                .id(),
        );
        image
    });
    propagate_scene(&mut world);
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
    );
    for image in images {
        builder.add_image(image);
    }
    let output = renderer
        .render_frame(&world, &builder.build().unwrap(), &[])
        .unwrap();
    assert_eq!(output.images.len(), 2);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    assert_eq!(
        entities
            .iter()
            .filter(|&&e| pass.material_pipeline_error(e).is_some())
            .count(),
        1
    );
    let stats = pass.frame_pso_stats();
    let mesh = &stats.epoch["mesh"];
    assert_eq!((mesh.attempts, mesh.validated, mesh.failed), (3, 2, 1));
    assert_eq!(pass.startup_prewarm.as_ref().unwrap().stock_mesh_count(), 1);
    assert_eq!(stats.stock_draw_misses, 0);
    assert!(stats.creations_by_pass.is_empty());
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn effect_only_prewarm_polls_without_dispatch_and_terminates() {
    use crate::{
        EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d,
        EffectPsoView3d, PsoPrewarmOutcome as Outcome,
    };
    struct Owner(bool);
    impl RenderFeature3d for Owner {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
        }
        fn pso_shader_fingerprint(&self) -> [u8; 32] {
            [7; 32]
        }
        fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
            let key = EffectPsoRecipeKey3d {
                owner: EffectPsoOwnerId("test_fx"),
                pass: EffectPsoPassKind::AfterTransparent,
                view: *view,
                variant: 0,
            };
            out.extend([key, key]);
        }
        fn prewarm_pso(
            &mut self,
            ctx: &EffectPsoContext3d<'_>,
            _: &EffectPsoRecipeKey3d,
        ) -> Outcome {
            assert!(ctx.scene_lighting_layout.is_some());
            assert_eq!(ctx.per_sample_shading, self.0);
            if ctx.allow_dispatch {
                Outcome::Pending
            } else {
                Outcome::Resident { cache_hit: false }
            }
        }
    }
    let gpu = request_gpu();
    let mut pass = Gpu3dPass::default();
    let manifest = PsoManifest::default();
    let before = pass.pso_shader_fingerprint(&manifest);
    pass.register_feature(Owner(
        gpu.adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
    ));
    assert_ne!(before, pass.pso_shader_fingerprint(&manifest));
    use nara_render_core::{ViewPipelineId, gpu::RenderPassRegistry};
    let mut registry = RenderPassRegistry::default();
    registry
        .register_view_pass(ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let mut world = World::new();
    world.insert_non_send(registry);
    let source = nara_asset::RuntimeAssetSource::from_memory(
        nara_asset::RuntimeAssetMode::Cooked,
        Default::default(),
    );
    for manifest in [None, Some(manifest)] {
        crate::configure_pso_prewarm(&mut world, manifest.clone(), &source).unwrap();
        let mut passes = world.get_non_send_mut::<RenderPassRegistry>().unwrap();
        let pass = passes
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap();
        let plan = |pass: &Gpu3dPass| {
            pass.plan_effects(wgpu::TextureFormat::Rgba16Float, MsaaSamples::Off, false)
        };
        plan(pass);
        let step = |pass: &mut Gpu3dPass, n| pass.step_startup_prewarm(&gpu, Some(n)).unwrap();
        assert_eq!(step(pass, 0).unwrap().queued, 1);
        assert_eq!(step(pass, 1).unwrap().validating, 1);
        assert!(
            nara_render_core::gpu::RenderViewPass::step_startup_prewarm(pass, &gpu, Some(0))
                .unwrap()
                .is_none()
        );
        assert_eq!(pass.startup_prewarm_report().unwrap().resident, 1);
        plan(pass);
        assert_eq!(step(pass, 1), None);
        let stats = pass.frame_pso_stats();
        assert_eq!(
            stats.epoch["test_fx"].attempts,
            if manifest.is_some() { 2 } else { 1 }
        );
        assert_eq!(
            stats.epoch["test_fx"].validated,
            stats.epoch["test_fx"].attempts
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn startup_prewarm_auxiliary_recipes_charge_once_and_settle_in_slice() {
    use crate::gpu::{motion::Fullscreen, pso_delivery::Auxiliary};
    use nara_render_core::gpu::RenderViewPass;
    let gpu = request_gpu();
    let mut pass = Gpu3dPass::default();
    let format = wgpu::TextureFormat::Rgba16Float;
    let recipes = [
        Auxiliary::DepthResolve,
        Auxiliary::DepthClear,
        Auxiliary::OutlineClear,
        Auxiliary::Motion(Fullscreen::Surface),
        Auxiliary::Motion(Fullscreen::SurfaceMsaa),
        Auxiliary::Motion(Fullscreen::Resolve),
        Auxiliary::Motion(Fullscreen::Sky),
        Auxiliary::Normal,
        Auxiliary::Gtao(0),
        Auxiliary::Gtao(1),
        Auxiliary::Gtao(2),
        Auxiliary::Exposure(0),
        Auxiliary::Exposure(1),
        Auxiliary::Color(format, 4, None),
        Auxiliary::Color(format, 1, None),
        Auxiliary::Color(format, 4, Some(true)),
        Auxiliary::FeatureSurface(true, true),
    ];
    for cold in [true, false] {
        pass.set_pso_manifest_with_shaders(PsoManifest::default(), []);
        for recipe in recipes {
            pass.plan_step(recipe);
            pass.plan_step(recipe);
        }
        let mut steps = 0;
        loop {
            let progress = RenderViewPass::step_startup_prewarm(&mut pass, &gpu, Some(1)).unwrap();
            steps += 1;
            let report = pass.startup_prewarm_report().unwrap();
            assert!(report.dispatched <= 1);
            assert_eq!(progress.is_some(), report.blocking > 0);
            if progress.is_none() {
                assert_eq!(report.resident, recipes.len());
                assert_eq!(report.cache_hits, if cold { 0 } else { recipes.len() });
                break;
            }
            assert!(steps < recipes.len());
        }
        assert_eq!(steps, if cold { recipes.len() } else { 1 });
    }
}
