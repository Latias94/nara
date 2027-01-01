use super::*;

#[cfg(feature = "shader-reflect")]
#[derive(Component)]
struct Material([f32; 4]);

#[cfg(feature = "shader-reflect")]
impl FullscreenMaterial for Material {
    const STAGE: PostProcessStage = PostProcessStage::AfterBloom;
    const SHADER: FullscreenShader = FullscreenShader::Wgsl(SHADER);
    type Uniform = [f32; 4];

    fn uniform(&self) -> Self::Uniform {
        self.0
    }
}

const SHADER: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    struct Tint { color: vec4f };
    @group(0) @binding(2) var<uniform> tint: Tint;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        return textureLoad(source, vec2i(pixel.xy), 0) * tint.color;
    }
";

#[cfg(feature = "shader-reflect")]
#[test]
fn registration_uses_the_same_pass_and_stage_in_app_and_registry() {
    let mut app = App::new();
    app.register_fullscreen_material::<Material>().unwrap();
    let mut registry = RenderPassRegistry::default();
    registry.register_fullscreen_material::<Material>().unwrap();
    let expected = [(PassId(type_name::<Material>()), Material::STAGE)];
    for registry in [app.world().non_send::<RenderPassRegistry>(), &registry] {
        assert!(
            registry
                .post_processes()
                .map(|(_, id, stage, _, _)| (id, stage))
                .eq(expected)
        );
    }
    assert!(
        matches!(registry.register_fullscreen_material::<Material>(), Err(WgpuRenderError::Graph(nara_render_core::graph::GraphError::DuplicatePass(id))) if id == expected[0].0)
    );
    assert!(app.register_fullscreen_material::<Material>().is_err());
}

#[test]
fn typed_uniform_size_matches_the_reflected_binding() {
    let shader = PostProcessShaderAsset::from_wgsl(SHADER).unwrap();
    let mut contract = UniformContract {
        size: size_of::<[f32; 4]>(),
        layout: None,
    };
    assert!(contract.matches(shader.parameter_layout()));
    contract.size /= 2;
    assert!(!contract.matches(shader.parameter_layout()));
    contract.size = 0;
    assert!(!contract.matches(shader.parameter_layout()));
    assert!(contract.matches(None));
}

#[test]
fn uniform_fallback_requires_saved_bytes_for_the_active_layout() {
    let mut out = Vec::new();
    assert!(restore_saved_uniform(None, 0, &mut out));
    assert!(out.is_empty());
    assert!(!restore_saved_uniform(None, 16, &mut out));
    assert!(!restore_saved_uniform(Some(&[1; 8]), 16, &mut out));
    assert!(out.is_empty());
    assert!(restore_saved_uniform(Some(&[2; 16]), 16, &mut out));
    assert_eq!(out, [2; 16]);
}

#[cfg(not(target_family = "wasm"))]
fn material_view() -> (
    World,
    Handle<PostProcessShaderAsset>,
    ExtractedView,
    RenderFramePacket,
    PooledTextureDescriptor,
) {
    use nara_core::{Color, Mat4};
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        RenderTarget, ViewMapping3d, ViewportRect, build_image_render_frame_packet,
    };

    let mut world = World::new();
    let shader = nara_asset::allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
        .insert(shader, PostProcessShaderAsset::from_wgsl(SHADER).unwrap());
    let camera = world
        .spawn(CustomPostProcess::new(shader, PostProcessStage::AfterView))
        .id();
    let extent = Extent2d::new(4, 4).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        Default::default(),
        RenderTarget::Image(image.image()),
        viewport,
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let target = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
    (world, shader, view, frame, target)
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires wgpu/noop or a native WGPU adapter"]
fn incompatible_uniform_only_prepares_an_exact_size_fallback() {
    let gpu = if wgpu::Instance::enabled_backend_features().contains(wgpu::Backends::NOOP) {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap()
    } else {
        crate::test_support::gpu::shared_gpu(None)
    };
    let (mut world, shader, view, frame, target) = material_view();
    let mut pass = MaterialPass::custom(PostProcessStage::AfterView);
    let camera = view.camera_entity;
    let layout = PostProcessShaderAsset::from_wgsl(SHADER)
        .unwrap()
        .parameter_layout()
        .unwrap()
        .clone();
    world
        .get_mut::<CustomPostProcess>(camera)
        .unwrap()
        .parameters = Some(Parameters {
        layout: Arc::new(layout),
        bytes: Arc::from([1u8; 16]),
    });
    let invocation = || PostProcessInvocation {
        view: Some(&view),
        index: 0,
    };
    pass.begin_planning();
    assert!(
        pass.plan_view_with_gpu(&world, &frame, target, &gpu, invocation())
            .unwrap()
            .is_some()
    );
    world
        .get_mut::<CustomPostProcess>(camera)
        .unwrap()
        .clear_parameters();
    let key = pass.key(&view, ShaderSource::Asset(shader), 0);
    pass.prepare_view(&world, &frame, invocation());
    assert!(pass.prepared.is_empty());
    pass.programs
        .get_mut()
        .get_mut(&key)
        .unwrap()
        .active
        .as_mut()
        .unwrap()
        .last_uniform = Some(vec![2; 8]);
    pass.prepare_view(&world, &frame, invocation());
    assert!(pass.prepared.is_empty());
    pass.programs
        .get_mut()
        .get_mut(&key)
        .unwrap()
        .active
        .as_mut()
        .unwrap()
        .last_uniform = Some(vec![3; 16]);
    pass.prepare_view(&world, &frame, invocation());
    assert_eq!(
        pass.prepared[&(frame.logical_target(), view.id, 0)].1,
        [3; 16]
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn failed_plans_age_without_recording_and_have_a_hard_capacity() {
    let gpu = crate::test_support::gpu::shared_gpu(Some(if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }));
    let (mut world, shader, mut view, frame, target) = material_view();
    let mut pass = MaterialPass::custom(PostProcessStage::AfterView);
    let camera = view.camera_entity;
    let fail = |pass: &MaterialPass, view: &mut ExtractedView| {
        view.id = RenderViewId::try_acquire().unwrap();
        pass.plan_view_with_gpu(
            &world,
            &frame,
            target,
            &gpu,
            PostProcessInvocation {
                view: Some(view),
                index: 0,
            },
        )
        .unwrap_err()
    };
    for _ in 0..(MAX_MATERIAL_PROGRAMS + 8) {
        pass.begin_planning();
        assert!(matches!(
            fail(&pass, &mut view),
            WgpuRenderError::Validation(_)
        ));
        assert!(pass.programs.borrow().len() as u64 <= PIPELINE_GRACE_FRAMES + 1);
    }
    pass.begin_planning();
    for _ in 0..MAX_MATERIAL_PROGRAMS {
        assert!(matches!(
            fail(&pass, &mut view),
            WgpuRenderError::Validation(_)
        ));
    }
    assert!(matches!(
        fail(&pass, &mut view),
        WgpuRenderError::Capacity(_)
    ));
    assert_eq!(pass.programs.borrow().len(), MAX_MATERIAL_PROGRAMS);

    #[derive(Component)]
    struct AssetTint(Handle<PostProcessShaderAsset>);
    impl FullscreenMaterial for AssetTint {
        const STAGE: PostProcessStage = PostProcessStage::AfterView;
        const SHADER: FullscreenShader = FullscreenShader::Asset;
        type Uniform = [f32; 4];
        fn uniform(&self) -> Self::Uniform {
            [1.; 4]
        }
        fn shader_asset(&self) -> Option<Handle<PostProcessShaderAsset>> {
            Some(self.0)
        }
    }
    let mut typed = MaterialPass::typed::<AssetTint>().unwrap();
    world.entity_mut(camera).insert(AssetTint(shader));
    let plan = |pass: &MaterialPass, world: &World, view: &ExtractedView| {
        pass.plan_view_with_gpu(
            world,
            &frame,
            target,
            &gpu,
            PostProcessInvocation {
                view: Some(view),
                index: 0,
            },
        )
        .unwrap()
    };
    typed.begin_planning();
    for _ in 0..MAX_MATERIAL_PROGRAMS {
        view.id = RenderViewId::try_acquire().unwrap();
        assert!(plan(&typed, &world, &view).is_some());
    }
    assert_eq!(typed.compiled.borrow().len(), 1);
    // A binding panic poisons both the active invocation and the shared cache.
    // Retry with the same view, shader, device and format, then reuse the repair.
    let key = typed.key(&view, ShaderSource::Asset(shader), 0);
    let program = |pass: &MaterialPass, key| {
        pass.programs.borrow()[&key]
            .active
            .as_ref()
            .unwrap()
            .program
            .clone()
    };
    let poisoned = program(&typed, key);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = poisoned.gpu.lock().unwrap();
            panic!("injected binding failure");
        }))
        .is_err()
    );
    typed.begin_planning();
    assert!(typed.compiled.borrow().is_empty());
    assert!(typed.programs.borrow().is_empty());
    assert!(plan(&typed, &world, &view).is_some());
    let fresh = program(&typed, key);
    assert!(!Arc::ptr_eq(&poisoned, &fresh));
    assert!(fresh.gpu.lock().unwrap().pipeline.is_some());
    assert_eq!(typed.compiled.borrow().len(), 1);
    world.entity_mut(camera).remove::<AssetTint>();
    typed.begin_planning();
    assert!(plan(&typed, &world, &view).is_none());
    world.entity_mut(camera).insert(AssetTint(shader));
    view.id = RenderViewId::try_acquire().unwrap();
    assert!(plan(&typed, &world, &view).is_some());
    let next_key = typed.key(&view, ShaderSource::Asset(shader), 0);
    assert!(Arc::ptr_eq(&fresh, &program(&typed, next_key)));
    let changed = SHADER
        .replace("color: vec4f", "color: vec4u")
        .replace("* tint.color", "* vec4f(tint.color)");
    // Integer vectors are rejected by the asset importer before PSO planning.
    let rejection = PostProcessShaderAsset::from_wgsl(&changed)
        .err()
        .unwrap()
        .to_string();
    let mut states = nara_asset::AssetStates::new();
    let mut events = nara_asset::AssetEvents::new();
    let mut assets = world.resource_mut::<Assets<PostProcessShaderAsset>>();
    assets
        .commit_loaded(
            shader,
            PostProcessShaderAsset::from_wgsl(SHADER).unwrap(),
            &mut states,
            &mut events,
        )
        .unwrap();
    assets
        .record_reload_failure(shader, &mut states, &mut events, rejection.clone())
        .unwrap();
    world.insert_resource(states);
    typed.begin_planning();
    assert!(plan(&typed, &world, &view).is_some());
    assert!(
        matches!(&typed.errors.borrow()[0].error, WgpuRenderError::Validation(message) if message == &rejection)
    );
    // A supported replacement with identical size must also fail the pinned ABI.
    let changed = SHADER
        .replace("color: vec4f", "r: u32, g: u32, b: u32, a: u32")
        .replace(
            "* tint.color",
            "* vec4f(vec4u(tint.r,tint.g,tint.b,tint.a))",
        );
    let replacement = PostProcessShaderAsset::from_wgsl(&changed).unwrap();
    assert_eq!(replacement.parameter_layout().unwrap().byte_size(), 16);
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(shader, replacement);
    typed.begin_planning();
    assert!(plan(&typed, &world, &view).is_some());
    assert!(
        matches!(&typed.errors.borrow()[0].error,WgpuRenderError::Validation(message) if message.contains("binding 2"))
    );
    assert_eq!(typed.compiled.borrow().len(), 1);
    // Fill every published slot, then validate a candidate while a later view
    // needs its old program. Use a fresh cache independent of the typed ABI.
    let mut pass = MaterialPass::custom(PostProcessStage::AfterView);
    let mut cases = Vec::new();
    let stage = PostProcessStage::AfterView;
    let plan = |pass: &MaterialPass, world: &World, view: &ExtractedView| {
        pass.plan_view_with_gpu(
            world,
            &frame,
            target,
            &gpu,
            PostProcessInvocation {
                view: Some(view),
                index: 0,
            },
        )
        .unwrap()
        .unwrap();
    };
    let shader_for = |i: usize| {
        PostProcessShaderAsset::from_wgsl(
            SHADER
                .replace("@group(0) @binding(2) var<uniform> tint: Tint;", "")
                .replace("* tint.color", &format!("* {}.0", i + 1)),
        )
        .unwrap()
    };
    pass.begin_planning();
    for i in 0..MAX_MATERIAL_PROGRAMS {
        let handle = nara_asset::allocate_anonymous_handle().unwrap();
        world
            .resource_mut::<Assets<PostProcessShaderAsset>>()
            .insert(handle, shader_for(i));
        view.id = RenderViewId::try_acquire().unwrap();
        view.camera_entity = world.spawn(CustomPostProcess::new(handle, stage)).id();
        plan(&pass, &world, &view);
        cases.push((
            view,
            handle,
            pass.key(&view, ShaderSource::Asset(handle), 0),
        ));
    }
    assert_eq!(pass.compiled.borrow().len(), MAX_MATERIAL_PROGRAMS);
    let (first, edit, key) = cases[0];
    let (last, bad, fallback) = cases[MAX_MATERIAL_PROGRAMS - 1];
    let saved_key = pass.programs.borrow()[&fallback]
        .active
        .as_ref()
        .unwrap()
        .key;
    // Make the last view the eviction victim before the first reload poll.
    for (v, _, _) in &cases[..MAX_MATERIAL_PROGRAMS - 1] {
        plan(&pass, &world, v);
    }
    let old = program(&pass, key);
    let saved = program(&pass, fallback);
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(edit, shader_for(MAX_MATERIAL_PROGRAMS));
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(bad, PostProcessShaderAsset::from_wgsl(SHADER).unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        pass.begin_planning();
        plan(&pass, &world, &first);
        plan(&pass, &world, &last);
        for (v, _, _) in &cases[1..MAX_MATERIAL_PROGRAMS - 1] {
            plan(&pass, &world, v);
        }
        assert!(Arc::ptr_eq(&saved, &program(&pass, fallback)));
        assert!(pass.programs.borrow()[&fallback].last_error.is_some());
        assert_eq!(pass.compiled.borrow().len(), MAX_MATERIAL_PROGRAMS);
        if !Arc::ptr_eq(&old, &program(&pass, key)) {
            assert!(!pass.compiled.borrow().contains_key(&saved_key));
            break;
        }
        // Repeat planning the first camera in this frame so its pending
        // candidate is newer than the rejected invocation on the next poll.
        plan(&pass, &world, &first);
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
}
