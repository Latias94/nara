use std::{error::Error, ffi::OsString, path::PathBuf, sync::Arc, time::Duration};

use nara::{
    asset::{
        AssetProductRef, load_asset_product_sync,
        model::{Material3dAsset, MeshAsset, ModelAsset, ModelNode, SkeletonAsset},
    },
    core::Affine3A,
    prelude::*,
    render_core::RenderImageTargets,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
    scene::animation::{AnimationTargetEntities, PropertyAnimationClip},
};

use super::{cooked::get, read_image, render_images};

pub(super) fn verify(
    mut app: App,
    mut args: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn Error>> {
    let id = args
        .next()
        .and_then(|value| value.into_string().ok())
        .ok_or("usage: pbr_demo --verify-model <source-uuid> [archive.npak]")?
        .parse()?;
    let archive = match args.next() {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?.with_file_name("game.npak"),
    };
    if args.next().is_some() {
        return Err("usage: pbr_demo --verify-model <source-uuid> [archive.npak]".into());
    }
    app.add_plugins(DefaultPlugins::headless())?
        .add_plugins(RenderPlugin::default())?;
    app.set_asset_source(RuntimeAssetSource::from_npak(archive)?)?;
    let world = app.world_mut()?;
    let model = get::<ModelAsset>(world, AssetProductRef::primary(id))?;
    let node_entities = spawn_model(world, &model)?;
    let clips = model
        .animation_clips()
        .iter()
        .map(|&clip| load_asset_product_sync::<PropertyAnimationClip>(world, clip))
        .collect::<Result<Vec<_>, _>>()?;

    let extent = Extent2d::new(160, 120).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.spawn((
        Camera3d {
            target: RenderTarget::Image(image.image()),
            ..Default::default()
        },
        Transform3d::from_translation(Vec3::new(0.0, 0.3, 3.0)),
    ));
    world.spawn((
        DirectionalLight {
            intensity: 2.0,
            ..Default::default()
        },
        Transform3d::default(),
    ));
    world.spawn(AmbientLight {
        intensity: 0.4,
        ..Default::default()
    });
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
    let coverage = baseline
        .iter()
        .filter(|&&pixel| pixel != baseline[0])
        .count();
    if coverage < 16 {
        return Err(format!("imported model covered only {coverage} pixels").into());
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
                .zip(node_entities)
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
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{backend:?}: model {id}, {coverage} covered pixels, {changed} animated pixels, 8 steady allocation-free frames"
    );
    Ok(())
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
