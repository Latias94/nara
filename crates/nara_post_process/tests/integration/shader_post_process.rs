use nara_render_core::material::MaterialParameterKind;

use nara_render_core::shader::*;

const BINDINGS: &str = r"
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
";
const FRAGMENT: &str = r"
@fragment
fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureSample(scene, linear_sampler, position.xy / vec2f(textureDimensions(scene)));
}
";
const VERTEX: &str = r"
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let vertices = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return vec4f(vertices[index], 0.0, 1.0);
}
";

#[test]
fn accepts_stock_vertex_or_an_exact_authored_vertex_and_reflects_uniforms() {
    let wgsl = format!("{BINDINGS}{FRAGMENT}");
    let stock = PostProcessShaderAsset::from_cooked(wgsl.as_bytes()).unwrap();
    assert_eq!(stock.wgsl(), wgsl);
    assert!(!stock.has_custom_vertex());
    assert!(stock.parameter_layout().is_none());
    let vertex = format!(
        "{wgsl}{VERTEX}\nstruct Params {{ scale: vec3f, alpha: f32, mode: u32 }};\n\
         @group(0) @binding(2) var<uniform> params: Params;"
    );
    let authored = PostProcessShaderAsset::from_wgsl(vertex).unwrap();
    assert!(authored.has_custom_vertex());
    assert_ne!(stock.content_hash(), authored.content_hash());
    let layout = authored.parameter_layout().unwrap();
    assert_eq!(layout.byte_size(), 32);
    assert!(
        layout
            .fields()
            .iter()
            .map(|field| (field.name(), field.kind(), field.offset()))
            .eq([
                ("scale", MaterialParameterKind::Vec3, 0),
                ("alpha", MaterialParameterKind::F32, 12),
                ("mode", MaterialParameterKind::U32, 16),
            ])
    );
}

#[test]
fn scene_inputs_require_fixed_fragments_slots_and_view_layout() {
    let source = include_str!("shaders/post_process_scene.wesl").replace("\r\n", "\n");
    assert!(PostProcessShaderAsset::from_wgsl(source.as_str()).is_ok());
    assert!(
        PostProcessShaderAsset::from_wgsl(format!(
            "{BINDINGS}{FRAGMENT}\n@group(0) @binding(5) var velocity: texture_2d<f32>;"
        ))
        .is_ok()
    );
    for (invalid, binding) in [
        (source.replace("texture_depth_2d", "texture_2d<f32>"), 3),
        (
            source.replace(
                "normal_image: texture_2d",
                "normal_image: texture_multisampled_2d",
            ),
            4,
        ),
        (source.replace("@binding(3)", "@binding(5)"), 5),
        (source.replace("camera_position", "origin"), 6),
        (
            source.replace(
                "time_seconds: f32,\n    sun_direction: vec3f,",
                "sun_direction: vec3f,\n    time_seconds: f32,",
            ),
            6,
        ),
    ] {
        assert_ne!(invalid, source);
        // Use a fragment that leaves the declarations intact to isolate ABI validation.
        let (declarations, _) = invalid.split_once("@fragment").unwrap();
        let error = PostProcessShaderAsset::from_wgsl(format!(
            "{declarations}{}",
            FRAGMENT.replace("scene", "source")
        ))
        .unwrap_err();
        assert!(
            matches!(error, PostProcessShaderError::Abi(message) if message.contains(&format!("@binding({binding})")))
        );
    }
}

#[test]
fn rejects_invalid_stages_signatures_and_overrides() {
    let valid = format!("{BINDINGS}{FRAGMENT}");
    let cases = [
        (format!("{BINDINGS}{VERTEX}"), "require a fragment entry"),
        (
            format!("{valid}\n@compute @workgroup_size(1) fn compute_only() {{}}"),
            "only fragment fs_main",
        ),
        (
            valid.replace("fs_main", "fs_filter"),
            "only fragment fs_main",
        ),
        (
            format!(
                "{BINDINGS}\n@fragment fn fs_main() -> @location(0) vec4f {{ return vec4f(1.0); }}"
            ),
            "fs_main must take",
        ),
        (
            format!(
                "{BINDINGS}\n@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec3f {{ return pixel.xyz; }}"
            ),
            "fs_main must take",
        ),
        (
            format!(
                "{valid}{}",
                VERTEX.replace("vertex_index", "instance_index")
            ),
            "vs_main must take",
        ),
        (
            format!("{valid}\noverride unused_gain: f32 = 0.5;"),
            "cannot declare overrides",
        ),
    ];
    for (source, expected) in cases {
        let error = validate_post_process_wgsl(&source).unwrap_err();
        assert!(
            matches!(&error, PostProcessShaderError::Abi(message) if message.contains(expected)),
            "{error}"
        );
    }
}

#[test]
fn rejects_unused_or_illegal_resource_declarations_and_vertex_access() {
    let fragment =
        "@fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f { return p; }";
    let valid = format!("{BINDINGS}{fragment}");
    let cases = [
        (fragment.to_owned(), "require a texture_2d<f32>"),
        (valid.replace("@group(0)", "@group(1)"), "only @group(0)"),
        (
            valid.replace("texture_2d<f32>", "texture_2d<u32>"),
            "@binding(0)",
        ),
        (
            valid.replace("texture_2d<f32>", "texture_multisampled_2d<f32>"),
            "@binding(0)",
        ),
        (
            valid.replace(
                "var linear_sampler: sampler",
                "var linear_sampler: sampler_comparison",
            ),
            "@binding(1)",
        ),
        (
            format!("{valid}\n@group(0) @binding(1) var second_sampler: sampler;"),
            "@binding(1)",
        ),
        (
            format!("{valid}\n@group(0) @binding(2) var<storage, read> input: array<f32>;"),
            "@binding(2)",
        ),
        (
            format!(
                "{valid}\nstruct Params {{ matrix: mat4x4f }};\n\
                 @group(0) @binding(2) var<uniform> params: Params;"
            ),
            "unsupported parameter member 'matrix'",
        ),
        (
            format!(
                "{valid}{}",
                VERTEX.replace("0.0, 1.0);", "f32(textureDimensions(scene).x), 1.0);"),
            ),
            "vs_main cannot access fragment resources",
        ),
    ];
    for (source, expected) in cases {
        let error = validate_post_process_wgsl(&source).unwrap_err();
        assert!(
            matches!(&error, PostProcessShaderError::Abi(message) if message.contains(expected)),
            "{error}"
        );
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
fn lowered_abi_diagnostics_point_to_the_authored_declaration() {
    use nara_render_core::shader::{WeslSource, compile_post_process_wesl};

    let valid = format!("{BINDINGS}{FRAGMENT}");
    let source = format!("{valid}\n@group(1) @binding(8) var unused_texture: texture_2d<f32>;");
    let diagnostic = compile_post_process_wesl(
        WeslSource::new("effects/filter.post.wesl", &source),
        |_, _| unreachable!(),
    )
    .unwrap_err()
    .to_string();
    let line = source.lines().count();
    assert!(
        diagnostic.contains(&format!("effects/filter.post.wesl:{line}:")),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("only @group(0)"), "{diagnostic}");
}

#[test]
fn render_plugin_loads_cooked_shaders_and_rejects_bad_wgsl() {
    use nara_app::{App, RuntimeInstance};
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetPlugin, AssetServer, Assets, NpakEntryKind,
        RuntimeAssetMode, RuntimeAssetSource, load_asset_sync, source::asset_id_path,
    };
    use nara_core::{AssetId, vfs::MemoryAssetSource};

    let [good, bad]: [AssetId; 2] = [
        "0193a100-1111-7000-8000-000000000061".parse().unwrap(),
        "0193a100-1111-7000-8000-000000000062".parse().unwrap(),
    ];
    let wgsl = format!("{BINDINGS}{FRAGMENT}");
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(good),
            PostProcessShaderAsset::cook_wgsl(&wgsl).unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(bad),
            b"@compute @workgroup_size(1) fn compute_only() {}",
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, nara_render_core::RenderPlugin::default()))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [good, bad].map(|id| (id, NpakEntryKind::PostProcessShader)),
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<PostProcessShaderAsset>(world, good).unwrap();
    assert_eq!(
        world
            .resource::<Assets<PostProcessShaderAsset>>()
            .get(handle)
            .unwrap()
            .wgsl(),
        wgsl
    );
    let error = load_asset_sync::<PostProcessShaderAsset>(world, bad).unwrap_err();
    assert!(matches!(error, AssetLoadError::Decode { source, .. }
        if matches!(source.downcast_ref::<PostProcessShaderError>(), Some(PostProcessShaderError::Abi(_)))));

    let mut app = App::new();
    app.add_plugin(nara_render_core::RenderPlugin::default())
        .unwrap();
    app.add_plugin(AssetPlugin).unwrap();
    let runtime = RuntimeInstance::start(app).unwrap();
    assert!(
        runtime
            .world()
            .resource::<AssetServer>()
            .loader_registry()
            .contains::<PostProcessShaderAsset>()
    );
    runtime.finish().unwrap();
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn post_process_asset_replacements_keep_rendering_last_good_until_the_fixed_pso_is_ready() {
    use std::time::{Duration, Instant};

    use nara_app::{App, RuntimeInstance};
    use nara_asset::{
        AssetAppExt, AssetEventKind, AssetEvents, AssetPlugin, AssetProductRef, AssetStates,
        Assets, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource, load_asset_product_sync,
        reload_asset_product_sync, set_runtime_asset_source,
    };
    use nara_core::{Color, Mat3};
    use nara_post_process::{CustomPostProcess, register_stock_post_process};
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderImage2d, RenderImagePacket, RenderPlugin,
        RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
        build_image_render_frame_packet,
        gpu::{PostProcessStage, RenderInput, Renderer, readback_rgba8},
        material::MaterialParameters,
    };

    #[derive(MaterialParameters)]
    struct Gain {
        #[material(id = "gain")]
        gain: f32,
    }

    let reference =
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000063".parse().unwrap());
    let source = |body: &str| {
        let wgsl = format!(
            "{BINDINGS}\nstruct Gain {{ gain: f32 }};\n\
             @group(0) @binding(2) var<uniform> params: Gain;\n\
             @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {{ {body} }}"
        );
        RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
            .with_product_overrides(
                [(
                    reference,
                    NpakEntryKind::PostProcessShader,
                    wgsl.into_bytes(),
                )],
                None,
            )
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, RenderPlugin::default()))
        .unwrap();
    app.set_asset_source(source("return vec4f(params.gain, 0.0, 0.0, 1.0);"))
        .unwrap();
    let handle =
        load_asset_product_sync::<PostProcessShaderAsset>(app.world_mut().unwrap(), reference)
            .unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn(
            CustomPostProcess::new(handle, PostProcessStage::AfterToneMapping)
                .with_parameters(&Gain { gain: 1.0 })
                .unwrap(),
        )
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        order: 0,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_image_render_frame_packet(runtime.generation().into(), 1, &views, image)
        .unwrap()
        .unwrap();
    let gpu = crate::gpu::shared_gpu(Some(if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }));
    assert_eq!(
        gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let mut renderer = Renderer::new(gpu);
    register_stock_post_process(renderer.passes_mut());
    let draw = |renderer: &mut Renderer, runtime: &RuntimeInstance| {
        let world = runtime.world();
        let input = RenderInput::capture(world, packet.clone());
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let rgba = readback_rgba8(renderer.context(), output.native_texture().unwrap()).unwrap();
        renderer.check_errors().unwrap();
        rgba
    };
    let reload = |runtime: &mut RuntimeInstance, body| {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    set_runtime_asset_source(world, source(body)).unwrap();
                    reload_asset_product_sync::<PostProcessShaderAsset>(world, reference)
                })
            })
            .unwrap()
            .output
    };

    let red = draw(&mut renderer, &runtime);
    assert_eq!(red[..4], [255, 0, 0, 255]);
    let set_enabled = |runtime: &mut RuntimeInstance, enabled| {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut effect = world.get_mut::<CustomPostProcess>(camera).unwrap();
                    effect.enabled = enabled;
                    if !enabled {
                        effect.clear_parameters();
                    }
                })
            })
            .unwrap();
    };
    set_enabled(&mut runtime, false);
    for _ in 0..5 {
        assert_eq!(draw(&mut renderer, &runtime)[..4], [0, 0, 0, 255]);
    }
    assert!(reload(&mut runtime, "return vec4f(1.0;").is_err());
    set_enabled(&mut runtime, true);
    assert_eq!(draw(&mut renderer, &runtime), red);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<CustomPostProcess>(camera)
                    .unwrap()
                    .set_parameters(&Gain { gain: 1.0 })
                    .unwrap();
            })
        })
        .unwrap();
    // The green PSO is in flight when the author makes an invalid edit.
    assert_eq!(
        reload(&mut runtime, "return vec4f(0.0, params.gain, 0.0, 1.0);").unwrap(),
        handle
    );
    assert_eq!(draw(&mut renderer, &runtime), red);
    let world = runtime.world();
    let usable = world.resource::<AssetStates>().version(handle.id());
    let revision = world
        .resource::<Assets<PostProcessShaderAsset>>()
        .slot_revision(handle);
    for body in [
        "return vec4f(1.0;",
        "return vec3f(1.0);",
        "if p.x > 0.0 { return textureSample(scene, linear_sampler, vec2f(0.5)); } return vec4f(0.0);",
    ] {
        let error = reload(&mut runtime, body).unwrap_err();
        assert!(
            matches!(error, nara_asset::AssetLoadError::Decode { .. }),
            "{error}"
        );
        let world = runtime.world();
        let (_, event) = world.resource::<AssetEvents>().latest_reload().unwrap();
        assert_eq!(
            (event.id(), event.kind()),
            (handle.id(), AssetEventKind::ReloadFailed)
        );
        assert_eq!(
            world
                .resource::<Assets<PostProcessShaderAsset>>()
                .slot_revision(handle),
            revision
        );
        for _ in 0..2 {
            assert_eq!(draw(&mut renderer, &runtime), red);
        }
        let failure = runtime
            .world()
            .get::<CustomPostProcess>(camera)
            .unwrap()
            .shader_asset_failure(world)
            .unwrap();
        assert_eq!(
            (failure.handle, failure.usable_version),
            (handle.id(), usable)
        );
        assert!(
            failure.message.contains("WGSL validation failed"),
            "{failure:?}"
        );
        if body.contains("textureSample") {
            assert!(
                failure
                    .message
                    .contains("requires uniform fragment control flow"),
                "{failure:?}"
            );
        }
    }

    assert!(
        runtime
            .world()
            .get::<CustomPostProcess>(camera)
            .unwrap()
            .shader_asset_failure(runtime.world())
            .is_some()
    );
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<CustomPostProcess>(camera)
                    .unwrap()
                    .set_parameters(&Gain { gain: 0.25 })
                    .unwrap();
            })
        })
        .unwrap();
    let dim_red = draw(&mut renderer, &runtime);
    assert!(dim_red[0].abs_diff(137) <= 1, "{:?}", &dim_red[..4]);
    assert_eq!(dim_red[1..4], [0, 0, 255]);
    assert_eq!(draw(&mut renderer, &runtime), dim_red);

    assert_eq!(
        reload(&mut runtime, "return vec4f(0.0, 0.0, params.gain, 1.0);").unwrap(),
        handle
    );
    assert_eq!(draw(&mut renderer, &runtime), dim_red);
    let deadline = Instant::now() + Duration::from_secs(10);
    let blue = loop {
        let pixels = draw(&mut renderer, &runtime);
        if pixels[..2] == [0, 0] && pixels[2].abs_diff(137) <= 1 && pixels[3] == 255 {
            break pixels;
        }
        assert_eq!(pixels, dim_red);
        assert!(
            Instant::now() < deadline,
            "the replacement PSO did not settle"
        );
        std::thread::yield_now();
    };
    assert!(
        runtime
            .world()
            .get::<CustomPostProcess>(camera)
            .unwrap()
            .shader_asset_failure(runtime.world())
            .is_none()
    );
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let directory = std::path::PathBuf::from(directory);
        for (name, pixels) in [
            ("post-reload-last-good.png", red),
            ("post-reload-last-good-updated-gain.png", dim_red),
            ("post-reload-fixed.png", blue),
        ] {
            crate::write_rgba8_png(directory.join(name), extent.width, extent.height, &pixels);
        }
    }
    runtime.finish().unwrap();
}
