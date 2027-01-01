use nara_asset::AssetProductRef;
use nara_core::EntityUuid;
use nara_reflect::{ComponentCodecError, ComponentRegistryError, ComponentTypeId};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CookedSceneError {
    #[error("cooked component '{component}' was retired and must be recooked")]
    RetiredComponent { component: &'static str },
    #[error("cooked entity {0} would put an origin-exempt domain below a movable transform")]
    OriginDomainConflict(EntityUuid),
    #[error("truncated cooked scene or prefab")]
    Truncated,
    #[error("unsupported cooked scene or prefab version {0}")]
    UnsupportedVersion(u16),
    #[error("unsupported cooked scene or prefab flags {0:#06x}")]
    UnsupportedFlags(u16),
    #[error("could not reserve storage for cooked scene or prefab")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error("invalid cooked scene or prefab framing: {0}")]
    Format(&'static str),
    #[error("cooked entity {entity} has invalid parent index {parent}")]
    InvalidParent { entity: EntityUuid, parent: i32 },
    #[error("cooked hierarchy cycles through entity {0}")]
    HierarchyCycle(EntityUuid),
    #[error("cooked schema-set digest does not match its columns")]
    SchemaDigestMismatch,
    #[error("no schema is registered for cooked component hash {type_hash:016x}")]
    MissingSchema { type_hash: u64 },
    #[error("cooked schema hash differs from the native schema for '{component}'")]
    SchemaMismatch { component: &'static str },
    #[error("cooked Postcard schema differs from the catalog for '{component}'")]
    CatalogSchemaMismatch { component: ComponentTypeId },
    #[error(
        "NSCN type hash {type_hash:016x} is already registered for '{registered}', cannot register '{candidate}'"
    )]
    DuplicateType {
        type_hash: u64,
        registered: &'static str,
        candidate: &'static str,
    },
    #[error("native Schema declares '{actual}', expected '{expected}'")]
    SchemaIdMismatch {
        expected: &'static str,
        actual: ComponentTypeId,
    },
    #[error("could not build native NSCN schema for '{component}': {source}")]
    Schema {
        component: &'static str,
        #[source]
        source: ComponentCodecError,
    },
    #[error(transparent)]
    InvalidSchema(#[from] ComponentRegistryError),
    #[error("could not decode cooked component '{component}' on {entity}: {source}")]
    Component {
        component: &'static str,
        entity: EntityUuid,
        #[source]
        source: ComponentCodecError,
    },
    #[error("cooked component '{component}' on {entity} refers to unlisted asset product {asset}")]
    MissingAssetReference {
        component: &'static str,
        entity: EntityUuid,
        asset: AssetProductRef,
    },
    #[error("cooked component '{component}' on {entity} refers to missing entity {target}")]
    MissingEntityReference {
        component: &'static str,
        entity: EntityUuid,
        target: EntityUuid,
    },
    #[error("NPRF entity {entity} has invalid namespace parent slot {parent}")]
    InvalidNamespaceParent { entity: EntityUuid, parent: i32 },
    #[error("NPRF namespace chain cycles through entity {0}")]
    NamespaceCycle(EntityUuid),
    #[error("NPRF repeats segment {segment} under namespace slot {parent_slot}")]
    DuplicateNamespaceSegment {
        parent_slot: usize,
        segment: EntityUuid,
    },
    #[error("NPRF reserves component '{0}' for prefab lineage")]
    ReservedPrefabComponent(&'static str),
    #[error("NPRF cannot derive a UUID for namespace {namespace} and segment {segment}")]
    InvalidPrefabUuid {
        namespace: EntityUuid,
        segment: EntityUuid,
    },
    #[error("NPRF derives duplicate entity UUID {0}")]
    PrefabUuidCollision(EntityUuid),
}
