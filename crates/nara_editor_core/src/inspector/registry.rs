use crate::EditorError;
use nara_reflect::{
    ComponentCapability, ComponentCodecError, ComponentRegistryError, ComponentSchema,
    ComponentSchemaCatalog, ComponentTypeId,
};
use std::{collections::BTreeMap, sync::Arc};

/// Owns the engine and last successfully discovered project schemas.
#[derive(Clone)]
pub struct EditorRegistry {
    catalog: Arc<ComponentSchemaCatalog>,
    drafts: Arc<ComponentSchemaCatalog>,
}

impl Default for EditorRegistry {
    fn default() -> Self {
        static BUILTINS: std::sync::LazyLock<Arc<ComponentSchemaCatalog>> =
            std::sync::LazyLock::new(|| {
                Arc::new(
                    nara_scene::authoring::authoring_draft_catalog(
                        &ComponentSchemaCatalog::default(),
                    )
                    .expect("native scene schemas form a valid catalog"),
                )
            });
        Self {
            catalog: Arc::default(),
            drafts: Arc::clone(&BUILTINS),
        }
    }
}

impl EditorRegistry {
    pub fn new(
        engine: impl IntoIterator<Item = ComponentSchema>,
        project: ComponentSchemaCatalog,
    ) -> Result<Self, EditorRegistryError> {
        let engine = ComponentSchemaCatalog::from_components(engine)?;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let subsystem = nara_cook::schema::builtin_subsystem_schemas()?;
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let subsystem = {
            let mut schemas = nara_render_data::builtin_render_data_schemas()?;
            schemas.extend(nara_render_data_3d::builtin_render_data_3d_schemas()?);
            schemas
        };
        let subsystem = ComponentSchemaCatalog::from_components(subsystem)?;
        let mut schemas: BTreeMap<_, _> = subsystem
            .components()
            .iter()
            .map(|schema| (schema.id().clone(), schema.clone()))
            .collect();
        for schema in engine.components().iter().chain(project.components()) {
            match schemas.get(schema.id()) {
                Some(built_in) => {
                    let compatible = built_in == schema
                        || (schema.authoring_initial_value().is_none()
                            && built_in.authoring_initial_value().is_some_and(|initial| {
                                &schema.clone().with_authoring_initial_value(initial.clone())
                                    == built_in
                            }));
                    if !compatible {
                        return Err(ComponentRegistryError::DuplicateComponentId(
                            schema.id().clone(),
                        )
                        .into());
                    }
                }
                None => {
                    schemas.insert(schema.id().clone(), schema.clone());
                }
            }
        }
        let catalog = Arc::new(ComponentSchemaCatalog::from_components(
            schemas.into_values(),
        )?);
        let drafts = Arc::new(nara_scene::authoring::authoring_draft_catalog(&catalog)?);
        Ok(Self { catalog, drafts })
    }

    /// Authoring field editing, prefab preview, and WIP scene saves may see incomplete collider
    /// geometry; cook diagnostics and scene cooking remain strict against `catalog`.
    pub(crate) fn draft_catalog(&self) -> &ComponentSchemaCatalog {
        &self.drafts
    }

    pub fn schema(&self, id: &ComponentTypeId) -> Option<&ComponentSchema> {
        self.catalog.get(id.as_str())
    }

    pub fn schemas(&self) -> impl Iterator<Item = &ComponentSchema> {
        self.catalog.components().iter()
    }

    pub fn catalog(&self) -> &ComponentSchemaCatalog {
        &self.catalog
    }

    /// Returns the schema for a component that admits scene authoring edits.
    pub fn editable(&self, id: &ComponentTypeId) -> Result<&ComponentSchema, EditorError> {
        editable_schema(&self.catalog, id)
    }

    pub(crate) fn editable_draft(
        &self,
        id: &ComponentTypeId,
    ) -> Result<&ComponentSchema, EditorError> {
        // Document readers can see every built-in, even in an empty or partial registry.
        self.editable(id)?;
        editable_schema(&self.drafts, id)
    }
}

fn editable_schema<'a>(
    catalog: &'a ComponentSchemaCatalog,
    id: &ComponentTypeId,
) -> Result<&'a ComponentSchema, EditorError> {
    catalog
        .get(id.as_str())
        .filter(|schema| schema.has_capability(ComponentCapability::Edit))
        .ok_or_else(|| EditorError::ReadOnlyComponent(id.clone()))
}

#[derive(Debug, thiserror::Error)]
pub enum EditorRegistryError {
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    Catalog(#[from] ComponentRegistryError),
}
