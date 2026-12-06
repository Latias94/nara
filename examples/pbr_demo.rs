//! A metallic-roughness gallery, a cooked model viewer, and offscreen rendering probes.

use std::{
    error::Error,
    ffi::OsStr,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use nara::{
    asset::model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, SkeletonAsset, SkeletonJoint, VertexSkin,
    },
    core::Affine3A,
    prelude::*,
    render_core::{ExtractedViews, RenderFrameBuilder, ViewDimension, graph::PassId},
    render_wgpu::{
        Bloom2d, GpuContext, PostProcess2d, RenderFrameOutput, RenderPass, RenderPassContext,
        RenderPassRegistry, Renderer, WgpuRenderError, desktop::DesktopPresentation, wgpu,
    },
    render3d::geometry,
};

#[cfg(feature = "scene-cooked")]
#[path = "pbr_demo/cooked.rs"]
mod cooked;
#[path = "pbr_demo/ibl_probe.rs"]
mod ibl_probe;
#[cfg(feature = "scene-cooked")]
#[path = "pbr_demo/imported.rs"]
mod imported;
#[path = "pbr_demo/local_light_probe.rs"]
mod local_light_probe;
#[path = "pbr_demo/msaa_probe.rs"]
mod msaa_probe;
#[path = "pbr_demo/showcase.rs"]
mod showcase;
#[path = "pbr_demo/skin_probe.rs"]
mod skin_probe;
#[cfg(all(feature = "render-2d", feature = "gpu-timestamps"))]
#[path = "pbr_demo/stress.rs"]
mod stress;

struct DemoMesh {
    name: String,
    mesh: Arc<MeshAsset>,
    material: Arc<Material3dAsset>,
    skeleton: Arc<SkeletonAsset>,
    #[cfg(feature = "scene-cooked")]
    animation: Option<[Handle<nara::scene::animation::PropertyAnimationClip>; 2]>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    let mut arguments = std::env::args_os().skip(1);
    let mut mode = arguments.next();
    let first_present = mode.as_deref() == Some(OsStr::new("--verify-first-present"));
    if first_present {
        mode = arguments.next();
    }
    let mode = mode
        .as_deref()
        .map(|mode| mode.to_str().ok_or("expected a valid PBR demo option"))
        .transpose()?;
    if first_present && !matches!(mode, None | Some("--model")) {
        return Err("--verify-first-present accepts only the --model option".into());
    }
    match mode {
        Some("--verify-msaa") => return msaa_probe::verify(app),
        Some("--verify-local-shadows") => return local_light_probe::verify(app),
        Some("--verify-ibl") => return ibl_probe::verify(app),
        Some("--verify-materials") => return showcase::verify(app),
        Some("--verify-model") => {
            #[cfg(feature = "scene-cooked")]
            return imported::verify(app, arguments);
            #[cfg(not(feature = "scene-cooked"))]
            return Err("--verify-model requires the scene-cooked feature".into());
        }
        _ => {}
    }
    if matches!(mode, Some("--verify" | "--verify-cooked" | "--stress")) {
        app.add_plugins(DefaultPlugins::headless())?
            .add_plugins(RenderPlugin::default())?;
        #[cfg(feature = "render-2d")]
        app.add_plugins((
            Camera2dPlugin,
            nara::render_core::image::ImagePreparePlugin,
            nara::render2d::sprite_render::SpriteRenderPlugin,
        ))?;
        if mode == Some("--stress") {
            #[cfg(all(feature = "render-2d", feature = "gpu-timestamps"))]
            return stress::run(app);
            #[cfg(not(all(feature = "render-2d", feature = "gpu-timestamps")))]
            return Err("--stress requires the render-2d and gpu-timestamps features".into());
        }
        let model = if mode == Some("--verify-cooked") {
            #[cfg(feature = "scene-cooked")]
            {
                let path = arguments
                    .next()
                    .ok_or("expected an NPAK archive after --verify-cooked")?;
                cooked::load(&mut app, std::path::Path::new(&path))?
            }
            #[cfg(not(feature = "scene-cooked"))]
            return Err("--verify-cooked requires the scene-cooked feature".into());
        } else {
            procedural_cube()?
        };
        return verify(app, &model);
    }

    match mode {
        None => {
            let (width, height) = showcase::WINDOW_SIZE;
            app.add_plugins(
                DefaultPlugins::new("Nara PBR | Dielectric above metal | Smooth → Rough")
                    .with_window_size(width, height),
            )?;
            showcase::setup(app.world_mut()?, RenderTarget::PrimaryWindow)?;
        }
        Some("--model") => {
            #[cfg(feature = "scene-cooked")]
            imported::show(&mut app, arguments)?;
            #[cfg(not(feature = "scene-cooked"))]
            return Err("--model requires the scene-cooked feature".into());
        }
        Some(mode) => return Err(format!("unknown PBR demo option: {mode}").into()),
    }
    if first_present {
        let deadline = Instant::now() + Duration::from_secs(15);
        app.add_systems(
            Last,
            move |presentation: Res<DesktopPresentation>, mut exit: ResMut<AppExitRequests>| {
                if presentation.latest().is_some() {
                    exit.request_success();
                } else if Instant::now() >= deadline {
                    exit.request_exit();
                }
            },
        )?;
        if app.run()? != AppExit::Success {
            return Err("the PBR window closed or timed out before its first presentation".into());
        }
        println!("First PBR window frame presented");
    } else {
        app.run()?;
    }
    Ok(())
}

fn setup_scene(
    world: &mut World,
    target: RenderTarget,
    model: &DemoMesh,
) -> Result<Entity, Box<dyn Error>> {
    world.insert_resource(PostProcess2d {
        bloom: Some(Bloom2d {
            threshold: 1.05,
            intensity: 0.2,
            radius: 3.0,
        }),
        ..Default::default()
    });
    world.spawn((
        Camera3d {
            target,
            ..Default::default()
        },
        Transform3d {
            translation: Vec3::new(1.45, 1.15, 4.5),
            rotation: Quat::from_rotation_y(0.31) * Quat::from_rotation_x(-0.24),
            ..Default::default()
        },
        Skybox {
            procedural: Some(ProceduralSky {
                zenith: Color::rgb(0.015, 0.045, 0.24),
                horizon: Color::rgb(0.07, 0.14, 0.31),
                ground: Color::rgb(0.20, 0.16, 0.13),
            }),
            ..Default::default()
        },
    ));
    let cube = world.spawn((
        Name::new(model.name.clone()),
        Mesh3d(Arc::clone(&model.mesh)),
        StandardMaterial(Arc::clone(&model.material)),
        Material3d::from_wgsl("fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color * vec3f(0.95, 1.1, 1.0); }")?,
        Transform3d::default(),
    )).id();
    let joint = world.spawn((Transform3d::default(), ChildOf(cube))).id();
    world
        .entity_mut(cube)
        .insert(MeshSkin3d::new(Arc::clone(&model.skeleton), vec![joint])?);
    world.spawn((
        Mesh3d(geometry::plane(Vec2::splat(8.0))?),
        StandardMaterial(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgb(0.36, 0.37, 0.34),
                roughness: 0.7,
                ..Default::default()
            })?
            .into(),
        ),
        Transform3d::from_translation(-0.65 * Vec3::Y),
    ));
    world.spawn((
        DirectionalLight {
            intensity: 2.2,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform3d {
            rotation: Quat::from_rotation_y(-1.95) * Quat::from_rotation_x(-0.65),
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight {
        intensity: 0.25,
        ..Default::default()
    });
    #[cfg(feature = "render-2d")]
    {
        world.spawn((
            Camera2d {
                target,
                viewport_height: 2.0,
                order: 1,
                ..Default::default()
            },
            Transform2d::default(),
        ));
        world.spawn((
            Sprite::from_color(Vec2::new(0.36, 0.22), Color::rgb(0.02, 1.2, 0.04)),
            Transform2d::from_translation(Vec2::new(1.24, 0.65)),
        ));
    }
    Ok(joint)
}

fn procedural_cube() -> Result<DemoMesh, Box<dyn Error>> {
    let cuboid = geometry::cuboid(Vec3::splat(1.3))?;
    let mut streams = cuboid.attributes().clone();
    streams.skin = Some(vec![
        VertexSkin {
            joints: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0]
        };
        cuboid.positions().len()
    ]);
    let mesh = MeshAsset::from_streams(
        cuboid.positions().to_vec(),
        cuboid.indices().clone(),
        streams,
        cuboid.topology(),
        Vec::new(),
    )?;
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Cube joint".into(),
        parent: None,
        inverse_bind: Affine3A::IDENTITY,
        local_transform: Affine3A::IDENTITY,
    }])?;
    mesh.validate_skin(&skeleton)?;
    Ok(DemoMesh {
        name: "Cube".into(),
        mesh: Arc::new(mesh),
        skeleton: Arc::new(skeleton),
        material: Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(1.0, 0.22, 0.06),
            roughness: 0.28,
            metallic: 0.35,
            emissive: Vec3::new(1.55, 0.18, 0.01),
            ..Default::default()
        })?),
        #[cfg(feature = "scene-cooked")]
        animation: None,
    })
}

fn verify(mut app: App, model: &DemoMesh) -> Result<(), Box<dyn Error>> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let context = GpuContext::request(instance, None)?;
    let adapter = context.adapter().get_info();
    let mut renderer = Renderer::new(context.clone());
    let extent = Extent2d::new(256, 144).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let world = app.world_mut()?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    let joint = setup_scene(world, RenderTarget::Image(image.image()), model)?;
    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    renderer.passes_mut().register_view_overlay(
        ViewDimension::ThreeD,
        PassId("demo.depth-probe"),
        DepthProbe,
    )?;
    let mut runtime = RuntimeInstance::start(app)?;
    for index in 1..=10 {
        runtime.drive(Duration::from_millis(17))?;
        let output = render_images(&mut renderer, &runtime, index)?;
        if index > 2
            && (output.report.work.created_texture_calls != 0
                || output.report.work.created_buffer_calls != 0)
        {
            return Err(format!(
                "steady PBR frame {index} allocated resources: {:?}",
                output.report.work
            )
            .into());
        }
        if index == 10 {
            let pixels = read_image(&context, &output, extent)?;
            let pixel = |x: u32, y: u32| pixels[(y * extent.width + x) as usize];
            let (center, sky) = (pixel(extent.width / 2, extent.height / 2), pixel(2, 2));
            if !(center[0] > 150
                && center[0] > center[1]
                && center[1] > center[2]
                && center[3] == 255
                && sky[2] > sky[1]
                && sky[1] > sky[0]
                && sky[3] == 255)
            {
                return Err(
                    format!("unexpected PBR pixels: center {center:?}, sky {sky:?}").into(),
                );
            }
            #[cfg(feature = "render-2d")]
            {
                let sprite = pixel(217, 25);
                let [red, green, blue, alpha] = sprite.map(u16::from);
                if !(green > 150 && green > red + 40 && green > blue + 40 && alpha == 255) {
                    return Err(
                        format!("unexpected 2D sprite over the 3D image: {sprite:?}").into(),
                    );
                }
            }
            drop(output);
            runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    for mut light in world.query::<&mut DirectionalLight>().iter_mut(world) {
                        light.shadows_enabled = false;
                    }
                })
            })?;
            runtime.drive(Duration::from_millis(17))?;
            let unshadowed = read_image(
                &context,
                &render_images(&mut renderer, &runtime, index + 1)?,
                extent,
            )?;
            let shadow_texels = pixels
                .iter()
                .zip(&unshadowed)
                .filter(|(shadow, lit)| {
                    u16::from(lit[0]) >= u16::from(shadow[0]) + 5
                        && u16::from(lit[1]) >= u16::from(shadow[1]) + 5
                })
                .count();
            if shadow_texels < 8 {
                return Err(format!(
                    "expected a visible cascade shadow, found {shadow_texels} shadowed pixels"
                )
                .into());
            }
            let moved = move_joint(&mut runtime, joint, model)?;
            let skinned = read_image(
                &context,
                &render_images(&mut renderer, &runtime, index + 2)?,
                extent,
            )?;
            let new_position = runtime
                .world()
                .resource::<ExtractedViews>()
                .as_slice()
                .iter()
                .find_map(|view| view.world_to_viewport_3d(moved))
                .ok_or("missing 3D projection for the skinned model")?;
            let moved_pixel = *skinned
                .get((new_position.y as u32 * extent.width + new_position.x as u32) as usize)
                .ok_or("the skinned model moved outside the probe image")?;
            let original_pixel =
                skinned[((extent.height / 2) * extent.width + extent.width / 2) as usize];
            if moved_pixel[0] < 150
                || moved_pixel[0] <= moved_pixel[1]
                || u16::from(original_pixel[0]) + 30 >= u16::from(center[0])
            {
                return Err(format!("joint translation left incorrect pixels: moved {moved_pixel:?}, original {original_pixel:?}").into());
            }
            println!(
                "{:?} {}: PBR center {center:?}, sky {sky:?}, skinned {moved_pixel:?}, {shadow_texels} shadowed pixels, 8 steady allocation-free frames",
                adapter.backend, adapter.name
            );
        } else {
            context.device().poll(wgpu::PollType::Wait {
                submission_index: Some(output.report.submission),
                timeout: Some(Duration::from_secs(10)),
            })?;
        }
    }
    renderer.check_errors()?;
    runtime.finish()?;
    skin_probe::verify(&mut renderer)?;
    Ok(())
}

struct DepthProbe;

impl RenderPass for DepthProbe {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if context
            .active_view()
            .and_then(|view| view.mapping_3d())
            .is_none()
            || context.view_depth().is_none_or(|depth| {
                depth.extent != context.target.extent
                    || depth.format != wgpu::TextureFormat::Depth32Float
            })
        {
            return Err(WgpuRenderError::InvalidTarget("missing 3D view depth"));
        }
        let _pass = context
            .begin_color_pass_with_view_depth("PBR depth overlay", wgpu::LoadOp::Load)
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D overlay pass"))?;
        Ok(())
    }
}

fn move_joint(
    runtime: &mut RuntimeInstance,
    joint: Entity,
    model: &DemoMesh,
) -> Result<Vec3, Box<dyn Error>> {
    #[cfg(feature = "scene-cooked")]
    if let Some(clip) = model.animation {
        return cooked::animate(runtime, joint, clip);
    }
    let _ = model;
    let moved = Vec3::new(1.55, 0.0, 0.0);
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world
                .get_mut::<Transform3d>(joint)
                .expect("demo joint exists")
                .translation = moved;
        })
    })?;
    runtime.drive(Duration::from_millis(17))?;
    Ok(moved)
}

fn render_images(
    renderer: &mut Renderer,
    runtime: &RuntimeInstance,
    index: u64,
) -> Result<RenderFrameOutput, Box<dyn Error>> {
    let world = runtime.world();
    let views = world.resource::<ExtractedViews>();
    let mut frame = RenderFrameBuilder::new(runtime.generation().into(), index, views);
    frame.add_image_targets(views.image_targets());
    Ok(renderer.render_frame(world, &frame.build()?, &[])?)
}

fn read_image(
    context: &GpuContext,
    output: &RenderFrameOutput,
    extent: Extent2d,
) -> Result<Vec<[u8; 4]>, Box<dyn Error>> {
    let [(_, image)] = output.images.as_slice() else {
        return Err("expected one rendered image".into());
    };
    let texture = image.native_texture().ok_or("image lease has no texture")?;
    let row = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = context.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("pbr demo readback"),
        size: u64::from(row) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = context.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    let submission = context.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
    context.device().poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(Duration::from_secs(10)),
    })?;
    receiver.recv_timeout(Duration::from_secs(5))??;
    let bytes = buffer.slice(..).get_mapped_range()?;
    Ok(bytes
        .chunks_exact(row as usize)
        .flat_map(|row| row[..extent.width as usize * 4].chunks_exact(4))
        .map(|pixel| pixel.try_into().unwrap())
        .collect())
}
