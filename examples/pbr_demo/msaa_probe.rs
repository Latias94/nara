use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
    core::Vec4,
    prelude::*,
    render_core::{RenderFrameTarget, ViewDimension, ViewportRect, graph::PassId},
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
};

use super::{DepthProbe, read_image, render_images};

#[derive(MaterialParameters)]
struct ProbeParameters {
    #[material(id = "probe.tint")]
    tint: Vec4,
}

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let mut renderer = Renderer::new(gpu.clone());
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    #[cfg(feature = "render-2d")]
    app.add_plugins((
        Camera2dPlugin,
        nara::render_core::image::ImagePreparePlugin,
        nara::render2d::sprite_render::SpriteRenderPlugin,
    ))?;
    let world = app.world_mut()?;
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    let target = RenderTarget::Image(image.image());
    #[cfg(feature = "render-2d")]
    for (order, clear_color) in [(-1, Some(Color::rgb(0.0, 0.0, 0.32))), (1, None)] {
        world.spawn((
            Camera2d {
                target,
                clear_color,
                order,
                ..Default::default()
            },
            Transform2d::default(),
        ));
    }
    #[cfg(not(feature = "render-2d"))]
    world.spawn((
        Camera3d {
            target,
            clear_color: Some(Color::rgb(0.0, 0.0, 0.32)),
            order: -1,
            ..Default::default()
        },
        Transform3d::from_translation(Vec3::Z * -2.0),
    ));

    let viewport = ViewportRect::new(12, 10, 40, 40).unwrap();
    let camera = world
        .spawn((
            Camera3d {
                target,
                viewport: Some(viewport),
                projection: Projection3d::Orthographic {
                    viewport_height: 2.0,
                    near: 0.1,
                    far: 10.0,
                },
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::Z * 2.0),
        ))
        .id();
    let triangle = Arc::new(MeshAsset::new(
        vec![
            Vec3::new(-0.38, -0.43, 0.0),
            Vec3::new(0.36, -0.43, 0.0),
            Vec3::new(0.27, 0.47, 0.0),
        ],
        vec![0, 1, 2],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3]),
            ..Default::default()
        },
    )?);
    let material = Arc::new(Material3dAsset::new(Material3dDescriptor::default())?);
    let custom = Material3d::from_parameters(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return material_parameters.tint.rgb; }",
        &ProbeParameters { tint: Vec4::Y },
    )?;
    let [left, _, _] = [-0.46, 0.46, 5.0].map(|offset| {
        world
            .spawn((
                Mesh3d(Arc::clone(&triangle)),
                StandardMaterial(Arc::clone(&material)),
                custom.clone(),
                Transform3d::from_translation(Vec3::X * offset),
            ))
            .id()
    });

    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    renderer.passes_mut().register_view_overlay(
        ViewDimension::ThreeD,
        PassId("demo.msaa-depth-probe"),
        DepthProbe,
    )?;
    let mut runtime = RuntimeInstance::start(app)?;
    runtime.drive(Duration::from_millis(16))?;
    #[cfg(feature = "render-2d")]
    {
        use nara::render_core::ExtractedViews;
        let views = runtime.world().resource::<ExtractedViews>().as_slice();
        let expected = [
            ViewDimension::TwoD,
            ViewDimension::ThreeD,
            ViewDimension::TwoD,
        ];
        if !views.iter().map(|view| view.dimension()).eq(expected) {
            return Err("expected two 2D views and one 3D view in the mixed MSAA probe".into());
        }
    }
    let reference = read_image(&gpu, &render_images(&mut renderer, &runtime, 1)?, extent)?;
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.get_mut::<Camera3d>(camera).unwrap().msaa = MsaaSamples::X4;
        })
    })?;

    let target = RenderFrameTarget::Image(image);
    let mut softened = 0;
    let mut covered_halves = [0, 0];
    let pixel_index = |x: usize, y: usize| y * extent.width as usize + x;
    let [left_index, right_index] = [pixel_index(23, 32), pixel_index(41, 32)];
    let mut right_before = [0; 4];
    for frame in 2..=11 {
        runtime.drive(Duration::from_millis(16))?;
        let output = render_images(&mut renderer, &runtime, frame)?;
        if output.report.world_instances(target) != 2 {
            return Err("expected two visible mesh instances after frustum culling".into());
        }
        if frame >= 4
            && (output.report.work.created_buffer_calls != 0
                || output.report.work.created_texture_calls != 0)
        {
            return Err(format!(
                "warmed 4x MSAA allocated GPU resources: {:?}",
                output.report.work
            )
            .into());
        }
        if frame < 11 {
            gpu.device().poll(wgpu::PollType::Wait {
                submission_index: Some(output.report.submission),
                timeout: Some(Duration::from_secs(10)),
            })?;
            continue;
        }

        let pixels = read_image(&gpu, &output, extent)?;
        right_before = pixels[right_index];
        for (index, (&pixel, &before)) in pixels.iter().zip(&reference).enumerate() {
            let index = index as u32;
            let (x, y) = (index % extent.width, index / extent.width);
            if !(12..52).contains(&x) || !(10..50).contains(&y) {
                if pixel != before {
                    return Err(format!(
                        "MSAA changed the preceding view at ({x}, {y}): {before:?} to {pixel:?}"
                    )
                    .into());
                }
            } else if pixel[1] > 200 {
                covered_halves[usize::from(x >= 32)] += 1;
            }
            if (32..200).contains(&pixel[1]) && (before[1] == 0 || before[1] > 200) {
                softened += 1;
            }
        }
    }
    if softened < 16 || covered_halves.iter().any(|&count| count < 16) {
        return Err(format!("missing MSAA edge coverage or static instances: {softened} edge pixels, {covered_halves:?} filled pixels").into());
    }
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<Material3d>(left)
                    .unwrap()
                    .set_parameters(&ProbeParameters { tint: Vec4::X })
            })
        })?
        .output?;
    runtime.drive(Duration::from_millis(16))?;
    let recolored = read_image(&gpu, &render_images(&mut renderer, &runtime, 12)?, extent)?;
    let (left_red, right_green) = (recolored[left_index], recolored[right_index]);
    if left_red[0] < 200 || left_red[1] > 32 || right_green[1] < 200 || right_green != right_before
    {
        return Err(format!(
            "typed material update affected the wrong instance: {left_red:?}, {right_green:?}"
        )
        .into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: 4x MSAA softened {softened} edge pixels, preserved the prior viewport, drew two visible instances, changed one typed material, and reused all GPU buffers and textures over eight frames",
        gpu.adapter().get_info().backend,
    );
    Ok(())
}
