use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor};
use nara_render_core::gpu::{RenderViewPass, ViewGraph};
use nara_render_data::RenderLayers;

use crate::{
    Material3d, Material3dOptions, MaterialLayoutTier,
    vfx::{Decal3d, DecalCoverage3d},
};

use super::*;
use crate::gpu::{
    readback::capture_pixels,
    schedule::{DECALS, OPAQUE, SCENE_COLOR_COPY, SCENE_COLOR_OPAQUE, TRANSPARENT},
};

#[derive(Default)]
struct SceneColorGraphProbe {
    renderer: Gpu3dPass,
    snapshot: Option<wgpu::Texture>,
}

impl RenderViewPass for SceneColorGraphProbe {
    fn begin_frame(&mut self) {
        self.renderer.begin_frame();
        self.snapshot = None;
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.renderer.prepare(world, frame);
    }

    fn requires_linear_scene(&self) -> bool {
        self.renderer.requires_linear_scene()
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        self.renderer.plan(graph, view)
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let batches = self.renderer.draws.view(view.id)?;
        let multisampled = self.renderer.scene.views[&view.id].samples == MsaaSamples::X4;
        let decals = crate::gpu::schedule::has_decals(&self.renderer, batches);
        if step == SCENE_COLOR_COPY
            || (multisampled && (step == DECALS || step == OPAQUE && !decals))
        {
            if batches.uses_scene_color {
                let snapshot = graph.write(usize::from(step != SCENE_COLOR_COPY))?;
                let texture = snapshot.texture.expect("pooled snapshot");
                assert_eq!(texture.sample_count(), 1);
                assert_eq!(texture.format(), wgpu::TextureFormat::Rgba16Float);
                assert!(
                    texture
                        .usage()
                        .contains(wgpu::TextureUsages::TEXTURE_BINDING)
                );
                let source = if step == SCENE_COLOR_COPY {
                    graph.read(0)?
                } else {
                    graph.write(0)?
                };
                assert_ne!(source.texture, Some(texture));
                assert_eq!(source.target.format, snapshot.target.format);
                assert_eq!(
                    source.texture.unwrap().sample_count(),
                    if multisampled { 4 } else { 1 }
                );
                self.snapshot = Some(texture.clone());
            } else {
                assert_ne!(step, SCENE_COLOR_COPY);
            }
        }
        if matches!(step, SCENE_COLOR_OPAQUE | TRANSPARENT) && batches.uses_scene_color {
            let snapshot = graph.read(1)?.texture;
            assert_eq!(snapshot, self.snapshot.as_ref());
            assert!(snapshot.is_some());
            assert_ne!(graph.write(0)?.texture, snapshot);
            if multisampled {
                assert_ne!(graph.write(1)?.texture, snapshot);
            }
        }
        self.renderer.record(context, view, step, graph)
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn scene_color_snapshot_is_physical_and_reads_opaque_at_both_sample_counts() {
    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = World::new();
    spawn_quad(
        &mut world,
        Vec2::splat(0.95),
        Vec3::NEG_Z * 5.0,
        unlit(Color::rgb(0.0, 1.0, 0.0), MaterialAlphaMode::Opaque),
    );
    let refractor = spawn_quad(
        &mut world,
        Vec2::splat(0.7),
        Vec3::NEG_Z * 4.0,
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
    );
    spawn_quad(
        &mut world,
        Vec2::splat(0.15),
        Vec3::NEG_Z * 3.0,
        unlit(Color::rgb(0.0, 0.0, 1.0), MaterialAlphaMode::Opaque),
    );
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let view = full_view(image, camera, Mat4::IDENTITY);
    let packet = single_target(image, [view]);
    let asset = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255, 0, 0, 255],
    )
    .unwrap();
    let passes = [
        (MaterialLayoutTier::FullPbr, MaterialAlphaMode::Opaque),
        (
            MaterialLayoutTier::LeanPbr,
            MaterialAlphaMode::Mask { cutoff: 0.5 },
        ),
        (MaterialLayoutTier::UnlitCustom, MaterialAlphaMode::Blend),
    ];
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, SceneColorGraphProbe::default())
            .unwrap();
        for (tier, mode) in passes {
            let has_extra_texture = tier != MaterialLayoutTier::FullPbr;
            let shader = if has_extra_texture {
                r#"
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
@group(3) @binding(4) var tint_layers: texture_2d_array<f32>;
@group(3) @binding(5) var tint_sampler: sampler;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplaceOutput {
    return VertexDisplaceOutput(input.world_position + material_storage[0].xyz, input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, 0.75), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let color = textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0);
    let tint = textureSampleLevel(tint_layers, tint_sampler, input.uv0, 0, 0.0);
    return vec3f(color.g * tint.r, 0.0, 0.0);
}
"#
            } else {
                // FullPbr reserves 15 stock textures (including lightmap array), leaving 1 custom
                // sampled texture slot consumed here by `scene_color_image`.
                r#"
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplaceOutput {
    return VertexDisplaceOutput(input.world_position + material_storage[0].xyz, input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, 0.75), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let color = textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0);
    return vec3f(color.g * material_storage[1].x, 0.0, 0.0);
}
"#
            };
            let mut material = Material3d::from_wgsl_with_options(
                shader,
                Material3dOptions {
                    tier,
                    uses_scene_color: true,
                    vertex_bounds_padding: 0.25,
                },
            )
            .unwrap();
            material
                .set_storage_bytes(
                    bytemuck::cast_slice(&[0.25f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]).to_vec(),
                )
                .unwrap();
            if has_extra_texture {
                material
                    .set_custom_image_array(4, vec![asset.clone()])
                    .unwrap();
                material
                    .set_custom_sampler(5, SamplerDescriptor::NEAREST_CLAMP)
                    .unwrap();
            }
            world
                .entity_mut(refractor)
                .insert((unlit(Color::WHITE, mode), material));
            let input = RenderInput::capture(&world, packet.clone());
            let (output, _) = renderer.render_to_image(&world, &input).unwrap();
            let pixels = readback.read(&gpu, &output);
            capture_pixels(
                &format!("scene-color-{tier:?}"),
                samples,
                image.extent(),
                &pixels,
            );
            let sample = raster_pixel(&pixels, image.extent(), 22, 16);
            assert!(
                sample[0] > 200 && sample[1] < 150 && sample[2] == 0 && sample[3] == 255,
                "{tier:?} {samples:?} {sample:?}"
            );
            assert_eq!(
                raster_pixel(&pixels, image.extent(), 16, 16),
                [0, 0, 255, 255]
            );
            assert_eq!(
                raster_pixel(&pixels, image.extent(), 7, 16),
                [0, 255, 0, 255]
            );
            renderer.check_errors().unwrap();
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn scene_color_includes_decals_and_clamps_to_the_active_viewport() {
    let gpu = request_gpu();
    let image = image_target(32, 16).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = World::new();
    let left_layer = RenderLayers::layer(2);
    let red = spawn_quad(
        &mut world,
        Vec2::splat(1.1),
        Vec3::NEG_Z * 5.0,
        unlit(Color::rgb(1.0, 0.0, 0.0), MaterialAlphaMode::Opaque),
    );
    world.entity_mut(red).insert(left_layer);
    spawn_quad(
        &mut world,
        Vec2::splat(1.1),
        Vec3::NEG_Z * 5.0,
        unlit(Color::rgb(0.0, 1.0, 0.0), MaterialAlphaMode::Opaque),
    );
    world.spawn((
        Decal3d {
            half_extents: Vec3::new(0.25, 0.8, 0.1),
            color: Color::rgb(0.0, 0.0, 1.0),
            coverage: DecalCoverage3d::Box { feather: 0.0 },
            order: 0,
        },
        Transform3d::from_translation(Vec3::new(-0.9, 0.0, -5.0)),
    ));
    let material = Material3d::from_wgsl_with_options(
        r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let across_boundary = input.screen_uv - vec2f(1.0, 0.0);
    return textureSampleLevel(scene_color_image, scene_color_sampler,
        clamp_scene_color_uv(across_boundary), 0.0).rgb;
}
"#,
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            uses_scene_color: true,
            ..Default::default()
        },
    )
    .unwrap();
    world.spawn((
        quad(Vec2::splat(0.5)),
        Transform3d::from_translation(Vec3::NEG_Z * 4.0),
        material,
    ));
    let left = world.spawn((Camera3d::default(), left_layer)).id();
    let right = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let views = [(left, 0), (right, 16)].map(|(camera, x)| {
        let viewport = ViewportRect::new(x, 0, 16, 16).unwrap();
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            RenderTarget::Image(image.image()),
            viewport,
            ORTHOGRAPHIC.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            x as i32,
            (x == 0).then_some(Color::BLACK),
        )
    });
    let packet = single_target(image, views);
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, SceneColorGraphProbe::default())
        .unwrap();
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(left).unwrap().msaa = samples;
        world.get_mut::<Camera3d>(right).unwrap().msaa = samples;
        let input = RenderInput::capture(&world, packet.clone());
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        capture_pixels("scene-color-split", samples, image.extent(), &pixels);
        assert_eq!(
            [15, 16, 24, 31].map(|x| raster_pixel(&pixels, image.extent(), x, 8)),
            [
                [255, 0, 0, 255],
                [0, 0, 255, 255],
                [0, 0, 255, 255],
                [0, 255, 0, 255]
            ],
            "{samples:?}"
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn scene_color_opaque_and_mask_publish_depth_and_visible_outline_after_the_snapshot() {
    let gpu = request_gpu();
    let image = image_target(96, 96);
    let color_image = image.with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    let camera = world.spawn(Camera3d::default()).id();
    let only = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let color = single_target(
        color_image,
        [full_view(color_image, camera, Mat4::IDENTITY)],
    );
    let options = Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        uses_scene_color: true,
        ..Default::default()
    };
    let shader = r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let snapshot = textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0);
    return input.base_color + snapshot.rgb * 0.25;
}
"#;
    let opaque = Material3d::from_wgsl_with_options(shader, options).unwrap();
    let masked = Material3d::from_wgsl_with_options(
        &format!(
            r#"
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {{
    let base = vec4f(input.base_color.rgb, select(0.0, 1.0, input.uv0.x > 0.5));
    return SurfaceOverrideOutput(base, input.world_normal, input.metallic,
        input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}}
{shader}
"#
        ),
        options,
    )
    .unwrap();
    let mut probe = renderer(&gpu, Gpu3dPass::default());
    probe
        .passes_mut()
        .register_post_process(
            PassId("test.scene_color_depth_outline"),
            PostProcessStage::BeforeToneMapping,
            SharedProbe {
                outline_mask: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut normals = renderer(&gpu, Gpu3dPass::default());
    register_probe(&mut normals);
    let plane = |z, angle| Transform3d {
        translation: Vec3::NEG_Z * z,
        rotation: Quat::from_rotation_y(angle),
        ..Default::default()
    };
    let front = world
        .spawn((
            quad(Vec2::splat(0.8)),
            opaque.clone(),
            unlit(Color::rgb(1.0, 0.0, 0.0), MaterialAlphaMode::Opaque),
            Outline3d::VISIBLE,
            plane(3.0, 0.0),
        ))
        .id();
    // Assign the scene anew for each sample count so every readback includes the first draw.
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        world.entity_mut(front).insert((
            opaque.clone(),
            plane(3.0, 0.0),
            unlit(Color::rgb(1.0, 0.0, 0.0), MaterialAlphaMode::Opaque),
        ));
        propagate_scene(&mut world);
        let render = |renderer: &mut Renderer, world: &World, packet: &RenderFramePacket, name| {
            let (output, _) = renderer
                .render_to_image(world, &RenderInput::capture(world, packet.clone()))
                .unwrap();
            let pixels = readback.read(&gpu, &output);
            capture_pixels(name, samples, extent, &pixels);
            renderer.check_errors().unwrap();
            pixels
        };
        let single = render(
            &mut probe,
            &world,
            &only,
            "scene-color-opaque-depth-outline",
        );
        assert!(raster_pixel(&single, extent, 48, 48)[0] > 100);
        let single_normal = render(
            &mut normals,
            &world,
            &only,
            "scene-color-opaque-depth-normal",
        );
        assert_eq!(raster_pixel(&single_normal, extent, 48, 48)[1], 255);

        // The red plane's center is nearer, but the green plane is nearer at the right edge.
        world.entity_mut(front).insert(plane(3.0, 0.55));
        let crossing = world
            .spawn((
                quad(Vec2::splat(0.8)),
                opaque.clone(),
                unlit(Color::rgb(0.0, 1.0, 0.0), MaterialAlphaMode::Opaque),
                plane(3.08, -0.55),
            ))
            .id();
        propagate_scene(&mut world);
        let crossed = render(
            &mut probe,
            &world,
            &color,
            "scene-color-opaque-intersection",
        );
        assert_srgb(raster_pixel(&crossed, extent, 30, 48), Vec3::X, 2);
        assert_srgb(raster_pixel(&crossed, extent, 66, 48), Vec3::Y, 2);
        let depth = render(
            &mut probe,
            &world,
            &only,
            "scene-color-opaque-intersection-depth-outline",
        );
        let left = raster_pixel(&depth, extent, 30, 48);
        let right = raster_pixel(&depth, extent, 66, 48);
        assert!(left[0] > 100 && right[0] > 100);
        assert_eq!(left[1], 255);
        assert_eq!(
            right[1], 0,
            "the front green surface must occlude the red outline"
        );

        world.despawn(crossing);
        world.entity_mut(front).insert((
            masked.clone(),
            plane(3.0, 0.0),
            unlit(
                Color::rgb(0.0, 0.0, 1.0),
                MaterialAlphaMode::Mask { cutoff: 0.5 },
            ),
        ));
        propagate_scene(&mut world);
        let mask = render(&mut probe, &world, &only, "scene-color-mask-depth-outline");
        let mask_color = render(&mut probe, &world, &color, "scene-color-mask-color");
        for (x, covered) in [(26, false), (70, true)] {
            let [depth, outline, _, _] = raster_pixel(&mask, extent, x, 48);
            assert_eq!(depth > 100, covered, "{samples:?} x={x}");
            assert_eq!(outline == 255, covered, "{samples:?} x={x}");
            assert_eq!(raster_pixel(&mask_color, extent, x, 48)[2] == 255, covered);
        }
    }
}
