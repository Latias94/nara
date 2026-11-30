use std::{collections::HashSet, error::Error, ffi::OsString, path::PathBuf, time::Duration};

use nara::{
    asset::model::ModelAsset,
    core::Affine3A,
    ecs::bevy_ecs::system::RunSystemOnce,
    prelude::*,
    render_core::RenderImageTargets,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
    scene::spatial::{GlobalTransform3d, propagate_spatial_3d},
};

use super::{read_image, render_images, showcase};

#[derive(Component)]
struct OrbitCenter(Vec3);

pub(super) fn show(
    app: &mut App,
    args: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn Error>> {
    let (id, archive) = model_args(args, "usage: pbr_demo --model <source-uuid> [archive.npak]")?;
    let (width, height) = showcase::WINDOW_SIZE;
    app.add_plugins(
        DefaultPlugins::new("Nara PBR | Cooked model | Orbit with ← / →")
            .with_window_size(width, height),
    )?
    .add_systems(Update, orbit)?;
    setup(app, id, archive, RenderTarget::PrimaryWindow)?;
    Ok(())
}

pub(super) fn verify(
    mut app: App,
    args: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn Error>> {
    let (id, archive) = model_args(
        args,
        "usage: pbr_demo --verify-model <source-uuid> [archive.npak]",
    )?;
    app.add_plugins(DefaultPlugins::headless())?
        .add_plugins(RenderPlugin::default())?;
    let extent = Extent2d::new(320, 240).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    app.world_mut()?
        .resource_mut::<RenderImageTargets>()
        .insert(image);
    let model = setup(&mut app, id, archive, RenderTarget::Image(image.image()))?;
    let world = app.world_mut()?;
    let clips = world
        .get::<ModelAnimations>(model)
        .ok_or("missing model animations")?
        .clips()
        .take(2)
        .collect::<Vec<_>>();
    let texture_products = world
        .query::<&StandardMaterial>()
        .iter(world)
        .flat_map(|material| material.0.dependencies().map(|(image, _)| image))
        .collect::<HashSet<_>>()
        .len();
    let context = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let backend = context.adapter().get_info().backend;
    let mut renderer = Renderer::new(context.clone());
    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    let mut runtime = RuntimeInstance::start(app)?;
    let mut baseline = Vec::new();
    for frame in 1..=10 {
        runtime.drive(Duration::from_millis(17))?;
        let output = render_images(&mut renderer, &runtime, frame)?;
        let work = output.report.work;
        if frame > 2 && (work.created_texture_calls != 0 || work.created_buffer_calls != 0) {
            return Err(format!(
                "imported model allocated GPU resources on steady frame {frame}: {work:?}"
            )
            .into());
        }
        if frame == 10 {
            baseline = read_image(&context, &output, extent)?;
        } else {
            context.device().poll(wgpu::PollType::Wait {
                submission_index: Some(output.report.submission),
                timeout: Some(Duration::from_secs(10)),
            })?;
        }
    }
    let mut changed = 0;
    if let Some(&first) = clips.first() {
        let mut player = AnimationPlayer::new(first);
        player.clock = AnimationClock::Virtual;
        if let Some(&second) = clips.get(1) {
            player.cross_fade_to(second, Duration::from_millis(150));
        }
        runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.entity_mut(model).insert(player);
            })
        })?;
        for _ in 0..32 {
            runtime.drive(Duration::from_millis(17))?;
        }
        if let Some(error) = runtime
            .world()
            .get::<AnimationPlayer>(model)
            .and_then(AnimationPlayer::error)
        {
            return Err(format!("imported animation failed: {error}").into());
        }
        let output = render_images(&mut renderer, &runtime, 11)?;
        let animated = read_image(&context, &output, extent)?;
        changed = baseline
            .iter()
            .zip(&animated)
            .filter(|(before, after)| before != after)
            .count();
        if changed < 16 {
            return Err(format!("imported animation changed only {changed} pixels").into());
        }
    }
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.entity_mut(model).insert(Visibility::Hidden);
        })
    })?;
    runtime.drive(Duration::from_millis(17))?;
    let sky = read_image(
        &context,
        &render_images(&mut renderer, &runtime, 12)?,
        extent,
    )?;
    let coverage = baseline
        .iter()
        .zip(&sky)
        .filter(|(model, sky)| model != sky)
        .count();
    if coverage < 16 {
        return Err(format!("imported model covered only {coverage} pixels").into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{backend:?}: model {id}, {texture_products} texture products, {coverage} covered pixels, {changed} animated pixels, 8 steady allocation-free frames"
    );
    Ok(())
}

fn model_args(
    mut args: impl Iterator<Item = OsString>,
    usage: &'static str,
) -> Result<(AssetId, PathBuf), Box<dyn Error>> {
    let id = args
        .next()
        .and_then(|value| value.into_string().ok())
        .ok_or(usage)?
        .parse()?;
    let archive = match args.next() {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?.with_file_name("game.npak"),
    };
    if args.next().is_some() {
        return Err(usage.into());
    }
    Ok((id, archive))
}

fn setup(
    app: &mut App,
    id: AssetId,
    archive: PathBuf,
    target: RenderTarget,
) -> Result<Entity, Box<dyn Error>> {
    app.set_asset_source(RuntimeAssetSource::from_npak(archive)?)?;
    let world = app.world_mut()?;
    let handle = load_asset_sync::<ModelAsset>(world, id)?;
    let model = world.spawn_empty().id();
    ModelScene3d::new(handle).instantiate(world, model)?;

    world
        .run_system_once(propagate_spatial_3d)
        .map_err(|error| format!("could not propagate model transforms: {error:?}"))?;
    // Cook converts imported models to Baozi's WGPU scene space with -Z toward the front.
    let rotation =
        Quat::from_rotation_y(std::f32::consts::PI + 0.52) * Quat::from_rotation_x(-0.12);
    let view_from_world = Affine3A::from_quat(rotation.inverse());
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for (mesh, global) in world.query::<(&Mesh3d, &GlobalTransform3d)>().iter(world) {
        let bounds = mesh
            .0
            .bounds()
            .transformed(view_from_world * global.affine())
            .ok_or("model mesh has invalid world bounds")?;
        min = min.min(bounds.min());
        max = max.max(bounds.max());
    }
    let bounds = Aabb3d::new(min, max).ok_or("model has no mesh bounds")?;
    let half = bounds.half_extents();
    let fov_y = 36.0_f32.to_radians();
    let (width, height) = showcase::WINDOW_SIZE;
    let aspect = width as f32 / height as f32;
    let clearance = (half.y.max(half.x / aspect) * 1.18) / (fov_y * 0.5).tan();
    if !(clearance.is_finite() && clearance > 0.0) {
        return Err("model has invalid camera bounds".into());
    }
    let center = rotation * bounds.center();
    let camera = showcase::studio_camera(
        world,
        target,
        Transform3d {
            translation: center + rotation * Vec3::Z * (half.z + clearance),
            rotation,
            ..Default::default()
        },
        Projection3d::Perspective {
            fov_y,
            near: clearance * 0.05,
            far: None,
        },
    )?;
    world.entity_mut(camera).insert(OrbitCenter(center));
    world.spawn(AmbientLight {
        intensity: 0.28,
        ..Default::default()
    });
    Ok(model)
}

fn orbit(
    keys: Res<ButtonInput<KeyCode>>,
    time: Res<RealTime>,
    mut cameras: Query<(&OrbitCenter, &mut Transform3d)>,
) {
    let left = i8::from(keys.pressed(KeyCode::ArrowLeft));
    let right = i8::from(keys.pressed(KeyCode::ArrowRight));
    if left == right {
        return;
    }
    let turn = Quat::from_rotation_y(f32::from(right - left) * time.delta_seconds());
    for (center, mut transform) in &mut cameras {
        transform.translation = center.0 + turn * (transform.translation - center.0);
        transform.rotation = (turn * transform.rotation).normalize();
    }
}
