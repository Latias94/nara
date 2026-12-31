use std::{any::Any, collections::BTreeMap, sync::Arc};

use nara_ecs::{Component, Entity, World};
use nara_reflect::{
    AssetReferenceDemand, ComponentCapability, ComponentCodecError, ComponentSchemaCatalog,
    ComponentValue, PostcardReference, Schema, TypeSchema,
};
use nara_scene_data::components::{BuiltinComponentVisitor, visit_builtin_components};

use crate::prefab_identity::visit_entity_references_mut;
#[cfg(feature = "runtime")]
use nara_reflect::{ComponentTypeId, SchemaPropertyError, SchemaPropertyOps, SchemaPropertyValues};

use super::{
    CookedRows, CookedSceneError, SkippedColumns, SkippedComponent, UnknownComponentPolicy,
    prefab::PrefabPreparation,
    wire::{self, Column},
};

pub(super) fn validate_catalog(
    scene: &CookedRows<'_>,
    catalog: &ComponentSchemaCatalog,
) -> Result<(), CookedSceneError> {
    let component = crate::Name::COMPONENT_ID;
    let name = crate::Name::type_schema()
        .map_err(|source| CookedSceneError::Schema { component, source })?;
    let mut schemas = BTreeMap::from([(wire::type_hash(component), &name)]);
    for schema in catalog
        .components()
        .iter()
        .filter(|schema| schema.supports_postcard())
    {
        let id = schema.id();
        if id == name.id() {
            continue;
        }
        if schemas
            .insert(wire::type_hash(id.as_str()), schema)
            .is_some()
        {
            return Err(CookedSceneError::CatalogSchemaMismatch {
                component: id.clone(),
            });
        }
    }
    for column in &scene.columns {
        let schema = schemas
            .get(&column.type_hash)
            .ok_or(CookedSceneError::MissingSchema {
                type_hash: column.type_hash,
            })?;
        if column.schema_hash != *schema.postcard_schema_hash().as_bytes() {
            return Err(CookedSceneError::CatalogSchemaMismatch {
                component: schema.id().clone(),
            });
        }
    }
    Ok(())
}

/// Native component decoders for a particular game. Extra registrations may be unused by a scene.
#[derive(Clone, Default)]
pub struct CookedRegistry {
    entries: BTreeMap<u64, Entry>,
}

/// Type-specific operations for a single column.
pub(crate) struct ComponentRegistration {
    pub(crate) component: &'static str,
    schema: fn() -> Result<TypeSchema, ComponentCodecError>,
    decode: DecodeColumn,
    #[cfg(feature = "runtime")]
    new_builder: NewColumnBuilder,
    #[cfg(feature = "runtime")]
    native_type: std::any::TypeId,
    #[cfg(feature = "runtime")]
    properties: SchemaPropertyOps,
    #[cfg(feature = "runtime")]
    pub(crate) cached_schema:
        fn() -> Result<std::borrow::Cow<'static, TypeSchema>, ComponentCodecError>,
}

impl ComponentRegistration {
    pub(crate) const fn of<T: Component + Schema>() -> Self {
        Self {
            component: T::COMPONENT_ID,
            schema: T::type_schema,
            decode: decode_column::<T>,
            #[cfg(feature = "runtime")]
            new_builder: new_column_builder::<T>,
            #[cfg(feature = "runtime")]
            native_type: std::any::TypeId::of::<T>(),
            #[cfg(feature = "runtime")]
            properties: SchemaPropertyOps::of::<T>(),
            #[cfg(feature = "runtime")]
            cached_schema: T::cached_type_schema,
        }
    }
}

impl CookedRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "runtime")]
    pub(super) fn empty_column(
        &self,
        ty: std::any::TypeId,
    ) -> Result<Option<Box<dyn ReadyColumn>>, CookedSceneError> {
        self.entries
            .values()
            .find(|entry| entry.native_type == ty)
            .map(|entry| entry.create_builder(0).map(|b| b.finish()))
            .transpose()
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn contains_registration(&self, registration: &ComponentRegistration) -> bool {
        self.entries
            .get(&wire::type_hash(registration.component))
            .is_some_and(|entry| entry.native_type == registration.native_type)
    }

    #[cfg(all(feature = "runtime", test))]
    pub(crate) fn contains<T: Component + Schema>(&self) -> bool {
        self.contains_registration(&ComponentRegistration::of::<T>())
    }

    /// Registers one native schema with a declared Postcard codec under its stable component ID.
    pub fn register<T: Component + Schema>(&mut self) -> Result<&mut Self, CookedSceneError> {
        self.register_native(&ComponentRegistration::of::<T>())
    }

    #[inline(never)]
    fn register_native(
        &mut self,
        native: &ComponentRegistration,
    ) -> Result<&mut Self, CookedSceneError> {
        let registration = self.prepare_registration(native)?;
        self.insert_registration(registration)?;
        Ok(self)
    }

    pub(crate) fn prepare_registration(
        &self,
        native: &ComponentRegistration,
    ) -> Result<(u64, Entry), CookedSceneError> {
        let component = native.component;
        let type_hash = wire::type_hash(component);
        self.check_available(type_hash, component)?;
        let schema =
            (native.schema)().map_err(|source| CookedSceneError::Schema { component, source })?;
        if schema.id().as_str() != component {
            return Err(CookedSceneError::SchemaIdMismatch {
                expected: component,
                actual: schema.id,
            });
        }
        if !schema.supports_postcard() {
            return Err(CookedSceneError::Schema {
                component,
                source: ComponentCodecError::PostcardUnavailable,
            });
        }
        let catalog = ComponentSchemaCatalog::from_components([schema])?;
        let schema = &catalog.components()[0];
        Ok((
            type_hash,
            Entry {
                component,
                #[cfg(feature = "runtime")]
                native_type: native.native_type,
                schema_hash: *schema.postcard_schema_hash().as_bytes(),
                has_references: schema.fields().iter().any(|field| {
                    field.has_capability(ComponentCapability::AssetRef)
                        || field.has_capability(ComponentCapability::EntityRef)
                }),
                schema: Arc::new(schema.clone()),
                decode: native.decode,
                #[cfg(feature = "runtime")]
                new_builder: native.new_builder,
                #[cfg(feature = "runtime")]
                properties: native.properties,
            },
        ))
    }

    pub(crate) fn insert_registration(
        &mut self,
        (type_hash, entry): (u64, Entry),
    ) -> Result<(), CookedSceneError> {
        // Schema callbacks can publish another registration after preparation.
        self.check_available(type_hash, entry.component)?;
        self.entries.insert(type_hash, entry);
        Ok(())
    }

    /// Registers the engine's native scene components.
    pub fn register_builtins(&mut self) -> Result<&mut Self, CookedSceneError> {
        let mut builtins = Self::new();
        visit_builtin_components(&mut builtins)?;
        for (&type_hash, entry) in &builtins.entries {
            self.check_available(type_hash, entry.component)?;
        }
        self.entries.extend(builtins.entries);
        Ok(self)
    }

    fn check_available(
        &self,
        type_hash: u64,
        candidate: &'static str,
    ) -> Result<(), CookedSceneError> {
        if let Some(entry) = self.entries.get(&type_hash) {
            return Err(CookedSceneError::DuplicateType {
                type_hash,
                registered: entry.component,
                candidate,
            });
        }
        Ok(())
    }

    pub(super) fn prepare(
        &self,
        scene: &CookedRows<'_>,
        unknown: UnknownComponentPolicy,
        skipped: &mut SkippedColumns,
        prefab: Option<&PrefabPreparation<'_>>,
    ) -> Result<Vec<Box<dyn ReadyColumn>>, CookedSceneError> {
        let entries = scene
            .columns
            .iter()
            .map(|column| {
                let Some(entry) = self.entries.get(&column.type_hash) else {
                    if unknown == UnknownComponentPolicy::Skip {
                        column.read_rows(scene.entities.len(), |_index, _| {
                            #[cfg(feature = "runtime")]
                            skipped
                                .rows
                                .entry(_index)
                                .or_default()
                                .push(column.type_hash);
                            Ok(())
                        })?;
                        skipped.summary.push(SkippedComponent {
                            type_hash: column.type_hash,
                            row_count: column.row_count,
                        });
                        return Ok(None);
                    }
                    return Err(CookedSceneError::MissingSchema {
                        type_hash: column.type_hash,
                    });
                };
                if entry.schema_hash != column.schema_hash {
                    return Err(CookedSceneError::SchemaMismatch {
                        component: entry.component,
                    });
                }
                Ok(Some(entry))
            })
            .collect::<Result<Vec<_>, _>>()?;

        scene
            .columns
            .iter()
            .zip(entries)
            .filter_map(|(column, entry)| Some((column, entry?)))
            .map(|(column, entry)| (entry.decode)(scene, column, entry, prefab))
            .collect()
    }

    #[cfg(feature = "runtime")]
    pub(super) fn dependency_column(
        &self,
        scene: &CookedRows<'_>,
        column: &wire::Column<'_>,
        wants: &impl Fn(&str, std::any::TypeId) -> bool,
    ) -> Result<Option<Box<dyn ReadyColumn>>, CookedSceneError> {
        let Some(entry) = self.lookup_column_entry(
            column.type_hash,
            &column.schema_hash,
            UnknownComponentPolicy::Skip,
        )?
        else {
            return Ok(None);
        };
        if !wants(entry.component, entry.native_type) {
            return Ok(None);
        }
        (entry.decode)(scene, column, &entry, None).map(Some)
    }

    #[cfg(feature = "runtime")]
    pub(super) fn lookup_column_entry(
        &self,
        type_hash: u64,
        schema_hash: &[u8; 32],
        unknown: UnknownComponentPolicy,
    ) -> Result<Option<Entry>, CookedSceneError> {
        let Some(entry) = self.entries.get(&type_hash) else {
            if unknown == UnknownComponentPolicy::Skip {
                return Ok(None);
            }
            return Err(CookedSceneError::MissingSchema { type_hash });
        };
        if &entry.schema_hash != schema_hash {
            return Err(CookedSceneError::SchemaMismatch {
                component: entry.component,
            });
        }
        Ok(Some(entry.clone()))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn schema_properties(&self, id: &ComponentTypeId) -> Option<SchemaPropertyOps> {
        let id = id.as_str();
        let entry = self.entries.get(&wire::type_hash(id))?;
        (entry.component == id).then_some(entry.properties)
    }
}

impl BuiltinComponentVisitor for CookedRegistry {
    type Error = CookedSceneError;

    fn visit<T: Component + Schema>(&mut self) -> Result<(), Self::Error> {
        self.register::<T>().map(drop)
    }
}

type DecodeColumn = fn(
    &CookedRows<'_>,
    &Column<'_>,
    &Entry,
    Option<&PrefabPreparation<'_>>,
) -> Result<Box<dyn ReadyColumn>, CookedSceneError>;

#[cfg(feature = "runtime")]
type NewColumnBuilder = fn(usize) -> Result<Box<dyn IncrementalColumnDecoder>, CookedSceneError>;

#[derive(Clone)]
pub(crate) struct Entry {
    component: &'static str,
    #[cfg(feature = "runtime")]
    native_type: std::any::TypeId,
    schema_hash: [u8; 32],
    has_references: bool,
    schema: Arc<TypeSchema>,
    decode: DecodeColumn,
    #[cfg(feature = "runtime")]
    new_builder: NewColumnBuilder,
    #[cfg(feature = "runtime")]
    properties: SchemaPropertyOps,
}

#[cfg(feature = "runtime")]
pub(super) struct FilteredRowTarget<'a> {
    pub(super) wire_slot: usize,
    pub(super) target_slot: usize,
    pub(super) payload: &'a [u8],
}

#[cfg(feature = "runtime")]
impl Entry {
    pub(super) fn create_builder(
        &self,
        capacity: usize,
    ) -> Result<Box<dyn IncrementalColumnDecoder>, CookedSceneError> {
        (self.new_builder)(capacity)
    }

    pub(super) fn decode_filtered_row(
        &self,
        wire_entities: &[wire::EntityRow],
        assets: &[nara_asset::AssetProductRef],
        deferred_assets: &[nara_asset::AssetProductRef],
        row: FilteredRowTarget<'_>,
        decoder: &mut dyn IncrementalColumnDecoder,
    ) -> Result<(), CookedSceneError> {
        let entity = wire_entities[row.wire_slot].id;
        let invalid = |source| CookedSceneError::Component {
            component: self.component,
            entity,
            source,
        };
        decoder
            .push(row.target_slot, row.payload)
            .map_err(invalid)?;
        if self.has_references {
            let mut missing = None;
            decoder
                .visit(&mut |reference| {
                    if missing.is_some() {
                        return;
                    }
                    missing = match reference {
                        PostcardReference::Asset {
                            reference: asset,
                            demand,
                        } => {
                            let listed = match demand {
                                AssetReferenceDemand::Immediate => {
                                    assets.binary_search(&asset).is_ok()
                                }
                                AssetReferenceDemand::Deferred => {
                                    assets.binary_search(&asset).is_ok()
                                        || deferred_assets.binary_search(&asset).is_ok()
                                }
                            };
                            (!listed).then_some(CookedSceneError::MissingAssetReference {
                                component: self.component,
                                entity,
                                asset,
                            })
                        }
                        PostcardReference::Entity(target)
                            if wire_entities
                                .binary_search_by_key(&target, |row| row.id)
                                .is_err() =>
                        {
                            Some(CookedSceneError::MissingEntityReference {
                                component: self.component,
                                entity,
                                target,
                            })
                        }
                        PostcardReference::Entity(_) => None,
                    };
                })
                .map_err(invalid)?;
            if let Some(error) = missing {
                return Err(error);
            }
        }
        Ok(())
    }
}

pub(super) trait ReadyColumn: Any + Send + Sync {
    fn insert(self: Box<Self>, world: &mut World, spawned: &[Entity]);
    #[cfg(feature = "runtime")]
    fn collect_products(
        &self,
        registry: &CookedRegistry,
        products: &mut std::collections::BTreeSet<nara_asset::AssetProductRef>,
    ) -> Result<(), CookedSceneError>;

    fn register_component(&self, world: &mut World) -> nara_ecs::bevy_ecs::component::ComponentId;

    fn visit_components(&self, visit: &mut dyn FnMut(usize, std::any::TypeId));

    #[cfg(feature = "runtime")]
    fn remap_rows(&mut self, remap: &[Option<usize>]);

    #[cfg(feature = "runtime")]
    fn component_id(&self) -> &'static str;

    #[cfg(feature = "runtime")]
    fn schema_properties(
        &self,
        index: usize,
    ) -> Result<&dyn SchemaPropertyValues, SchemaPropertyError>;
}

#[cfg(feature = "runtime")]
pub(super) trait IncrementalColumnDecoder: Send + Sync {
    fn push(&mut self, index: usize, payload: &[u8]) -> Result<(), ComponentCodecError>;
    fn visit(&self, visit: &mut dyn FnMut(PostcardReference)) -> Result<(), ComponentCodecError>;
    fn finish(self: Box<Self>) -> Box<dyn ReadyColumn>;
}

#[cfg(feature = "runtime")]
impl<T: Component + Schema> IncrementalColumnDecoder for TypedColumn<T> {
    fn push(&mut self, index: usize, payload: &[u8]) -> Result<(), ComponentCodecError> {
        self.0.push((index, T::decode_postcard(payload)?));
        Ok(())
    }

    fn visit(&self, visit: &mut dyn FnMut(PostcardReference)) -> Result<(), ComponentCodecError> {
        self.0
            .last()
            .expect("decoded row")
            .1
            .visit_postcard_references(visit)
    }

    fn finish(self: Box<Self>) -> Box<dyn ReadyColumn> {
        self
    }
}

#[cfg(feature = "runtime")]
fn new_column_builder<T: Component + Schema>(
    capacity: usize,
) -> Result<Box<dyn IncrementalColumnDecoder>, CookedSceneError> {
    Ok(Box::new(TypedColumn::<T>(wire::reserved(capacity)?)))
}

impl dyn ReadyColumn {
    pub(super) fn typed_rows<T: Component>(&self) -> Option<&[(usize, T)]> {
        (self as &dyn Any)
            .downcast_ref::<TypedColumn<T>>()
            .map(|column| column.0.as_slice())
    }

    pub(super) fn typed_rows_mut<T: Component>(&mut self) -> Option<&mut Vec<(usize, T)>> {
        (self as &mut dyn Any)
            .downcast_mut::<TypedColumn<T>>()
            .map(|column| &mut column.0)
    }
}

pub(super) struct TypedColumn<T>(pub(super) Vec<(usize, T)>);

impl<T: Component + Schema> ReadyColumn for TypedColumn<T> {
    fn insert(self: Box<Self>, world: &mut World, spawned: &[Entity]) {
        world.insert_batch(
            self.0
                .into_iter()
                .map(|(index, component)| (spawned[index], component)),
        );
    }

    fn register_component(&self, world: &mut World) -> nara_ecs::bevy_ecs::component::ComponentId {
        world.register_component::<T>()
    }

    #[cfg(feature = "runtime")]
    fn collect_products(
        &self,
        registry: &CookedRegistry,
        products: &mut std::collections::BTreeSet<nara_asset::AssetProductRef>,
    ) -> Result<(), CookedSceneError> {
        if registry
            .entries
            .get(&wire::type_hash(T::COMPONENT_ID))
            .is_some_and(|entry| entry.has_references)
        {
            for (_, component) in &self.0 {
                component
                    .visit_postcard_references(&mut |reference| {
                        if let PostcardReference::Asset {
                            reference,
                            demand: AssetReferenceDemand::Immediate,
                        } = reference
                        {
                            products.insert(reference);
                        }
                    })
                    .map_err(|source| CookedSceneError::Schema {
                        component: T::COMPONENT_ID,
                        source,
                    })?;
            }
        }
        Ok(())
    }

    fn visit_components(&self, visit: &mut dyn FnMut(usize, std::any::TypeId)) {
        for &(index, _) in &self.0 {
            visit(index, std::any::TypeId::of::<T>());
        }
    }

    #[cfg(feature = "runtime")]
    fn remap_rows(&mut self, remap: &[Option<usize>]) {
        self.0.retain_mut(|(slot, _)| {
            if let Some(new_slot) = remap[*slot] {
                *slot = new_slot;
                true
            } else {
                false
            }
        });
    }

    #[cfg(feature = "runtime")]
    fn component_id(&self) -> &'static str {
        T::COMPONENT_ID
    }

    #[cfg(feature = "runtime")]
    fn schema_properties(
        &self,
        index: usize,
    ) -> Result<&dyn SchemaPropertyValues, SchemaPropertyError> {
        let matching = self
            .0
            .binary_search_by_key(&index, |(row, _)| *row)
            .map_err(|_| SchemaPropertyError::MissingComponent(T::COMPONENT_ID))?;
        Ok(&self.0[matching].1)
    }
}

fn decode_column<T: Component + Schema>(
    scene: &CookedRows<'_>,
    column: &Column<'_>,
    entry: &Entry,
    prefab: Option<&PrefabPreparation<'_>>,
) -> Result<Box<dyn ReadyColumn>, CookedSceneError> {
    let mut values = TypedColumn::<T>(wire::reserved(column.row_count)?);
    decode_rows(scene, column, entry, prefab, &mut values)?;
    Ok(Box::new(values))
}

// Keep rows contiguous and typed. Only the codec and the destination depend on T.
trait RowDecoder {
    fn push(&mut self, index: usize, payload: &[u8]) -> Result<(), ComponentCodecError>;
    fn visit(&self, visit: &mut dyn FnMut(PostcardReference)) -> Result<(), ComponentCodecError>;
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError>;
    fn replace(&mut self, payload: &[u8]) -> Result<(), ComponentCodecError>;
}

impl<T: Schema> RowDecoder for TypedColumn<T> {
    fn push(&mut self, index: usize, payload: &[u8]) -> Result<(), ComponentCodecError> {
        self.0.push((index, T::decode_postcard(payload)?));
        Ok(())
    }
    fn visit(&self, visit: &mut dyn FnMut(PostcardReference)) -> Result<(), ComponentCodecError> {
        self.0
            .last()
            .expect("decoded row")
            .1
            .visit_postcard_references(visit)
    }
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.0.last().expect("decoded row").1.encode_component()
    }
    fn replace(&mut self, payload: &[u8]) -> Result<(), ComponentCodecError> {
        self.0.last_mut().expect("decoded row").1 = T::decode_postcard(payload)?;
        Ok(())
    }
}

#[inline(never)]
fn decode_rows(
    scene: &CookedRows<'_>,
    column: &Column<'_>,
    entry: &Entry,
    prefab: Option<&PrefabPreparation<'_>>,
    rows: &mut dyn RowDecoder,
) -> Result<(), CookedSceneError> {
    let remap = prefab.and_then(|prefab| prefab.remap.as_ref());
    column.read_rows(scene.entities.len(), |index, payload| {
        let entity = scene.entities[index].id;
        let invalid = |source| CookedSceneError::Component {
            component: entry.component,
            entity,
            source,
        };
        rows.push(index, payload).map_err(invalid)?;
        let mount_fields = prefab.and_then(|prefab| prefab.mount_fields(column.type_hash, index));
        let mut missing = None;
        let mut changed = false;
        if entry.has_references {
            rows.visit(&mut |reference| {
                if missing.is_some() {
                    return;
                }
                missing = match reference {
                    PostcardReference::Asset {
                        reference: asset,
                        demand,
                    } => {
                        let listed = match demand {
                            AssetReferenceDemand::Immediate => {
                                scene.assets.binary_search(&asset).is_ok()
                            }
                            AssetReferenceDemand::Deferred => {
                                scene.assets.binary_search(&asset).is_ok()
                                    || scene.deferred_assets.binary_search(&asset).is_ok()
                            }
                        };
                        (!listed).then_some(CookedSceneError::MissingAssetReference {
                            component: entry.component,
                            entity,
                            asset,
                        })
                    }
                    PostcardReference::Entity(target) if !scene.contains_entity(target) => {
                        Some(CookedSceneError::MissingEntityReference {
                            component: entry.component,
                            entity,
                            target,
                        })
                    }
                    PostcardReference::Entity(target) => {
                        changed |= remap.is_some_and(|remap| remap.ids[&target] != target);
                        None
                    }
                };
            })
            .map_err(invalid)?;
            if let Some(error) = missing {
                return Err(error);
            }
        }
        if changed || mount_fields.is_some() {
            let mut value = rows.encode().map_err(invalid)?;
            if let Some(remap) = remap {
                visit_entity_references_mut(&mut value, |id| {
                    if let Some(&derived) = remap.ids.get(id) {
                        *id = derived;
                    } else {
                        missing = Some(CookedSceneError::MissingEntityReference {
                            component: entry.component,
                            entity,
                            target: *id,
                        });
                    }
                });
                if let Some(error) = missing {
                    return Err(error);
                }
            }
            for (path, &authored) in mount_fields.into_iter().flatten() {
                let Ok(ComponentValue::EntityReference(id)) = value.get_path_mut(path) else {
                    return Err(CookedSceneError::Format(
                        "NPRF mount binding does not select an entity reference",
                    ));
                };
                if let Some(remap) = remap
                    && authored == remap.root
                {
                    *id = remap.root;
                }
            }
            if remap.is_some() {
                let payload = entry
                    .schema
                    .encode_postcard_value(&value)
                    .map_err(invalid)?;
                rows.replace(&payload).map_err(invalid)?;
            }
        }
        Ok(())
    })
}
