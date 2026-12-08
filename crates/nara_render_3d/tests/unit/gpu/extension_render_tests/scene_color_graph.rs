use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor};
use nara_render_core::gpu::{RenderViewPass, ViewGraph};

use crate::{Material3d, Material3dOptions, MaterialLayoutTier};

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
        let decals = crate::gpu::schedule::has_decals(&self.renderer, batches, false);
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
