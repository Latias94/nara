use super::*;
/// Identifies an entity owned by a loaded scene, including its true ECS roots.
/// Transfer ownership by inserting a replacement so lifecycle hooks update the index.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
#[component(immutable, on_insert = index_member, on_discard = unindex_member)]
pub struct SceneMember(pub SceneInstanceId);

#[derive(Resource)]
pub(in super::super) struct SceneMemberIndex(pub(super) HashMap<SceneInstanceId, EntityHashSet>);

impl nara_ecs::bevy_ecs::world::FromWorld for SceneMemberIndex {
    fn from_world(world: &mut World) -> Self {
        let mut index = Self(HashMap::new());
        // Include disabled entities, including those created before plugin installation.
        for entry in world.iter_entities() {
            if let Some(member) = entry.get::<SceneMember>() {
                index.0.entry(member.0).or_default().insert(entry.id());
            }
        }
        index
    }
}

fn index_member(mut world: DeferredWorld, ctx: HookContext) {
    let Some(&SceneMember(owner)) = world.get::<SceneMember>(ctx.entity) else {
        return;
    };
    if let Some(mut index) = world.get_resource_mut::<SceneMemberIndex>() {
        index.0.entry(owner).or_default().insert(ctx.entity);
    }
}

// Bevy calls discard before both replacement and removal, with the old value still present.
fn unindex_member(mut world: DeferredWorld, ctx: HookContext) {
    let Some(&SceneMember(owner)) = world.get::<SceneMember>(ctx.entity) else {
        return;
    };
    if let Some(mut index) = world.get_resource_mut::<SceneMemberIndex>()
        && let Some(set) = index.0.get_mut(&owner)
    {
        set.remove(&ctx.entity);
        if set.is_empty() {
            index.0.remove(&owner);
        }
    }
}

#[derive(Component)]
#[cfg_attr(feature="serde",component(on_discard = discard_live_address))]
pub(super) struct SceneEntityIdentity(pub(super) LiveEntityAddress);

#[cfg(feature = "serde")]
fn discard_live_address(mut world: DeferredWorld, ctx: HookContext) {
    if let Some(address) = world.get::<SceneEntityIdentity>(ctx.entity).map(|id| id.0) {
        super::super::bridge::live::discard_address(&mut world, address);
    }
}
