use std::{any::Any, collections::BTreeMap, sync::Arc};

use bevy_ecs::{component::Component, entity::Entity, world::World};
#[cfg(feature = "runtime")]
use nara_core::AssetId;
use nara_reflect::{
    __macro_support::{finish_postcard, read_postcard_field, write_postcard_field},
    AssetReferenceDemand, ComponentCapability, ComponentCodecError, ComponentFieldId,
    ComponentFieldPath, ComponentFieldSchema, ComponentSchemaCatalog, ComponentSchemaVersion,
    ComponentTypeId, ComponentValue, ComponentValueKind, ComponentValueRef, PostcardReference,
    Schema, TypeSchema, validate_component_value,
};

#[cfg(feature = "runtime")]
use crate::animation::{
    KeyframeValue, PrepareSchemaProperty, PropertyAnimationError, ReadSchemaProperty,
    prepare_schema_field, read_schema_field, validate_schema_keyframe,
};
use crate::{
    Name, Tags,
    components::{
        AmbientLight, AnimationSource, AudioListener3d, Billboard3dSource, Camera2dSource,
        Camera3dSource, Collider3dSource, ColliderSource, Decal3dSource, DirectionalLight,
        EnvironmentMapSource, Fog3dSource, Mesh3dSource, ModelScene3dSource,
        ParticleEmitter3dSource, PointLight, Projection3dSource, ReflectionProbe3dSource,
        RigidBody3dSource, Sensor3d, SkyboxSource, SpatialAudio3d, Spline2d, Spline3d, SpotLight,
        SpriteAnimatorSource, SpriteSource, StandardMaterialSource, TilemapSource, Trail3dSource,
        Transform2d, Transform3d, Visibility,
    },
    prefab_identity::visit_entity_references_mut,
    spatial::{AudioReverbZone3d, AudioVelocity3d, MorphWeights3d},
};

use super::{
    CookedRows, CookedSceneError, SkippedColumns, SkippedComponent, UnknownComponentPolicy,
    prefab::PrefabPreparation,
    wire::{self, Column},
};

/// Native component decoders for a particular game. Extra registrations may be unused by a scene.
#[derive(Clone, Default)]
pub struct CookedRegistry {
    entries: BTreeMap<u64, Entry>,
}

impl CookedRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn contains<T: Schema>(&self) -> bool {
        self.entries
            .get(&wire::type_hash(T::COMPONENT_ID))
            .is_some_and(|entry| entry.native_type == std::any::TypeId::of::<T>())
    }

    /// Registers one native schema with a declared Postcard codec under its stable component ID.
    pub fn register<T: Component + Schema>(&mut self) -> Result<&mut Self, CookedSceneError> {
        let component = T::COMPONENT_ID;
        let type_hash = wire::type_hash(component);
        self.check_available(type_hash, component)?;
        let schema =
            T::type_schema().map_err(|source| CookedSceneError::Schema { component, source })?;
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
        self.entries.insert(
            type_hash,
            Entry {
                component,
                #[cfg(feature = "runtime")]
                native_type: std::any::TypeId::of::<T>(),
                schema_hash: *schema.postcard_schema_hash().as_bytes(),
                has_references: schema.fields().iter().any(|field| {
                    field.has_capability(ComponentCapability::AssetRef)
                        || field.has_capability(ComponentCapability::EntityRef)
                }),
                schema: Arc::new(schema.clone()),
                decode: decode_column::<T>,
                #[cfg(feature = "runtime")]
                prepare_property: prepare_schema_field::<T>,
                #[cfg(feature = "runtime")]
                read_property: read_schema_field::<T>,
            },
        );
        Ok(self)
    }

    /// Registers the engine's native scene components.
    pub fn register_builtins(&mut self) -> Result<&mut Self, CookedSceneError> {
        let mut builtins = Self::new();
        builtins
            .register::<Name>()?
            .register::<Tags>()?
            .register::<Spline2d>()?
            .register::<Spline3d>()?
            .register::<Transform2d>()?
            .register::<Transform3d>()?
            .register::<crate::spatial::FloatingOrigin3d>()?
            .register::<crate::spatial::StreamingSource3d>()?
            .register::<crate::spatial::StreamingVolume3d>()?
            .register::<crate::spatial::WorldPartitionGridSource>()?
            .register::<MorphWeights3d>()?
            .register::<Visibility>()?
            .register::<SpriteSource>()?
            .register::<ColliderSource>()?
            .register::<TilemapSource>()?
            .register::<AnimationSource>()?
            .register::<SpriteAnimatorSource>()?
            .register::<Camera2dSource>()?
            .register::<Camera3dSource>()?
            .register::<Projection3dSource>()?
            .register::<SkyboxSource>()?
            .register::<EnvironmentMapSource>()?
            .register::<DirectionalLight>()?
            .register::<PointLight>()?
            .register::<SpotLight>()?
            .register::<AmbientLight>()?
            .register::<Fog3dSource>()?
            .register::<ReflectionProbe3dSource>()?
            .register::<Mesh3dSource>()?
            .register::<StandardMaterialSource>()?
            .register::<ModelScene3dSource>()?
            .register::<Billboard3dSource>()?
            .register::<Decal3dSource>()?
            .register::<ParticleEmitter3dSource>()?
            .register::<Trail3dSource>()?
            .register::<RigidBody3dSource>()?
            .register::<Collider3dSource>()?
            .register::<Sensor3d>()?
            .register::<AudioListener3d>()?
            .register::<AudioReverbZone3d>()?
            .register::<AudioVelocity3d>()?
            .register::<SpatialAudio3d>()?;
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
    pub(crate) fn property_applier(&self, id: &ComponentTypeId) -> Option<PrepareSchemaProperty> {
        Some(self.property_entry(id)?.prepare_property)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn property_reader(&self, id: &ComponentTypeId) -> Option<ReadSchemaProperty> {
        Some(self.property_entry(id)?.read_property)
    }

    #[cfg(feature = "runtime")]
    fn property_entry(&self, id: &ComponentTypeId) -> Option<&Entry> {
        let id = id.as_str();
        let entry = self.entries.get(&wire::type_hash(id))?;
        (entry.component == id).then_some(entry)
    }
}

type DecodeColumn = fn(
    &CookedRows<'_>,
    &Column<'_>,
    &Entry,
    Option<&PrefabPreparation<'_>>,
) -> Result<Box<dyn ReadyColumn>, CookedSceneError>;

#[derive(Clone)]
struct Entry {
    component: &'static str,
    #[cfg(feature = "runtime")]
    native_type: std::any::TypeId,
    schema_hash: [u8; 32],
    has_references: bool,
    schema: Arc<TypeSchema>,
    decode: DecodeColumn,
    #[cfg(feature = "runtime")]
    prepare_property: PrepareSchemaProperty,
    #[cfg(feature = "runtime")]
    read_property: ReadSchemaProperty,
}

pub(super) trait ReadyColumn: Any {
    fn insert(self: Box<Self>, world: &mut World, spawned: &[Entity]);

    #[cfg(feature = "runtime")]
    fn register_component(&self, world: &mut World) -> bevy_ecs::component::ComponentId;

    #[cfg(feature = "runtime")]
    fn visit_components(&self, visit: &mut dyn FnMut(usize, std::any::TypeId));

    #[cfg(feature = "runtime")]
    fn component_id(&self) -> &'static str;

    #[cfg(feature = "runtime")]
    fn validate_keyframe(
        &self,
        index: usize,
        path: &ComponentFieldPath,
        value: &KeyframeValue,
    ) -> Result<(), PropertyAnimationError>;

    #[cfg(feature = "runtime")]
    fn audio_clips(&self) -> Option<AudioClipRows<'_>>;
}

#[cfg(feature = "runtime")]
pub(super) const AUDIO_CLIP_SOURCE_ID: &str = "nara.AudioClipSource";

#[cfg(feature = "runtime")]
type AudioClipRows<'a> =
    Box<dyn Iterator<Item = (usize, Result<AssetId, ComponentCodecError>)> + 'a>;

impl dyn ReadyColumn {
    pub(super) fn typed_rows<T: Component>(&self) -> Option<&[(usize, T)]> {
        (self as &dyn Any)
            .downcast_ref::<TypedColumn<T>>()
            .map(|column| column.0.as_slice())
    }

    #[cfg(feature = "runtime")]
    pub(super) fn typed_rows_mut<T: Component>(&mut self) -> Option<&mut Vec<(usize, T)>> {
        (self as &mut dyn Any)
            .downcast_mut::<TypedColumn<T>>()
            .map(|column| &mut column.0)
    }
}

pub(super) struct TypedColumn<T>(pub(super) Vec<(usize, T)>);

impl<T: Schema> ReadyColumn for TypedColumn<T> {
    fn insert(self: Box<Self>, world: &mut World, spawned: &[Entity]) {
        world.insert_batch(
            self.0
                .into_iter()
                .map(|(index, component)| (spawned[index], component)),
        );
    }

    #[cfg(feature = "runtime")]
    fn register_component(&self, world: &mut World) -> bevy_ecs::component::ComponentId {
        world.register_component::<T>()
    }

    #[cfg(feature = "runtime")]
    fn visit_components(&self, visit: &mut dyn FnMut(usize, std::any::TypeId)) {
        for &(index, _) in &self.0 {
            visit(index, std::any::TypeId::of::<T>());
        }
    }

    #[cfg(feature = "runtime")]
    fn component_id(&self) -> &'static str {
        T::COMPONENT_ID
    }

    #[cfg(feature = "runtime")]
    fn validate_keyframe(
        &self,
        index: usize,
        path: &ComponentFieldPath,
        value: &KeyframeValue,
    ) -> Result<(), PropertyAnimationError> {
        let matching = self
            .0
            .binary_search_by_key(&index, |(row, _)| *row)
            .map_err(|_| PropertyAnimationError::MissingComponent(T::COMPONENT_ID))?;
        validate_schema_keyframe(&self.0[matching].1, path, value)
    }

    #[cfg(feature = "runtime")]
    fn audio_clips(&self) -> Option<AudioClipRows<'_>> {
        // The audio crate depends on scene. Read its stable field through the registered Schema.
        if T::COMPONENT_ID != AUDIO_CLIP_SOURCE_ID {
            return None;
        }
        let field = ComponentFieldPath::from_fields(["clip"]);
        Some(Box::new(self.0.iter().map(move |(index, component)| {
            let clip = component.get_field(&field).and_then(|value| {
                value
                    .as_asset_reference()
                    .copied()
                    .ok_or_else(|| ComponentCodecError::invalid_field("clip", "asset reference"))
            });
            (*index, clip)
        })))
    }
}

fn decode_column<T: Component + Schema>(
    scene: &CookedRows<'_>,
    column: &Column<'_>,
    entry: &Entry,
    prefab: Option<&PrefabPreparation<'_>>,
) -> Result<Box<dyn ReadyColumn>, CookedSceneError> {
    Ok(Box::new(TypedColumn(decode_rows::<T>(
        scene, column, entry, prefab,
    )?)))
}

fn decode_rows<T: Schema>(
    scene: &CookedRows<'_>,
    column: &Column<'_>,
    entry: &Entry,
    prefab: Option<&PrefabPreparation<'_>>,
) -> Result<Vec<(usize, T)>, CookedSceneError> {
    let mut values = Vec::with_capacity(column.row_count);
    let remap = prefab.and_then(|prefab| prefab.remap.as_ref());
    column.read_rows(scene.entities.len(), |index, payload| {
        let entity = scene.entities[index].id;
        let invalid = |source| CookedSceneError::Component {
            component: entry.component,
            entity,
            source,
        };
        let mut component = T::decode_postcard(payload).map_err(invalid)?;
        let mount_fields = prefab.and_then(|prefab| prefab.mount_fields(column.type_hash, index));
        let mut missing = None;
        let mut changed = false;
        if entry.has_references {
            component
                .visit_postcard_references(&mut |reference| {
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
            let mut value = component.encode_component().map_err(invalid)?;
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
                component = T::decode_postcard(&payload).map_err(invalid)?;
            }
        }
        values.push((index, component));
        Ok(())
    })?;
    Ok(values)
}

impl Schema for Name {
    const COMPONENT_ID: &'static str = "nara.Name";

    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        Ok(TypeSchema::new(
            ComponentTypeId::new(Self::COMPONENT_ID),
            "Name",
            ComponentSchemaVersion::ONE,
        )
        .with_postcard_codec()
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("value"),
            "Value",
            ComponentFieldPath::from_fields(["value"]),
            ComponentValueKind::String,
        )]))
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        validate_component_value(&Self::type_schema()?, value)?;
        value
            .field("value")?
            .as_str()
            .map(Self::new)
            .ok_or_else(|| ComponentCodecError::invalid_field("value", "string"))
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([(
            "value",
            ComponentValue::String(self.0.clone()),
        )]))
    }

    fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
        let mut bytes = Vec::new();
        write_postcard_field(&mut bytes, &self.0, "value")?;
        Ok(bytes)
    }

    fn decode_postcard(mut bytes: &[u8]) -> Result<Self, ComponentCodecError> {
        let value = read_postcard_field(&mut bytes, "value")?;
        finish_postcard(bytes)?;
        Ok(Self(value))
    }
}
