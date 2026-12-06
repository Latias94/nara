use nara_core::EntityUuid;
use nara_reflect::ComponentValue;
use uuid::Uuid;

#[cfg(feature = "cooked")]
use bevy_ecs::component::Component;
#[cfg(feature = "cooked")]
use nara_core::AssetId;
#[cfg(feature = "cooked")]
use nara_reflect::{Schema, SchemaValue};

pub const MAX_PREFAB_DEPTH: usize = 32;
pub const MAX_EXPANDED_ENTITIES: usize = 65_536;

#[cfg(feature = "cooked")]
pub(crate) const PREFAB_LINEAGE_COMPONENTS: [&str; 2] =
    [PrefabOrigin::COMPONENT_ID, PrefabMember::COMPONENT_ID];

/// Durable lineage of a prefab root. `SceneMember` stores its world-scoped instance.
#[cfg(feature = "cooked")]
#[derive(Component, Schema, Debug, Clone, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PrefabOrigin",
    version = 1,
    component_capabilities(inspect),
    field_capabilities(inspect)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct PrefabOrigin {
    pub prefab: AssetId,
    pub instance_uuid: EntityUuid,
}

/// Durable lineage of a non-root entity. The path lists the authored UUID segments of its mounts.
#[cfg(feature = "cooked")]
#[derive(Component, Schema, Debug, Clone, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PrefabMember",
    version = 1,
    component_capabilities(inspect),
    field_capabilities(inspect)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct PrefabMember {
    pub root: EntityUuid,
    pub prefab: AssetId,
    pub slot: u32,
    pub child_path: Vec<EntityUuid>,
}

/// Records where the outer scene's mount UUID takes precedence over a nested fallback.
/// This column is consumed by NPRF preparation and never inserted into ECS.
#[cfg(feature = "cooked")]
#[derive(Component, Schema)]
#[schema(crate = "nara_reflect", id = "nara.PrefabRootBindings", version = 1)]
pub(crate) struct PrefabRootBindings {
    pub(crate) fields: Vec<PrefabRootField>,
    pub(crate) animation_fallback: bool,
}

#[cfg(feature = "cooked")]
#[derive(SchemaValue)]
#[schema(crate = "nara_reflect")]
pub(crate) struct PrefabRootField {
    pub(crate) component: String,
    pub(crate) path: String,
    /// The authored lookup key may differ from all template UUIDs.
    pub(crate) authored: String,
}

pub(crate) fn child_id(namespace: EntityUuid, segment: EntityUuid) -> Option<EntityUuid> {
    EntityUuid::try_from_uuid(Uuid::new_v5(
        &namespace.as_uuid(),
        segment.as_uuid().as_bytes(),
    ))
    .ok()
}

pub(crate) fn visit_entity_references_mut(
    value: &mut ComponentValue,
    mut visit: impl FnMut(&mut EntityUuid),
) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            ComponentValue::EntityReference(id) => visit(id),
            ComponentValue::List(items) => pending.extend(items),
            ComponentValue::Map(fields) => pending.extend(fields.values_mut()),
            _ => {}
        }
    }
}
