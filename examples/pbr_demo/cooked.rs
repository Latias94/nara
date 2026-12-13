use std::{error::Error, path::Path, sync::Arc, time::Duration};

use nara::{
    animation::PropertyAnimationClip,
    asset::{
        AssetProductRef, load_asset_product_sync,
        model::{Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset},
    },
    core::Affine3A,
    prelude::*,
};

use super::DemoMesh;

const MODEL: &str = "c5d71085-21ca-49da-9f43-b059e2a9550d";

pub(super) fn load(app: &mut App, path: &Path) -> Result<DemoMesh, Box<dyn Error>> {
    app.set_asset_source(RuntimeAssetSource::from_npak(path)?)?;
    let world = app.world_mut()?;
    let model = get::<ModelAsset>(world, AssetProductRef::primary(MODEL.parse()?))?;
    let [node, joint] = model.nodes() else {
        return Err("expected one mesh node and one joint in the fixture".into());
    };
    let [primitive] = node.primitives.as_slice() else {
        return Err("expected one mesh primitive in the fixture".into());
    };
    if node.local_transform != Affine3A::IDENTITY {
        return Err("expected the fixture model at the origin".into());
    }
    let [rest, travel] = model.animation_clips() else {
        return Err("expected a rest and a travel animation in the fixture".into());
    };
    let mesh = get::<MeshAsset>(world, primitive.mesh)?;
    let material = get::<Material3dAsset>(
        world,
        primitive.material.ok_or("fixture material is absent")?,
    )?;
    for (texture, _) in material.dependencies() {
        load_asset_product_sync::<ImageAsset>(world, texture)?;
    }
    let skin = node.skin.as_ref().ok_or("fixture skin is absent")?;
    if skin.joints != [1] || joint.parent != Some(0) {
        return Err("expected the fixture joint to be bound under the mesh node".into());
    }
    let skeleton = get::<SkeletonAsset>(world, skin.skeleton)?;
    mesh.validate_skin(&skeleton)?;
    let [bone] = skeleton.joints() else {
        return Err("expected one joint in the fixture".into());
    };
    if bone.local_transform != Affine3A::IDENTITY {
        return Err("expected the fixture bone at the model origin".into());
    }
    let animation = [
        load_asset_product_sync::<PropertyAnimationClip>(world, *rest)?,
        load_asset_product_sync::<PropertyAnimationClip>(world, *travel)?,
    ];

    Ok(DemoMesh {
        name: node.name.clone(),
        mesh,
        material: StandardMaterial::from_asset(material),
        skeleton,
        animation: Some(animation),
    })
}

pub(super) fn get<T: Asset + Clone>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Arc<T>, Box<dyn Error>> {
    let handle = load_asset_product_sync::<T>(world, reference)?;
    let asset = world
        .resource::<Assets<T>>()
        .get(handle)
        .ok_or("cooked product is no longer resident")?;
    Ok(Arc::new(asset.clone()))
}

pub(super) fn animate(
    runtime: &mut RuntimeInstance,
    joint: Entity,
    [rest, travel]: [Handle<PropertyAnimationClip>; 2],
) -> Result<Vec3, Box<dyn Error>> {
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            let mut player = AnimationPlayer::new(rest);
            player.clock = AnimationClock::Virtual;
            player.cross_fade_to(travel, Duration::from_millis(50));
            world.entity_mut(joint).insert(player);
        })
    })?;
    for step in 0..6 {
        runtime.drive(Duration::from_millis(17))?;
        if step == 2 {
            let pose = runtime
                .world()
                .get::<Transform3d>(joint)
                .ok_or("fixture joint pose disappeared")?;
            if !(0.0 < pose.translation.x && pose.translation.x < 1.55) {
                return Err(format!(
                    "cooked cross-fade skipped its intermediate pose, got {:?}",
                    pose.translation
                )
                .into());
            }
        }
    }
    let player = runtime
        .world()
        .get::<AnimationPlayer>(joint)
        .ok_or("fixture animation player disappeared")?;
    if let Some(error) = player.error() {
        return Err(format!("fixture animation failed: {error}").into());
    }
    let moved = runtime
        .world()
        .get::<Transform3d>(joint)
        .ok_or("fixture joint pose disappeared")?
        .translation;
    if !moved.abs_diff_eq(Vec3::new(1.55, 0.0, 0.0), 1e-4) {
        return Err(format!("cooked animation ended at {moved:?}").into());
    }
    Ok(moved)
}
