//! A metallic-roughness gallery, a cooked model viewer, and offscreen rendering probes.

use nara::prelude::*;
use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    ffi::OsStr,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(not(target_arch = "wasm32"))]
use nara::{
    asset::model::{MeshAsset, SkeletonAsset, SkeletonJoint, VertexSkin},
    core::Affine3A,
    render_core::{ExtractedViews, ViewDimension, graph::PassId},
    render_wgpu::{
        BloomSettings, OffscreenRunner, OffscreenRunnerBuilder, OffscreenRunnerConfig,
        RenderFrameOutput, RenderPass, RenderPassContext, WgpuRenderError,
        desktop::DesktopPresentation, wgpu,
    },
    render3d::geometry,
};

#[cfg(all(feature = "scene-cooked", not(target_arch = "wasm32")))]
#[path = "pbr_demo/cooked.rs"]
mod cooked;
#[cfg(not(target_arch = "wasm32"))]
#[path = "pbr_demo/ibl_probe.rs"]
mod ibl_probe;
#[cfg(all(feature = "scene-cooked", not(target_arch = "wasm32")))]
#[path = "pbr_demo/imported.rs"]
mod imported;
#[cfg(not(target_arch = "wasm32"))]
#[path = "pbr_demo/local_light_probe.rs"]
mod local_light_probe;
#[cfg(not(target_arch = "wasm32"))]
#[path = "pbr_demo/msaa_probe.rs"]
mod msaa_probe;
#[path = "common/showcase_render_modes.rs"]
mod render_modes;
#[path = "pbr_demo/showcase.rs"]
mod showcase;
#[cfg(not(target_arch = "wasm32"))]
#[path = "common/showcase_verify.rs"]
mod showcase_verify;
#[cfg(not(target_arch = "wasm32"))]
#[path = "pbr_demo/skin_probe.rs"]
mod skin_probe;
#[cfg(all(
    feature = "render-2d",
    feature = "gpu-timestamps",
    not(target_arch = "wasm32")
))]
#[path = "pbr_demo/stress.rs"]
mod stress;

#[cfg(not(target_arch = "wasm32"))]
const DEPTH_PROBE_PASS: PassId = PassId("demo.depth-probe");

#[cfg(not(target_arch = "wasm32"))]
struct DemoMesh {
    name: String,
    mesh: Arc<MeshAsset>,
    material: StandardMaterial,
    skeleton: Arc<SkeletonAsset>,
    #[cfg(feature = "scene-cooked")]
    animation: Option<[Handle<nara::animation::PropertyAnimationClip>; 2]>,
}

#[cfg(not(target_arch = "wasm32"))]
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
    if let Some(flag) = mode
        && !matches!(
            flag,
            "--verify" | "--model" | "--verify-model" | "--verify-cooked"
        )
        && arguments.len() > 0
    {
        return Err(format!("{flag} does not accept trailing arguments").into());
    }
    match mode {
        Some("--help" | "-h") => {
            println!("Usage: pbr_demo [--verify [--output-dir DIR] | --verify-materials | --verify-msaa | --verify-local-shadows | --verify-ibl | --verify-cooked ARCHIVE | --stress]
       pbr_demo [--verify-first-present] [--model UUID [ARCHIVE]]
       pbr_demo --verify-model UUID [ARCHIVE]");
            return Ok(());
        }
        Some("--verify") if arguments.len() > 0 => {
            match (arguments.next(), arguments.next(), arguments.next()) {
                (Some(flag), Some(dir), None) if flag == "--output-dir" && !dir.is_empty() => {
                    return showcase::capture(app, std::path::Path::new(&dir));
                }
                _ => return Err("expected --verify --output-dir DIR".into()),
            }
        }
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
        app.add_plugins(DefaultPlugins::offscreen())?;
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
                if arguments.next().is_some() {
                    return Err("--verify-cooked accepts exactly one archive".into());
                }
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
        None => setup_gallery(&mut app)?,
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

#[cfg(not(target_arch = "wasm32"))]
fn setup_scene(
    world: &mut World,
    target: RenderTarget,
    model: &DemoMesh,
) -> Result<Entity, Box<dyn Error>> {
    world.spawn((
        BloomSettings {
            threshold: 1.05,
            intensity: 0.2,
            radius: 3.0,
            ..Default::default()
        },
        Camera {
            target,
            ..Camera::pbr_3d()
        },
        Transform {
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
        Mesh3d::from_mesh(Arc::clone(&model.mesh)),
        model.material.clone(),
        ShaderMaterial3d::from_wgsl("fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color * vec3f(0.95, 1.1, 1.0); }")?,
        Transform::default(),
    )).id();
    let joint = world.spawn((Transform::default(), ChildOf(cube))).id();
    world
        .entity_mut(cube)
        .insert(MeshSkin3d::new(Arc::clone(&model.skeleton), vec![joint])?);
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(8.0))?),
        StandardMaterial::matte(Color::rgb(0.36, 0.37, 0.34), 0.7),
        Transform::from_translation(-0.65 * Vec3::Y),
    ));
    world.spawn((
        DirectionalLight {
            intensity: 2.2,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform {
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
            Camera {
                target,
                projection: CameraProjection::Orthographic {
                    height: 2.0,
                    zoom: 1.,
                    near: 0.1,
                    far: 1000.,
                },
                order: 1,
                ..Camera::flat_2d()
            },
            Transform::default(),
        ));
        world.spawn((
            Sprite::from_color(Vec2::new(0.36, 0.22), Color::rgb(0.02, 1.2, 0.04)),
            Transform::from_translation(Vec2::new(1.24, 0.65).extend(0.0)),
        ));
    }
    Ok(joint)
}

#[cfg(not(target_arch = "wasm32"))]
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
        material: StandardMaterial::from_color(Color::rgb(1.0, 0.22, 0.06))
            .roughness(0.28)
            .metallic(0.35)
            .emissive(Vec3::new(1.55, 0.18, 0.01)),
        #[cfg(feature = "scene-cooked")]
        animation: None,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn verify(app: App, model: &DemoMesh) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(256, 144).unwrap();
    let mut builder = offscreen_builder(app, extent, Some(2))?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let joint = setup_scene(builder.app_mut().world_mut()?, target, model)?;
    let mut runner = start_with_depth_probe(builder, DEPTH_PROBE_PASS)?;

    let delta = Duration::from_millis(17);
    let output = runner.step_frames(10, delta)?;
    let pixels = read_pixels(&runner, output, extent)?;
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
        return Err(format!("unexpected PBR pixels: center {center:?}, sky {sky:?}").into());
    }
    #[cfg(feature = "render-2d")]
    {
        let sprite = pixel(217, 25);
        let [red, green, blue, alpha] = sprite.map(u16::from);
        if !(green > 150 && green > red + 40 && green > blue + 40 && alpha == 255) {
            return Err(format!("unexpected 2D sprite over the 3D image: {sprite:?}").into());
        }
    }

    runner.warm_up_again(2);
    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            for mut light in world.query::<&mut DirectionalLight>().iter_mut(world) {
                light.shadows_enabled = false;
            }
        })
    })?;
    let output = runner.step(delta)?;
    let unshadowed = read_pixels(&runner, output, extent)?;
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

    let moved = move_joint(runner.runtime_mut(), joint, model)?;
    let output = runner.render_current()?;
    let skinned = read_pixels(&runner, output, extent)?;
    let new_position = runner
        .runtime()
        .world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find_map(|view| view.world_to_viewport_3d(moved))
        .ok_or("missing 3D projection for the skinned model")?;
    let moved_pixel = *skinned
        .get((new_position.y as u32 * extent.width + new_position.x as u32) as usize)
        .ok_or("the skinned model moved outside the probe image")?;
    let original_pixel = skinned[((extent.height / 2) * extent.width + extent.width / 2) as usize];
    if moved_pixel[0] < 150
        || moved_pixel[0] <= moved_pixel[1]
        || u16::from(original_pixel[0]) + 30 >= u16::from(center[0])
    {
        return Err(format!("joint translation left incorrect pixels: moved {moved_pixel:?}, original {original_pixel:?}").into());
    }
    let adapter = runner.renderer().context().adapter().get_info();
    println!(
        "{:?} {}: PBR center {center:?}, sky {sky:?}, skinned {moved_pixel:?}, {shadow_texels} shadowed pixels, 8 steady allocation-free frames",
        adapter.backend, adapter.name
    );
    skin_probe::verify(runner.into_renderer()?)
}

#[cfg(not(target_arch = "wasm32"))]
fn start_with_depth_probe(
    builder: OffscreenRunnerBuilder,
    pass: PassId,
) -> Result<OffscreenRunner, Box<dyn Error>> {
    builder.start_with(|renderer, _| {
        renderer
            .passes_mut()
            .register_view_overlay(ViewDimension::ThreeD, pass, DepthProbe)?;
        Ok(())
    })
}

#[cfg(not(target_arch = "wasm32"))]
struct DepthProbe;

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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
                .get_mut::<Transform>(joint)
                .expect("demo joint exists")
                .translation = moved;
        })
    })?;
    runtime.drive(Duration::from_millis(17))?;
    Ok(moved)
}

#[cfg(not(target_arch = "wasm32"))]
fn offscreen_builder(
    app: App,
    extent: Extent2d,
    steady_after: Option<u64>,
) -> Result<OffscreenRunnerBuilder, Box<dyn Error>> {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let device_type = gpu.adapter().get_info().device_type;
    Ok(OffscreenRunner::builder(
        gpu,
        app,
        extent,
        offscreen_config(steady_after, device_type),
    )?)
}

#[cfg(not(target_arch = "wasm32"))]
fn offscreen_config(
    steady_after: Option<u64>,
    device_type: wgpu::DeviceType,
) -> OffscreenRunnerConfig {
    let defaults = OffscreenRunnerConfig::default();
    let timeout = showcase_verify::submission_timeout(device_type, defaults.gpu_timeout);
    OffscreenRunnerConfig {
        warmup_frames: steady_after.unwrap_or_default(),
        assert_zero_steady_allocations: steady_after.is_some(),
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..defaults
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn read_pixels(
    runner: &OffscreenRunner,
    output: RenderFrameOutput,
    extent: Extent2d,
) -> Result<Vec<[u8; 4]>, Box<dyn Error>> {
    let [(packet, _)] = output.images.as_slice() else {
        return Err("expected one rendered image".into());
    };
    if packet.extent() != extent {
        return Err("unexpected rendered image extent".into());
    }
    let rgba = runner.readback_primary(&output)?;
    Ok(rgba.as_chunks::<4>().0.to_vec())
}

fn setup_gallery(app: &mut App) -> Result<(), Box<dyn Error>> {
    let (width, height) = showcase::WINDOW_SIZE;
    app.add_plugins(
        DefaultPlugins::new(
            "Nara PBR | Dielectric above metal | Smooth → Rough | P Shadows | O Glass",
        )
        .with_window_size(width, height),
    )?;
    showcase::setup(app.world_mut()?, RenderTarget::PrimaryWindow)?;
    install_gallery_controls(app)?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn interactive() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    setup_gallery(&mut app)?;
    app.run()?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[path = "common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

fn install_gallery_controls(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<TransparencyMode>()?
        .add_systems(Update, gallery_controls)?;
    Ok(())
}

fn gallery_controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut filter: ResMut<ShadowFilterMode>,
    mut transparency: ResMut<TransparencyMode>,
    mut lighting: Local<bool>,
    mut glass: Local<bool>,
    mut commands: Commands,
) -> SystemResult {
    if keys.just_pressed(KeyCode::KeyP) {
        if !*lighting {
            let backdrop = nara::render3d::geometry::quad(Vec2::new(4.5, 3.4))?;
            commands.spawn((
                Mesh3d::from_mesh(backdrop),
                StandardMaterial::matte(Color::rgb(0.34, 0.36, 0.40), 0.8),
                Transform::from_xyz(0.0, 0.0, -0.85),
                NotShadowCaster,
            ));
            commands.spawn((
                DirectionalLight {
                    shadows_enabled: true,
                    intensity: 2.0,
                    ..Default::default()
                },
                Transform::IDENTITY.with_looking_to(Vec3::new(0.26, -0.32, -1.0), Vec3::Y),
            ));
            *lighting = true;
        }
        render_modes::toggle_shadows(&mut filter);
    }
    if keys.just_pressed(KeyCode::KeyO) {
        render_modes::toggle_glass(
            &mut commands,
            &mut glass,
            &mut transparency,
            Vec3::new(0.0, 0.0, 1.6),
            Vec2::new(3.6, 1.6),
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pbr_demo_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_gallery_controls(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
