use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetEventKind, AssetEvents, AssetLoadContext, AssetLoadError, AssetLoader,
    AssetPlugin, AssetProductRef, AssetStates, Assets, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource, evict_runtime_asset, load_asset_product_sync,
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d},
    reload_asset_product_sync, set_runtime_asset_source,
};
use nara_core::{Color, Mat4, Vec3};
use nara_ecs::{Schedule, World};
use nara_pbr_shader::{Material3dShaderAssetError, ShaderCompileError, compile_material_3d};
use nara_render_3d::{
    Camera, CameraProjection, Gpu3dPass, Material3d, Material3dOptions, Material3dShaderAsset,
    MaterialLayoutTier, Mesh3d, StandardMaterial,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, readback_rgba8},
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

// Supply source through the runtime reload API so this test also runs in a standalone
// renderer checkout without authoring and the native project watcher features.
struct HookSourceLoader;

impl AssetLoader for HookSourceLoader {
    type Asset = Material3dShaderAsset;
    type Error = Material3dShaderAssetError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Material3dShader)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        let source = std::str::from_utf8(bytes)?;
        let shader = compile_material_3d(
            source,
            None,
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 1.0,
                ..Default::default()
            },
        )?;
        Ok(Material3dShaderAsset::from_compiled(shader))
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn live_material_asset_replacements_swap_color_and_depth_together() {
    let reference =
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000064".parse().unwrap());
    let source = |displacement: f32, lighting: &str| {
        let parameters = if lighting.contains("material_parameters.replacement") {
            "struct MaterialParameters { replacement: vec4f };
             @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;"
        } else if lighting.contains("material_parameters") {
            "struct MaterialParameters { color: vec4f };
             @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;"
        } else {
            ""
        };
        let hooks = format!(
            "{parameters}
             fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {{
                 return VertexDisplacement(vec3f({displacement}, 0.0, 0.0), input.world_normal, input.world_tangent);
             }}
             fn lighting_custom(input: LightingCustomInput) -> vec3f {{ {lighting} }}"
        );
        RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
            .with_product_overrides(
                [(
                    reference,
                    NpakEntryKind::Material3dShader,
                    hooks.into_bytes(),
                )],
                None,
            )
    };
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        nara_animation::TweenPlugin,
        nara_render_3d::Material3dPropertyAnimationPlugin,
    ))
    .unwrap();
    app.register_asset_loader(HookSourceLoader).unwrap();
    app.set_asset_source(source(0.0, "return material_parameters.color.xyz;"))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<Material3dShaderAsset>(world, reference).unwrap();
    let mut live =
        Material3d::from_live_asset(handle, world.resource::<Assets<Material3dShaderAsset>>())
            .unwrap();
    live.set_uniform_bytes(bytemuck::bytes_of(&[1.0f32, 0.0, 0.0, 1.0]))
        .unwrap();
    let mesh = Mesh3d::from_mesh(Arc::new(
        MeshAsset::new(
            vec![
                Vec3::new(-0.25, -0.25, 0.0),
                Vec3::new(0.25, -0.25, 0.0),
                Vec3::new(0.25, 0.25, 0.0),
                Vec3::new(-0.25, 0.25, 0.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes::default(),
        )
        .unwrap(),
    ));
    let stock = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap(),
    ));
    let camera = world.spawn(Camera::pbr_3d()).id();
    let mesh = world
        .spawn((
            mesh,
            stock,
            live,
            Transform::from_translation(Vec3::new(-0.5, 0.0, -3.0)),
        ))
        .id();
    register_spatial(world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(world);

    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let ortho = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.0,
        far: 8.0,
    };
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        ortho.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let mut renderer = Renderer::new(
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap(),
    );
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let draw = |renderer: &mut Renderer, world: &World| {
        let authored_generation = world.get::<Material3d>(mesh).unwrap().material_gen();
        let input = RenderInput::capture(world, packet.clone());
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = readback_rgba8(renderer.context(), output.native_texture().unwrap()).unwrap();
        renderer.check_errors().unwrap();
        assert_eq!(
            world.get::<Material3d>(mesh).unwrap().material_gen(),
            authored_generation
        );
        pixels
    };
    let reload = |world: &mut World, displacement, lighting| {
        set_runtime_asset_source(world, source(displacement, lighting)).unwrap();
        reload_asset_product_sync::<Material3dShaderAsset>(world, reference)
    };
    let pixel = |pixels: &[u8], x: usize| -> [u8; 4] {
        let index = (16 * extent.width as usize + x) * 4;
        pixels[index..index + 4].try_into().unwrap()
    };

    // Reject a candidate that reuses field.0 for an unrelated WGSL member.
    // Each frame must still upload the latest overrides on the validated shader.
    use nara_render_data::{
        MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
    };
    let raw = world.get::<Material3d>(mesh).unwrap().clone();
    let typed = Material3d::from_live_asset_with_values(
        handle,
        world.resource::<Assets<Material3dShaderAsset>>(),
        [(
            "field.0".into(),
            nara_render_3d::material::MaterialParameterValue::Vec4([1.0, 0.0, 0.0, 1.0]),
        )]
        .into(),
    )
    .unwrap();
    world.entity_mut(mesh).insert(typed);
    let mut fields = MaterialParameterOverrides::default();
    let id = MaterialAnimationTarget::ShaderParameter("field.0".into());
    fields
        .set(
            id.clone(),
            MaterialParameterValue::Vec4([0.0, 1.0, 0.0, 1.0].into()),
        )
        .unwrap();
    world.entity_mut(mesh).insert(fields);
    assert_eq!(pixel(&draw(&mut renderer, world), 8), [0, 255, 0, 255]);
    reload(world, 1.0, "return material_parameters.replacement.xyz;").unwrap();
    world
        .get_mut::<MaterialParameterOverrides>(mesh)
        .unwrap()
        .set(
            id,
            MaterialParameterValue::Vec4([0.0, 0.0, 1.0, 1.0].into()),
        )
        .unwrap();
    assert_eq!(pixel(&draw(&mut renderer, world), 8), [0, 0, 255, 255]);
    world
        .entity_mut(mesh)
        .remove::<MaterialParameterOverrides>();
    assert_eq!(pixel(&draw(&mut renderer, world), 8), [255, 0, 0, 255]);
    reload(world, 0.0, "return material_parameters.color.xyz;").unwrap();
    world.entity_mut(mesh).insert(raw);
    let red = draw(&mut renderer, world);
    assert_eq!(pixel(&red, 8), [255, 0, 0, 255]);
    assert_eq!(pixel(&red, 24), [0, 0, 0, 255]);
    assert_eq!(
        reload(world, 1.0, "return vec3f(0.0, 1.0, 0.0);").unwrap(),
        handle
    );
    assert_eq!(draw(&mut renderer, world), red);
    let states = world.resource::<AssetStates>();
    let usable = states.version(handle.id());
    let revision = *states.published_slot_revision(handle.id()).unwrap();
    for source in [
        "return vec3f(1.0;",
        "return 1.0;",
        "if input.uv0.x > 0.5 { return vec3f(dpdx(input.uv0.x)); } return vec3f(0.0);",
    ] {
        let error = reload(world, 1.0, source).unwrap_err();
        assert!(
            matches!(error, AssetLoadError::Decode { ref source, .. }
            if matches!(source.downcast_ref::<Material3dShaderAssetError>(), Some(Material3dShaderAssetError::Shader(ShaderCompileError::Invalid(_))))),
            "{error}"
        );
        let (_, event) = world.resource::<AssetEvents>().latest_reload().unwrap();
        assert_eq!(
            (event.id(), event.kind()),
            (handle.id(), AssetEventKind::ReloadFailed)
        );
        assert_eq!(
            &world
                .resource::<Assets<Material3dShaderAsset>>()
                .slot_revision(handle),
            &revision
        );
        let failure = world
            .get::<Material3d>(mesh)
            .unwrap()
            .shader_asset_failure(world)
            .unwrap();
        assert_eq!(
            (failure.handle, failure.usable_version),
            (handle.id(), usable)
        );
        if source.contains("dpdx") {
            assert!(
                failure
                    .message
                    .contains("dpdx requires uniform fragment control flow"),
                "{failure:?}"
            );
        }
        for _ in 0..2 {
            assert_eq!(draw(&mut renderer, world), red);
        }
    }

    // The resident green candidate has no uniform. While the import is failing, the red
    // shader still owns group 3 and can use the newly authored uniform bytes.
    world
        .get_mut::<Material3d>(mesh)
        .unwrap()
        .set_uniform_bytes(bytemuck::bytes_of(&[1.0f32, 0.0, 1.0, 1.0]))
        .unwrap();
    let updated = draw(&mut renderer, world);
    assert_eq!(pixel(&updated, 8), [255, 0, 255, 255]);
    assert_eq!(pixel(&updated, 24), [0, 0, 0, 255]);
    assert_eq!(draw(&mut renderer, world), updated);

    assert_eq!(
        reload(world, 1.0, "return vec3f(0.0, 0.0, 1.0);").unwrap(),
        handle
    );
    assert_eq!(draw(&mut renderer, world), updated);
    let deadline = Instant::now() + Duration::from_secs(10);
    let blue = loop {
        let pixels = draw(&mut renderer, world);
        if pixel(&pixels, 24) == [0, 0, 255, 255] {
            break pixels;
        }
        assert_eq!(pixels, updated);
        assert!(
            Instant::now() < deadline,
            "the replacement pass group did not settle"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(pixel(&blue, 8), [0, 0, 0, 255]);
    assert!(
        world
            .get::<Material3d>(mesh)
            .unwrap()
            .shader_asset_failure(world)
            .is_none()
    );

    evict_runtime_asset::<Material3dShaderAsset>(world, reference)
        .unwrap()
        .unwrap();
    let stock = draw(&mut renderer, world);
    assert_eq!(pixel(&stock, 8), [255; 4]);
    assert_eq!(pixel(&stock, 24), [0, 0, 0, 255]);
    // With the custom slot evicted, both draws use the same stock asset.
    let geometry = world.get::<Mesh3d>(mesh).unwrap().clone();
    let shared = world.get::<StandardMaterial>(mesh).unwrap().clone();
    world.spawn((
        geometry,
        shared,
        Transform::from_translation(Vec3::new(0.5, 0.0, -3.0)),
    ));
    spatial.run(world);
    let step = Duration::from_millis(25);
    let cyan = Color::rgba(0.0, 1.0, 1.0, 1.0);
    world.entity_mut(mesh).insert(
        nara_animation::Tween3d::new(step * 2, nara_animation::Easing::Linear)
            .with_material_base_color(Color::WHITE, cyan),
    );
    app.step_fixed(step).unwrap();
    let animated = draw(&mut renderer, app.world());
    let [r, g, b, a] = pixel(&animated, 8);
    assert!(r > 0 && r < 255);
    assert_eq!([g, b, a], [255; 3]);
    assert_eq!(pixel(&animated, 24), [255; 4]);
    app.world_mut()
        .unwrap()
        .get_mut::<nara_animation::Tween3d>(mesh)
        .unwrap()
        .cancel();
    app.step_fixed(step).unwrap();
    let restored = draw(&mut renderer, app.world());
    assert_eq!(pixel(&restored, 8), [255; 4]);
    assert_eq!(pixel(&restored, 24), [255; 4]);
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let directory = PathBuf::from(directory);
        for (name, pixels) in [
            ("material-reload-last-good.png", updated),
            ("material-reload-fixed.png", blue),
            ("material-animated.png", animated),
            ("material-restored.png", restored),
        ] {
            write_rgba8_png(directory.join(name), extent.width, extent.height, &pixels).unwrap();
        }
    }
}
