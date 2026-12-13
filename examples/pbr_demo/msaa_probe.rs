use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::model::{MeshAsset, MeshAttributes},
    core::Vec4,
    prelude::*,
    render_core::{RenderFrameTarget, ViewportRect, graph::PassId},
};

use super::{offscreen_builder, read_pixels, start_with_depth_probe};

#[derive(MaterialParameters)]
struct ProbeParameters {
    #[material(id = "probe.tint")]
    tint: Vec4,
}

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    #[cfg(feature = "render-2d")]
    app.add_plugins((
        nara::render_core::image::ImagePreparePlugin,
        nara::render2d::sprite_render::SpriteRenderPlugin,
    ))?;
    let extent = Extent2d::new(64, 64).unwrap();
    let mut builder = offscreen_builder(app, extent, Some(1))?;
    let image = builder.primary_image();
    let target = RenderTarget::Image(image.image());
    let world = builder.app_mut().world_mut()?;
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
    let material = StandardMaterial::default();
    let custom = Material3d::from_parameters(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return material_parameters.tint.rgb; }",
        &ProbeParameters { tint: Vec4::Y },
    )?;
    let [left, _, _] = [-0.46, 0.46, 5.0].map(|offset| {
        world
            .spawn((
                Mesh3d::from_mesh(Arc::clone(&triangle)),
                material.clone(),
                custom.clone(),
                Transform3d::from_translation(Vec3::X * offset),
            ))
            .id()
    });

    let mut runner = start_with_depth_probe(builder, PassId("demo.msaa-depth-probe"))?;
    let delta = Duration::from_millis(16);
    runner.runtime_mut().drive(delta)?;
    #[cfg(feature = "render-2d")]
    {
        use nara::render_core::{ExtractedViews, ViewDimension};
        let views = runner
            .runtime()
            .world()
            .resource::<ExtractedViews>()
            .as_slice();
        let expected = [
            ViewDimension::TwoD,
            ViewDimension::ThreeD,
            ViewDimension::TwoD,
        ];
        if !views.iter().map(|view| view.dimension()).eq(expected) {
            return Err("expected two 2D views and one 3D view in the mixed MSAA probe".into());
        }
    }
    let output = runner.render_current()?;
    let reference = read_pixels(&runner, output, extent)?;
    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.get_mut::<Camera3d>(camera).unwrap().msaa = MsaaSamples::X4;
        })
    })?;
    runner.warm_up_again(2);

    let target = RenderFrameTarget::Image(image);
    let mut softened = 0;
    let mut covered_halves = [0, 0];
    let pixel_index = |x: usize, y: usize| y * extent.width as usize + x;
    let [left_index, right_index] = [pixel_index(23, 32), pixel_index(41, 32)];
    let mut right_before = [0; 4];
    for frame in 2..=11 {
        let output = runner.step(delta)?;
        if output.report.world_instances(target) != 2 {
            return Err("expected two visible mesh instances after frustum culling".into());
        }
        if frame < 11 {
            continue;
        }

        let pixels = read_pixels(&runner, output, extent)?;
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
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<Material3d>(left)
                    .unwrap()
                    .set_parameters(&ProbeParameters { tint: Vec4::X })
            })
        })?
        .output?;
    runner.warm_up_again(1);
    let output = runner.step(delta)?;
    let recolored = read_pixels(&runner, output, extent)?;
    let (left_red, right_green) = (recolored[left_index], recolored[right_index]);
    // Default 3D AgX tone mapping maps pure linear red `(1, 0, 0)` to ~`[220, 56, 56]`.
    if left_red[0] < 200
        || left_red[1] > 80
        || left_red[0].saturating_sub(left_red[1].max(left_red[2])) < 140
        || right_green[1] < 200
        || right_green != right_before
    {
        return Err(format!(
            "typed material update affected the wrong instance: {left_red:?}, {right_green:?}"
        )
        .into());
    }
    let backend = runner.renderer().context().adapter().get_info().backend;
    runner.finish()?;
    println!(
        "{backend:?}: 4x MSAA softened {softened} edge pixels, preserved the prior viewport, drew two visible instances, changed one typed material, and reused all GPU buffers and textures over eight frames"
    );
    Ok(())
}
