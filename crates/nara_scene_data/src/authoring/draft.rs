//! Authoring may defer geometry completion. Reflection still validates every field first.
use super::{SceneComponent, SceneComponentError, SchemaMode};
use crate::components::{Collider3dSource, ColliderSource};
use nara_reflect::{
    ComponentCodecError, ComponentSchema, ComponentSchemaCatalog, ComponentTypeId, ComponentValue,
    Schema,
};

pub(super) fn builtin(schema: ComponentSchema) -> ComponentSchema {
    match schema.id().as_str() {
        ColliderSource::COMPONENT_ID => schema.with_value_validator(|_, _| Ok(())),
        Collider3dSource::COMPONENT_ID => schema.with_value_validator(|_, value| {
            let raw = value.as_value();
            if matches!(raw.get("mesh"), None | Some(ComponentValue::Null))
                && matches!(
                    raw.get("shape").and_then(ComponentValue::as_str),
                    Some(
                        "mesh_bounds"
                            | "mesh_trimesh"
                            | "convex_hull_set"
                            | "convex_hull"
                            | "trimesh"
                            | "heightfield"
                    )
                )
            {
                return Ok(());
            }
            Collider3dSource::decode_component(value).map(drop)
        }),
        _ => schema,
    }
}

/// Combines all native draft schemas with the project's additional component types.
/// This catalog describes documents. Editing permissions belong to the caller's registry.
pub fn authoring_draft_catalog(
    catalog: &ComponentSchemaCatalog,
) -> Result<ComponentSchemaCatalog, ComponentCodecError> {
    let native = SchemaMode::AuthoringDraft.builtins()?;
    ComponentSchemaCatalog::from_components(
        native
            .values()
            .chain(
                catalog
                    .components()
                    .iter()
                    .filter(|schema| !native.contains_key(schema.id())),
            )
            .cloned(),
    )
    .map_err(|error| ComponentCodecError::Message(error.to_string()))
}

/// Checks whether a failed typed collider read can use an authoring preview fallback.
pub fn validate_collider_draft_component(
    record: &SceneComponent,
    id: &ComponentTypeId,
) -> Result<(), SceneComponentError> {
    let schema = SchemaMode::AuthoringDraft
        .builtins()?
        .get(id)
        .filter(|_| {
            matches!(
                id.as_str(),
                ColliderSource::COMPONENT_ID | Collider3dSource::COMPONENT_ID
            )
        })
        .ok_or_else(|| ComponentCodecError::invalid_field("component", "a draft collider"))?;
    record.validated_value(schema).map(drop)
}
