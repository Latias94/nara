use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::model::{MeshAsset, MeshAttributes},
    prelude::*,
};

use super::{offscreen_builder, read_pixels};

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let extent = Extent2d::new(160, 96).unwrap();
    let mut builder = offscreen_builder(app, extent, Some(2))?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut()?;

    let cube = fixture_cube()?;
    let camera = world
        .spawn((
            Camera3d {
                target,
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
            Mesh3d::from_mesh(Arc::clone(&quad)),
            StandardMaterial::from_color(Color::WHITE)
                .roughness(roughness)
                .metallic(metallic),
            Transform3d::from_translation(Vec3::X * x),
        ));
    }
    let mut runner = builder.start()?;
    let delta = Duration::from_millis(16);
    let output = runner.step_frames(10, delta)?;
    let cube_pixels = read_pixels(&runner, output, extent)?;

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

    let panorama = EnvironmentMap::try_equirectangular(64, 32, vec![[0.03, 0.65, 3.0]; 64 * 32])?;
    // The restore capture checks texture reuse separately.
    runner.warm_up_again(2);
    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.entity_mut(camera).insert(panorama);
        })
    })?;
    let output = runner.step(delta)?;
    let panorama_pixels = read_pixels(&runner, output, extent)?;
    let panorama_matte = spot(&panorama_pixels, 42, 48);
    let panorama_polished = spot(&panorama_pixels, 80, 48);
    // Default 3D AgX rolls off 3.0 HDR radiance `[0.03, 0.65, 3.0]` to ~`[142, 192, 239]`.
    if [panorama_matte, panorama_polished].iter().any(|pixel| {
        pixel[2] < 220
            || pixel[2].saturating_sub(pixel[0]) < 85
            || !(pixel[0] < pixel[1] && pixel[1] < pixel[2])
    }) {
        return Err(format!("unexpected HDR panorama IBL: diffuse {panorama_matte:?}, polished {panorama_polished:?}").into());
    }

    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.entity_mut(camera).insert(cube);
        })
    })?;
    let cached = runner.step(delta)?;
    if cached.report.work.created_texture_calls != 0
        || read_pixels(&runner, cached, extent)? != cube_pixels
    {
        return Err("restoring the cubemap allocated textures or changed the image".into());
    }
    let backend = runner.renderer().context().adapter().get_info().backend;
    runner.finish()?;
    println!(
        "{backend:?}: HDR cube sky {sky:?}, diffuse {matte:?}, polished {polished:?}, rough {rough:?}; HDR panorama diffuse {panorama_matte:?}, polished {panorama_polished:?}; eight steady allocation-free frames"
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
    EnvironmentMap::try_cubemap(SIDE as u32, faces)
}
