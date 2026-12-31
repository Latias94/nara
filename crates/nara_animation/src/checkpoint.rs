use crate::{AnimationTargetEntities, KeyframeValue, PropertyAnimationClip};
use nara_app::{FixedBytes, FixedRestorePhase};
use nara_asset::{AssetServer, Assets, Handle};
use nara_ecs::{Entity, World};

/// Anonymous assets have no published version and are immutable for this digest.
pub(crate) fn key<T: 'static>(world: &World, handle: Handle<T>) -> nara_app::AssetDigestKey {
    let revision = world
        .get_resource::<nara_asset::AssetStates>()
        .and_then(|states| states.version(handle.id()))
        .map_or(0, |version| version.raw());
    nara_app::AssetDigestKey::new::<T>(handle.id().raw(), revision)
}

pub(crate) fn asset<T>(world: &World, handle: Handle<T>, out: &mut FixedBytes<'_>) {
    out.option(
        world
            .get_resource::<AssetServer>()
            .and_then(|s| s.product(handle.id())),
        |out, id| out.bytes(&id.to_bytes()),
    );
}

pub(crate) fn clip(world: &World, handle: Handle<PropertyAnimationClip>, out: &mut FixedBytes<'_>) {
    asset(world, handle, out);
    out.option(
        world
            .get_resource::<Assets<PropertyAnimationClip>>()
            .and_then(|a| a.get(handle)),
        |out, clip| {
            out.cached_asset_bytes(key(world, handle), |out| {
                #[cfg(test)]
                CLIP_ENCODINGS.set(CLIP_ENCODINGS.get() + 1);
                out.encoded_bytes(clip.encode_cooked());
            });
        },
    );
}

#[cfg(feature = "skeletal-3d")]
pub(crate) fn skeletal_clip(
    world: &World,
    handle: Handle<crate::SkeletalClipAsset>,
    out: &mut FixedBytes<'_>,
) {
    asset(world, handle, out);
    out.option(
        world
            .get_resource::<Assets<crate::SkeletalClipAsset>>()
            .and_then(|a| a.get(handle)),
        |out, clip| {
            out.cached_asset_bytes(key(world, handle), |out| {
                out.bytes(clip.as_bytes());
                out.len_prefix(clip.joint_names().len());
                for name in clip.joint_names() {
                    out.text(name);
                }
                out.len_prefix(clip.scalar_names().len());
                for name in clip.scalar_names() {
                    out.text(name);
                }
            });
        },
    );
}

pub(crate) fn targets(world: &World, owner: Entity, entities: &mut Vec<Entity>) {
    if let Some(targets) = world.get::<AnimationTargetEntities>(owner) {
        entities.extend(targets.0.values().copied());
    }
}

pub(crate) fn encode_targets(world: &World, owner: Entity, out: &mut FixedBytes<'_>) {
    out.option(
        world.get::<AnimationTargetEntities>(owner),
        |out, targets| {
            out.len_prefix(targets.0.len());
            for (id, &entity) in &*targets.0 {
                out.bytes(id.as_uuid().as_bytes());
                out.entity(entity);
            }
        },
    );
}

pub(crate) fn save_components<T: nara_ecs::Component + Clone + PartialEq>(
    world: &World,
    owners: &[Entity],
) -> impl Fn(&mut World, FixedRestorePhase) + Send + Sync + use<T> {
    let rows: Vec<_> = owners
        .iter()
        .map(|&e| (e, world.get::<T>(e).cloned()))
        .collect();
    move |world, phase| {
        for (e, value) in &rows {
            if let Ok(mut row) = world.get_entity_mut(*e) {
                match (phase, value) {
                    (FixedRestorePhase::Write, Some(value)) if row.get::<T>() != Some(value) => {
                        row.insert(value.clone());
                    }
                    (FixedRestorePhase::Prune, None) => {
                        row.remove::<T>();
                    }
                    _ => {}
                }
            }
        }
    }
}

pub(crate) fn value(out: &mut FixedBytes<'_>, v: &KeyframeValue) {
    macro_rules! channels {
        ($tag:literal,$a:expr) => {{
            out.tag($tag);
            for x in $a {
                out.f32(x);
            }
        }};
    }
    match v {
        KeyframeValue::F32(x) => channels!(0, [*x]),
        KeyframeValue::Vec2(x) => channels!(1, x.to_array()),
        KeyframeValue::Vec3(x) => channels!(2, x.to_array()),
        KeyframeValue::Vec4(x) => channels!(3, x.to_array()),
        KeyframeValue::Quat(x) => channels!(4, x.to_array()),
        KeyframeValue::Color(x) => channels!(5, [x.r, x.g, x.b, x.a]),
        KeyframeValue::Bool(x) => {
            out.tag(6);
            out.flag(*x);
        }
        KeyframeValue::I64(x) => {
            out.tag(7);
            out.u64(*x as u64);
        }
        KeyframeValue::String(x) => {
            out.tag(8);
            out.text(x);
        }
    }
}

pub(crate) fn clip_targets(
    world: &World,
    owner: Entity,
    handle: Handle<PropertyAnimationClip>,
    out: &mut Vec<Entity>,
) {
    if let Some(clip) = world
        .resource::<Assets<PropertyAnimationClip>>()
        .get(handle)
    {
        for target in clip.tracks().iter().filter_map(|t| t.target_child) {
            if let Ok((_, e)) = crate::player::scene_target(world, owner, target) {
                out.push(e);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static CLIP_ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[path = "../tests/unit/animation/checkpoint.rs"]
mod tests;

pub(crate) fn encode_property_error(out: &mut FixedBytes<'_>, err: &crate::PropertyAnimationError) {
    if let crate::PropertyAnimationError::CompetingRotationTracks { entity } = err {
        out.tag(1);
        out.entity(*entity);
    } else {
        out.tag(0);
        out.text(&err.to_string());
    }
}
