use std::sync::Arc;

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MeshAsset, MeshAttributes,
};
use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};

use crate::{
    Camera3d, Gpu3dPass, Material3d, Mesh3d, MsaaSamples, Projection3d, StandardMaterial,
    vfx::{Decal3d, DecalCoverage3d},
};

use super::readback::{read_image, wait_for_submission};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn decals_project_onto_visible_opaque_depth_before_translucency() {
    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    let color = |rgb: &str| {
        Material3d::from_wgsl(&format!(
            "fn material_color(input: MaterialInput) -> vec3f {{ return vec3f({rgb}); }}"
        ))
        .unwrap()
    };
    world.spawn((rect(Vec2::splat(-0.9), Vec2::splat(0.9), 0.0), color("0.2")));
    world.spawn((
        rect(Vec2::new(-0.55, -0.16), Vec2::new(-0.25, 0.16), 0.30),
        color("0.0, 0.25, 0.30"),
    ));
    let glass = world
        .spawn((
            rect(Vec2::new(0.25, -0.16), Vec2::new(0.55, 0.16), 0.25),
            color("0.0, 0.0, 1.0"),
            StandardMaterial(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::rgba(1.0, 1.0, 1.0, 0.5),
                    alpha_mode: MaterialAlphaMode::Blend,
                    ..Default::default()
                })
                .unwrap(),
            )),
        ))
        .id();
    let camera = world.spawn(Camera3d::default()).id();
    let decal = world
        .spawn(Decal3d {
            half_extents: Vec3::new(0.68, 0.35, 0.04),
            color: Color::rgb(1.0, 0.0, 0.0),
            coverage: DecalCoverage3d::Box { feather: 0.0 },
            order: 0,
        })
        .id();
    register_spatial_3d(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    spatial.run(&mut world);
    let extent = Extent2d::new(88, 80).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let viewport = ViewportRect::new(7, 9, 64, 64).unwrap();
    let view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: Projection3d::Orthographic {
            viewport_height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let mut views = ExtractedViews::default();
    views.push(view);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap()
    };
    let at = |x, y| {
        let raster = view.world_to_viewport_3d(Vec3::new(x, y, 0.0)).unwrap();
        (raster.y as u32 * extent.width + raster.x as u32) as usize
    };
    for (frame, msaa) in [(1, MsaaSamples::Off), (2, MsaaSamples::X4)] {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = msaa;
        let (output, _) = render(&mut renderer, &world, frame);
        let pixels = read_image(&gpu, &output);
        let hit = pixels[at(0.0, 0.0)];
        let hidden = pixels[at(-0.4, 0.0)];
        let glass = pixels[at(0.4, 0.0)];
        let outside = pixels[at(0.0, 0.65)];
        assert_eq!(hit, [255, 0, 0, 255]);
        assert!(
            hidden[0] == 0 && hidden[1] > 100 && hidden[2] > hidden[1],
            "{msaa:?}: {hidden:?}"
        );
        assert!(
            glass[0].abs_diff(188) <= 2 && glass[1] == 0 && glass[2].abs_diff(188) <= 2,
            "{msaa:?}: {glass:?}"
        );
        assert!(
            outside[0] > 100 && outside[0] == outside[1] && outside[1] == outside[2],
            "{msaa:?}: {outside:?}"
        );
        if msaa == MsaaSamples::X4 {
            let edge = pixels[at(-0.55, 0.0)];
            assert!(edge[0] > 100 && edge[0] < 245 && edge[2] > 60, "{edge:?}");
        }
    }
    for frame in 3..=10 {
        let (output, report) = render(&mut renderer, &world, frame);
        drop(output);
        wait_for_submission(&gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.created_texture_calls, 0);
    }
    // With no transparent pass and all decals outside this camera, the decal step still
    // resolves the loaded multisampled opaque color into the destination.
    world.despawn(glass);
    world.get_mut::<Transform3d>(decal).unwrap().translation.x = 40.0;
    spatial.run(&mut world);
    let (output, _) = render(&mut renderer, &world, 11);
    let pixels = read_image(&gpu, &output);
    assert_eq!(pixels[at(0.0, 0.0)], pixels[at(0.0, 0.65)]);
    assert!(pixels[at(0.0, 0.0)][0] > 100);
    renderer.check_errors().unwrap();
}

fn rect(min: Vec2, max: Vec2, z: f32) -> Mesh3d {
    Mesh3d(Arc::new(
        MeshAsset::new(
            [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                .map(|point| point.extend(z))
                .to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                ..Default::default()
            },
        )
        .unwrap(),
    ))
}
