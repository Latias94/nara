use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
    prelude::*,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
};

use super::{read_image, render_images};

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let mut renderer = Renderer::new(gpu.clone());
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let world = app.world_mut()?;
    let extent = Extent2d::new(160, 96).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    world.resource_mut::<RenderImageTargets>().insert(image);

    let cube = fixture_cube()?;
    let camera = world
        .spawn((
            Camera3d {
                target: RenderTarget::Image(image.image()),
                projection: Projection3d::Orthographic {
                    viewport_height: 2.0,
                    near: 0.1,
                    far: 10.0,
                },
                ..Default::default()
            },
            Transform3d::from_translation(2.0 * Vec3::Z),
            cube.clone(),
        ))
        .id();
    let quad = Arc::new(MeshAsset::new(
        vec![
            Vec3::new(-0.30, -0.30, 0.0),
            Vec3::new(0.30, -0.30, 0.0),
            Vec3::new(0.30, 0.30, 0.0),
            Vec3::new(-0.30, 0.30, 0.0),
        ],
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            ..Default::default()
        },
    )?);
    for (x, metallic, roughness) in [(-0.8, 0.0, 1.0), (0.0, 1.0, 0.07), (0.8, 1.0, 1.0)] {
        world.spawn((
            Mesh3d(Arc::clone(&quad)),
            StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
                base_color: Color::WHITE,
                metallic,
                roughness,
                ..Default::default()
            })?)),
            Transform3d::from_translation(Vec3::X * x),
        ));
    }
    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    let mut runtime = RuntimeInstance::start(app)?;

    let mut cube_pixels = Vec::new();
    for frame in 1..=10 {
        runtime.drive(Duration::from_millis(16))?;
        let output = render_images(&mut renderer, &runtime, frame)?;
        if frame > 2
            && (output.report.work.created_buffer_calls != 0
                || output.report.work.created_texture_calls != 0)
        {
            return Err(format!(
                "warmed IBL allocated GPU resources: {:?}",
                output.report.work
            )
            .into());
        }
        if frame < 10 {
            gpu.device().poll(wgpu::PollType::Wait {
                submission_index: Some(output.report.submission),
                timeout: Some(Duration::from_secs(10)),
            })?;
        } else {
            cube_pixels = read_image(&gpu, &output, extent)?;
        }
    }

    let spot = |pixels: &[[u8; 4]], x: usize, y: usize| pixels[y * extent.width as usize + x];
    let matte = spot(&cube_pixels, 42, 48);
    let polished = spot(&cube_pixels, 80, 48);
    let rough = spot(&cube_pixels, 118, 48);
    let sky = spot(&cube_pixels, 80, 12);
    if matte[1] < 80
        || sky[2] < 220
        || polished[0] < 220
        || polished[0].saturating_sub(rough[0]) < 32
    {
        return Err(format!("unexpected cubemap IBL: sky {sky:?}, diffuse {matte:?}, polished {polished:?}, rough {rough:?}").into());
    }

    let panorama = EnvironmentMap::equirectangular(64, 32, vec![[0.03, 0.65, 3.0]; 64 * 32])?;
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.entity_mut(camera).insert(panorama);
        })
    })?;
    runtime.drive(Duration::from_millis(16))?;
    let panorama_pixels = read_image(&gpu, &render_images(&mut renderer, &runtime, 11)?, extent)?;
    let panorama_matte = spot(&panorama_pixels, 42, 48);
    let panorama_polished = spot(&panorama_pixels, 80, 48);
    if [panorama_matte, panorama_polished]
        .iter()
        .any(|pixel| pixel[2] < 220 || pixel[2].saturating_sub(pixel[0]) < 100)
    {
        return Err(format!("unexpected HDR panorama IBL: diffuse {panorama_matte:?}, polished {panorama_polished:?}").into());
    }

    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.entity_mut(camera).insert(cube);
        })
    })?;
    runtime.drive(Duration::from_millis(16))?;
    let cached = render_images(&mut renderer, &runtime, 12)?;
    if cached.report.work.created_texture_calls != 0
        || read_image(&gpu, &cached, extent)? != cube_pixels
    {
        return Err("restoring the cubemap allocated textures or changed the image".into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: HDR cube sky {sky:?}, diffuse {matte:?}, polished {polished:?}, rough {rough:?}; HDR panorama diffuse {panorama_matte:?}, polished {panorama_polished:?}; eight steady allocation-free frames",
        gpu.adapter().get_info().backend,
    );
    Ok(())
}

fn fixture_cube() -> Result<EnvironmentMap, nara::render3d::EnvironmentMapError> {
    const SIDE: usize = 32;
    let mut faces = std::array::from_fn(|_| vec![[0.02, 0.02, 0.01]; SIDE * SIDE]);
    faces[2].fill([0.04, 2.0, 0.1]);
    faces[5].fill([0.02, 0.05, 4.0]);
    for y in 12..20 {
        for x in 12..20 {
            faces[4][y * SIDE + x] = [6.0, 0.05, 0.05];
        }
    }
    EnvironmentMap::cubemap(SIDE as u32, faces)
}
