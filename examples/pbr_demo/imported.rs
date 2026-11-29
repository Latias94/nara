use std::{
    collections::HashSet, error::Error, ffi::OsString, path::PathBuf, sync::Arc, time::Duration,
};

use nara::{
    asset::{
        AssetProductRef, load_asset_product_sync,
        model::{Material3dAsset, MeshAsset, ModelAsset, ModelNode, SkeletonAsset},
    },
    core::Affine3A,
    ecs::bevy_ecs::system::RunSystemOnce,
    prelude::*,
    render_core::RenderImageTargets,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
    scene::{
        animation::{AnimationTargetEntities, PropertyAnimationClip},
        spatial::{GlobalTransform3d, propagate_spatial_3d},
    },
};

use super::{cooked::get, read_image, render_images, showcase};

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
    let (model, node_entities) = setup(&mut app, id, archive, RenderTarget::Image(image.image()))?;
    let world = app.world_mut()?;
    let clips = model
        .animation_clips()
        .iter()
        .map(|&clip| load_asset_product_sync::<PropertyAnimationClip>(world, clip))
        .collect::<Result<Vec<_>, _>>()?;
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
        let targets = AnimationTargetEntities::new(
            model
                .nodes()
                .iter()
                .zip(node_entities.iter().copied())
                .map(|(node, entity)| (node.id, entity))
                .collect(),
        );
        let player = runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| world.spawn((player, targets)).id())
            })?
            .output;
        for _ in 0..32 {
            runtime.drive(Duration::from_millis(17))?;
        }
        if let Some(error) = runtime
            .world()
            .get::<AnimationPlayer>(player)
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
            for (node, &entity) in model.nodes().iter().zip(&node_entities) {
                if node.parent.is_none() {
                    world.entity_mut(entity).insert(Visibility::Hidden);
                }
            }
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
) -> Result<(Arc<ModelAsset>, Vec<Entity>), Box<dyn Error>> {
    app.set_asset_source(RuntimeAssetSource::from_npak(archive)?)?;
    let world = app.world_mut()?;
    let model = get::<ModelAsset>(world, AssetProductRef::primary(id))?;
    let nodes = spawn_model(world, &model)?;

    world
        .run_system_once(propagate_spatial_3d)
        .map_err(|error| format!("could not propagate model transforms: {error:?}"))?;
    let rotation = Quat::from_rotation_y(0.52) * Quat::from_rotation_x(-0.12);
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
    Ok((model, nodes))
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

fn spawn_model(world: &mut World, model: &ModelAsset) -> Result<Vec<Entity>, Box<dyn Error>> {
    let transforms = model
        .nodes()
        .iter()
        .map(local_transform)
        .collect::<Result<Vec<_>, _>>()?;
    let nodes: Vec<_> = model
        .nodes()
        .iter()
        .zip(transforms)
        .map(|(node, transform)| world.spawn((Name::new(node.name.clone()), transform)).id())
        .collect();
    let default_material = Arc::new(Material3dAsset::default());
    for (node, &entity) in model.nodes().iter().zip(&nodes) {
        if let Some(parent) = node.parent {
            world
                .entity_mut(entity)
                .insert(ChildOf(nodes[parent as usize]));
        }
        let skin = node
            .skin
            .as_ref()
            .map(|binding| {
                let skeleton = get::<SkeletonAsset>(world, binding.skeleton)?;
                let joints = binding
                    .joints
                    .iter()
                    .map(|&index| nodes[index as usize])
                    .collect::<Vec<_>>();
                let skin = MeshSkin3d::new(Arc::clone(&skeleton), joints)?;
                Ok::<_, Box<dyn Error>>((skeleton, skin))
            })
            .transpose()?;
        for primitive in &node.primitives {
            let mesh = get::<MeshAsset>(world, primitive.mesh)?;
            let material = if let Some(reference) = primitive.material {
                let material = get::<Material3dAsset>(world, reference)?;
                for (texture, _) in material.dependencies() {
                    load_asset_product_sync::<ImageAsset>(world, texture)?;
                }
                material
            } else {
                Arc::clone(&default_material)
            };
            let mut draw = world.spawn((
                Mesh3d(Arc::clone(&mesh)),
                StandardMaterial(material),
                Transform3d::default(),
                ChildOf(entity),
            ));
            if let Some((skeleton, skin)) = &skin {
                mesh.validate_skin(skeleton)?;
                draw.insert(skin.clone());
            }
        }
    }
    Ok(nodes)
}

fn local_transform(node: &ModelNode) -> Result<Transform3d, Box<dyn Error>> {
    let matrix = node.local_transform;
    if matrix.matrix3.determinant() == 0.0 {
        return Err(format!("model node '{}' has a singular transform", node.name).into());
    }
    let (scale, rotation, translation) = matrix.to_scale_rotation_translation();
    if !Affine3A::from_scale_rotation_translation(scale, rotation, translation)
        .abs_diff_eq(matrix, 1e-4)
    {
        return Err(format!("model node '{}' has a local shear", node.name).into());
    }
    Ok(Transform3d {
        scale,
        rotation,
        translation,
    })
}
