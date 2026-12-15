use crate::{AnimationTargetEntities, KeyframeValue, PropertyAnimationClip};
use nara_app::FixedBytes;
use nara_asset::{AssetServer, Assets, Handle};
use nara_ecs::{Entity, World};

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
            out.bytes(&clip.encode_cooked().expect("validated property clip"));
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

pub(crate) fn save_components<T: nara_ecs::Component + Clone>(
    world: &World,
    owners: &[Entity],
) -> nara_app::FixedRestore {
    let rows: Vec<_> = owners
        .iter()
        .map(|&e| (e, world.get::<T>(e).cloned()))
        .collect();
    Box::new(move |world| {
        for (e, value) in &rows {
            if let Ok(mut row) = world.get_entity_mut(*e) {
                if let Some(value) = value {
                    row.insert(value.clone());
                } else {
                    row.remove::<T>();
                }
            }
        }
    })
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
