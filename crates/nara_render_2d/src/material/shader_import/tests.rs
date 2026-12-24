use std::{
    fs, thread,
    time::{Duration, Instant},
};

use nara_app::{App, RuntimeInstance};
use nara_asset::{
    AssetAppExt, AssetEventKind, AssetEvents, AssetHandleId, AssetPlugin, Assets,
    POST_PROCESS_SHADER_IMPORTER, RuntimeAssetSource, SHADER_LIB_IMPORTER, load_asset_sync,
    watch::ProjectImportWatchPlugin,
};
use nara_core::Color;
use nara_post_process::{CustomPostProcess, PostProcessRegistryExt, register_stock_post_process};
use nara_render_core::{
    ClearColor, Extent2d, ExtractedViews, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, build_image_render_frame_packet,
    gpu::{GpuContext, PostProcessStage, RenderInput, Renderer, VignetteSettings},
    material::{MaterialParameters, Vec4},
    shader::PostProcessShaderAsset,
};
use nara_scene::spatial::{SpatialPlugin, Transform};

use crate::{Camera, FlatViewPlugin, gpu::tests::read};

use nara_render_core::shader::register_post_process_wesl_importer;

const SHADER: &str = "0193a100-1111-7000-8000-000000000067";
const TUNING: &str = "0193a100-1111-7000-8000-000000000068";
const ENTRY: &str = r"import package::tuning::filter_gain;

struct FilterParameters { channel_gain: vec4f }

@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var<uniform> params: FilterParameters;

@fragment
fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let uv = position.xy / vec2f(textureDimensions(scene));
    let color = textureSample(scene, linear_sampler, uv);
    return vec4f(color.rgb * filter_gain() * params.channel_gain.rgb, color.a);
}
";
const VERTEX: &str = r"
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}
";
const RED: &str = "fn filter_gain() -> vec3f { return vec3f(0.5, 0.0, 0.0); }";
const GREEN: &str = "fn filter_gain() -> vec3f { return vec3f(0.0, 0.5, 0.0); }";

#[derive(MaterialParameters)]
#[material(crate = "nara_render_core::material")]
struct FilterParameters {
    #[material(id = "gain")]
    channel_gain: Vec4,
}

#[test]
#[ignore = "requires a native WGPU adapter and project asset watcher"]
fn authored_post_process_hot_reloads_in_the_stock_chain_and_reuses_gpu_resources() {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let entry = assets.join("filter.post.wesl");
    let tuning = assets.join("tuning.wesl");
    fs::write(&entry, ENTRY).unwrap();
    fs::write(&tuning, RED).unwrap();
    for (file, id, importer) in [
        ("filter.post.wesl", SHADER, POST_PROCESS_SHADER_IMPORTER),
        ("tuning.wesl", TUNING, SHADER_LIB_IMPORTER),
    ] {
        fs::write(
            assets.join(format!("{file}.meta")),
            format!(r#"(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let mut importers = nara_asset::ImporterRegistry::new();
    register_post_process_wesl_importer(&mut importers).unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
    ))
    .unwrap();
    app.set_asset_source(
        RuntimeAssetSource::from_project_dir_with_importers(
            project.path(),
            "assets",
            importers,
            "test",
        )
        .unwrap(),
    )
    .unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    app.insert_resource(ClearColor(Color::rgba(0.5, 0.5, 0.5, 0.5)))
        .unwrap();
    let extent = Extent2d::new(17, 17).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let id = SHADER.parse().unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    let camera = world
        .spawn((
            Camera {
                target: RenderTarget::Image(image.image()),
                ..Default::default()
            },
            Transform::default(),
            VignetteSettings {
                enabled: true,
                intensity: 1.0,
                smoothness: 1.0,
                roundness: 0.0,
            },
        ))
        .id();
    let handle = load_asset_sync::<PostProcessShaderAsset>(world, id).unwrap();
    world.entity_mut(camera).insert(CustomPostProcess::new(
        handle,
        PostProcessStage::AfterToneMapping,
    ));
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::from_millis(17)).unwrap();
    let world = runtime.world();
    let packet = build_image_render_frame_packet(
        runtime.generation().into(),
        1,
        world.resource::<ExtractedViews>(),
        image,
    )
    .unwrap()
    .unwrap();
    let view = packet.views()[0].id;
    let input = RenderInput::capture(world, packet);
    let shader = |runtime: &RuntimeInstance| {
        runtime
            .world()
            .resource::<Assets<PostProcessShaderAsset>>()
            .get(handle)
            .unwrap()
            .clone()
    };

    let mut renderer = Renderer::new(
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap(),
    );
    register_stock_post_process(renderer.passes_mut());
    let result = renderer.render_to_image(runtime.world(), &input);
    assert!(
        matches!(result, Err(nara_render_core::gpu::WgpuRenderError::Validation(message))
        if message.contains("binding 2") && message.contains("channel_gain"))
    );

    let set_gain = |runtime: &mut RuntimeInstance, gain| {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world
                        .get_mut::<CustomPostProcess>(camera)
                        .unwrap()
                        .set_parameters(&FilterParameters {
                            channel_gain: Vec4::splat(gain),
                        })
                        .unwrap();
                })
            })
            .unwrap();
    };
    let draw = |renderer: &mut Renderer, runtime: &RuntimeInstance| {
        let (output, report) = renderer.render_to_image(runtime.world(), &input).unwrap();
        let gpu = renderer.context();
        let pixels = read(
            gpu.device(),
            gpu.queue(),
            output.native_texture().unwrap(),
            extent,
        );
        (pixels, report.work)
    };
    set_gain(&mut runtime, 1.0);
    let center = 8 * 17 + 8;
    let first_hash = shader(&runtime).content_hash();
    assert!(!shader(&runtime).has_custom_vertex());
    let (red, _) = draw(&mut renderer, &runtime);
    assert!(red[center][0].abs_diff(99) <= 1, "{:?}", red[center]);
    assert_eq!(red[center][1..3], [0, 0]);
    assert!(red[center][3].abs_diff(128) <= 1);
    assert!(
        red[0][0] < red[center][0],
        "stock vignette darkens the corner"
    );
    assert_eq!(red[0][3], red[center][3]);

    let wait_for_pso_swap = |renderer: &mut Renderer,
                             runtime: &RuntimeInstance,
                             previous: &[[u8; 4]],
                             ready: &dyn Fn(&[[u8; 4]]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut created_buffers = 0u64;
        let mut created_textures = 0u64;
        loop {
            let (pixels, work) = draw(renderer, runtime);
            created_buffers += work.created_buffer_calls;
            created_textures += work.created_texture_calls;
            if ready(&pixels) {
                return (
                    pixels,
                    created_buffers,
                    created_textures,
                    work.issued_buffer_write_calls,
                );
            }
            assert_eq!(pixels, previous);
            assert!(
                Instant::now() < deadline,
                "replacement post-process PSO did not promote in time"
            );
            thread::yield_now();
        }
    };

    let cursor = reload_cursor(&runtime);
    fs::write(&tuning, GREEN).unwrap();
    wait_for_reload(&mut runtime, handle.id(), cursor, AssetEventKind::Modified);
    let revised_hash = shader(&runtime).content_hash();
    assert_ne!(revised_hash, first_hash);
    let (green, _, _, _) = wait_for_pso_swap(&mut renderer, &runtime, &red, &|pixels| {
        pixels[center] == [0, red[center][0], 0, red[center][3]]
    });

    let cursor = reload_cursor(&runtime);
    fs::write(&entry, format!("{ENTRY}\noverride bad_reload: f32 = 1.0;")).unwrap();
    wait_for_reload(
        &mut runtime,
        handle.id(),
        cursor,
        AssetEventKind::ReloadFailed,
    );
    assert_eq!(shader(&runtime).content_hash(), revised_hash);
    assert_eq!(draw(&mut renderer, &runtime).0, green);

    let without_parameters = ENTRY
        .replace("struct FilterParameters { channel_gain: vec4f }", "")
        .replace(
            "@group(0) @binding(2) var<uniform> params: FilterParameters;",
            "",
        )
        .replace(" * params.channel_gain.rgb", " * 0.25");
    let cursor = reload_cursor(&runtime);
    fs::write(&entry, without_parameters).unwrap();
    wait_for_reload(&mut runtime, handle.id(), cursor, AssetEventKind::Modified);
    assert!(shader(&runtime).parameter_layout().is_none());
    assert_eq!(draw(&mut renderer, &runtime).0, green);
    let effect = runtime.world().get::<CustomPostProcess>(camera).unwrap();
    assert!(
        renderer
            .passes()
            .custom_post_process_error(view, effect)
            .is_some_and(|error| error.to_string().contains("binding 2"))
    );
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<CustomPostProcess>(camera)
                    .unwrap()
                    .clear_parameters();
            })
        })
        .unwrap();
    let (quarter, _, _, _) = wait_for_pso_swap(&mut renderer, &runtime, &green, &|pixels| {
        (48..=52).contains(&pixels[center][1])
    });
    assert_eq!(quarter[center][3], green[center][3]);

    let cursor = reload_cursor(&runtime);
    fs::write(
        &entry,
        format!("import nara::post::fullscreen::fullscreen_position;\n{ENTRY}{VERTEX}"),
    )
    .unwrap();
    wait_for_reload(&mut runtime, handle.id(), cursor, AssetEventKind::Modified);
    assert!(shader(&runtime).has_custom_vertex());
    assert_eq!(draw(&mut renderer, &runtime).0, quarter);
    set_gain(&mut runtime, 1.0);
    let (recovered, created_buffers, created_textures, promoted_writes) =
        wait_for_pso_swap(&mut renderer, &runtime, &quarter, &|pixels| pixels == green);
    assert_eq!(recovered, green);
    assert_eq!(created_buffers, 0);
    assert_eq!(created_textures, 0);

    set_gain(&mut runtime, 0.5);
    let (dimmed, updated_work) = draw(&mut renderer, &runtime);
    assert!(dimmed[center][1].abs_diff(71) <= 1, "{:?}", dimmed[center]);
    assert_eq!(dimmed[center][3], green[center][3]);
    assert_eq!(updated_work.created_buffer_calls, 0);
    assert_eq!(promoted_writes, updated_work.issued_buffer_write_calls);
    set_gain(&mut runtime, 0.5);
    for _ in 0..8 {
        let (steady, work) = draw(&mut renderer, &runtime);
        assert_eq!(steady, dimmed);
        assert_eq!(work.created_buffer_calls, 0);
        assert_eq!(work.created_texture_calls, 0);
        assert_eq!(work.created_post_process_bind_group_calls, 0);
        assert_eq!(work.issued_buffer_write_calls, promoted_writes);
    }
    renderer.check_errors().unwrap();
    runtime.finish().unwrap();
}

fn reload_cursor(runtime: &RuntimeInstance) -> u64 {
    runtime.world().resource::<AssetEvents>().sequence()
}

fn wait_for_reload(
    runtime: &mut RuntimeInstance,
    id: AssetHandleId,
    after: u64,
    kind: AssetEventKind,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut backoff = Duration::from_millis(1);
    loop {
        runtime.drive(Duration::from_millis(17)).unwrap();
        if runtime
            .world()
            .resource::<AssetEvents>()
            .latest_reload()
            .is_some_and(|(sequence, event)| {
                sequence > after && event.id() == id && event.kind() == kind
            })
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "did not observe {kind:?} for {id:?}"
        );
        thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(10));
    }
}
