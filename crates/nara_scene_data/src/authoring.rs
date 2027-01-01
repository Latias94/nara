//! Compact RON source documents for scenes and prefabs.

pub(crate) mod compact;
mod draft;
use compact::SchemaMode;
pub use draft::{authoring_draft_catalog, validate_collider_draft_component};
pub mod prefab;
pub mod spatial_snapshot;
mod wire;

pub use crate::components::{
    ColliderSource, SpriteSource, TilemapSource, TilemapTerrainIntent, builtin_component_schemas,
};
use crate::{AnimationTargetBindings, MAX_SOURCE_DOCUMENT_BYTES};
pub use compact::CompactValueError;
pub use prefab::{
    PrefabConflictReason, PrefabOverride, PrefabOverrideOutcome, PrefabReconcileReport,
    PrefabThreeWayConflict, reconcile_prefab_overrides,
};
pub use spatial_snapshot::{
    AUTHORING_SPATIAL_SNAPSHOT_VERSION, AuthoringSpatialSnapshot, SpatialSnapshotEntity,
    SpatialUnresolvedPrefab,
};

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
};
#[cfg(any(unix, windows))]
use std::{
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

pub use nara_asset::source::content_digest as document_digest;
use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_reflect::{
    ComponentCodecError, ComponentSchema, ComponentSchemaVersion, ComponentTypeId,
    ComponentTypeIdError, ComponentValue, Schema,
};
use ron::value::RawValue;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Hashes up to 64 MiB of raw scene or prefab bytes without decoding the RON.
#[cfg(any(unix, windows))]
pub fn read_document_digest(path: &Path) -> Result<[u8; 32], SceneDocumentError> {
    Ok(document_digest(&read_document_bytes(path)?))
}

#[cfg(any(unix, windows))]
fn read_document_bytes(path: &Path) -> Result<Vec<u8>, SceneDocumentError> {
    let read = || {
        check_document_file(path.metadata()?)?;
        let file = fs::File::open(path)?;
        check_document_file(file.metadata()?)?;
        let mut bytes = Vec::new();
        file.take(MAX_SOURCE_DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        check_document_size(bytes.len() as u64)?;
        Ok(bytes)
    };
    read().map_err(|source| document_io(path, source))
}

#[cfg(any(unix, windows))]
fn check_document_file(metadata: fs::Metadata) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    check_document_size(metadata.len())
}

#[cfg(any(unix, windows))]
fn read_document_text(path: &Path) -> Result<String, SceneDocumentError> {
    String::from_utf8(read_document_bytes(path)?).map_err(|error| {
        document_io(
            path,
            io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()),
        )
    })
}

#[cfg(any(unix, windows))]
fn check_document_size(size: u64) -> io::Result<()> {
    if size > MAX_SOURCE_DOCUMENT_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "scene document exceeds 64 MiB",
        ));
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn document_io(path: &Path, source: io::Error) -> SceneDocumentError {
    SceneDocumentError::Io {
        path: path.to_owned(),
        source,
    }
}

/// A source scene or prefab. Entity order has no meaning in the file format.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneDocument {
    pub id: DocumentId,
    pub assets: BTreeMap<String, SceneAssetRecord>,
    pub entities: Vec<SceneEntity>,
    /// A sparse prefab definition. A variant stores new rows in its added_children.
    pub variant: Option<prefab::PrefabVariant>,
    /// Runtime lookup data retained when a flattened document is used as a Play snapshot.
    pub animation_targets: AnimationTargetBindings,
}

impl SceneDocument {
    #[must_use]
    pub fn new(id: DocumentId) -> Self {
        Self {
            id,
            assets: BTreeMap::new(),
            entities: Vec::new(),
            variant: None,
            animation_targets: AnimationTargetBindings::default(),
        }
    }

    /// Parses with built-in schemas. Other component payloads remain opaque.
    pub fn parse(source: &str) -> Result<Self, SceneDocumentError> {
        Self::parse_with(source, &[])
    }

    /// Parses using built-in and project schemas. Components without a matching schema version
    /// retain their original RON payload.
    pub fn parse_with(
        source: &str,
        schemas: &[ComponentSchema],
    ) -> Result<Self, SceneDocumentError> {
        Self::parse_in_mode(source, schemas, SchemaMode::Strict)
    }

    /// Parses a work in progress, permitting incomplete collider geometry only.
    pub fn parse_authoring_draft_with(
        source: &str,
        schemas: &[ComponentSchema],
    ) -> Result<Self, SceneDocumentError> {
        Self::parse_in_mode(source, schemas, SchemaMode::AuthoringDraft)
    }

    fn parse_in_mode(
        source: &str,
        schemas: &[ComponentSchema],
        mode: SchemaMode,
    ) -> Result<Self, SceneDocumentError> {
        if source.len() > MAX_SOURCE_DOCUMENT_BYTES {
            return Err(SceneDocumentError::DocumentTooLarge);
        }
        let schemas = compact::Schemas::with_mode(schemas, mode)?;
        let document = wire::decode(source, &schemas)?;
        document.validate()?;
        Ok(document)
    }

    #[cfg(any(unix, windows))]
    pub fn read(path: impl AsRef<Path>) -> Result<Self, SceneDocumentError> {
        Self::read_with(path, &[])
    }

    #[cfg(any(unix, windows))]
    pub fn read_with(
        path: impl AsRef<Path>,
        schemas: &[ComponentSchema],
    ) -> Result<Self, SceneDocumentError> {
        Self::parse_with(&read_document_text(path.as_ref())?, schemas)
    }

    /// Reads a native source document with the authoring draft policy.
    #[cfg(any(unix, windows))]
    pub fn read_authoring_draft_with(
        path: impl AsRef<Path>,
        schemas: &[ComponentSchema],
    ) -> Result<Self, SceneDocumentError> {
        Self::parse_authoring_draft_with(&read_document_text(path.as_ref())?, schemas)
    }

    /// Parses a native document and hashes the exact bytes used for parsing.
    #[cfg(any(unix, windows))]
    pub fn read_with_digest(
        path: impl AsRef<Path>,
        schemas: &[ComponentSchema],
    ) -> Result<(Self, [u8; 32]), SceneDocumentError> {
        let source = read_document_text(path.as_ref())?;
        let digest = document_digest(source.as_bytes());
        Ok((Self::parse_with(&source, schemas)?, digest))
    }

    /// Produces canonical scene RON using built-in schemas.
    pub fn to_ron(&self) -> Result<String, SceneDocumentError> {
        self.to_ron_with(&[])
    }

    /// Produces canonical scene RON with known fields in schema declaration order.
    pub fn to_ron_with(&self, schemas: &[ComponentSchema]) -> Result<String, SceneDocumentError> {
        self.encode(schemas, wire::DocumentKind::Scene, SchemaMode::Strict)
    }

    /// Encodes an authoring snapshot that may contain incomplete collider geometry.
    pub fn to_ron_authoring_draft_with(
        &self,
        schemas: &[ComponentSchema],
    ) -> Result<String, SceneDocumentError> {
        self.encode(
            schemas,
            wire::DocumentKind::Scene,
            SchemaMode::AuthoringDraft,
        )
    }

    /// Atomically replaces a native file using built-in schemas.
    #[cfg(any(unix, windows))]
    pub fn write(&self, path: impl AsRef<Path>) -> Result<(), SceneDocumentError> {
        self.write_with(path, &[])
    }

    /// Atomically replaces a native file. A `.prefab.ron` path uses the `Prefab` document name.
    #[cfg(any(unix, windows))]
    pub fn write_with(
        &self,
        path: impl AsRef<Path>,
        schemas: &[ComponentSchema],
    ) -> Result<(), SceneDocumentError> {
        let path = path.as_ref();
        let source = self.to_ron_for_path(path, schemas)?;
        nara_core::vfs::write_atomic(path, source.as_bytes())
            .map_err(|source| document_io(path, source))
    }

    /// Encodes the bytes for a native save. A `.prefab.ron` path uses the `Prefab` document name.
    #[cfg(any(unix, windows))]
    pub fn to_ron_for_path(
        &self,
        path: &Path,
        schemas: &[ComponentSchema],
    ) -> Result<String, SceneDocumentError> {
        self.encode_for_path(path, schemas, SchemaMode::Strict)
    }

    /// Encodes an authoring draft using the native scene or prefab header and size limit.
    #[cfg(any(unix, windows))]
    pub fn to_ron_authoring_draft_for_path(
        &self,
        path: &Path,
        schemas: &[ComponentSchema],
    ) -> Result<String, SceneDocumentError> {
        self.encode_for_path(path, schemas, SchemaMode::AuthoringDraft)
    }

    #[cfg(any(unix, windows))]
    fn encode_for_path(
        &self,
        path: &Path,
        schemas: &[ComponentSchema],
        mode: SchemaMode,
    ) -> Result<String, SceneDocumentError> {
        let kind = if path.file_name().is_some_and(|name| {
            matches!(
                nara_asset::classify_authoring_filename(&name.to_string_lossy()),
                Some(nara_asset::SuffixClassification::Importer {
                    importer: nara_asset::PREFAB_IMPORTER,
                    ..
                })
            )
        }) {
            wire::DocumentKind::Prefab
        } else {
            wire::DocumentKind::Scene
        };
        let source = self.encode(schemas, kind, mode)?;
        check_document_size(source.len() as u64).map_err(|error| document_io(path, error))?;
        Ok(source)
    }

    fn encode(
        &self,
        schemas: &[ComponentSchema],
        kind: wire::DocumentKind,
        mode: SchemaMode,
    ) -> Result<String, SceneDocumentError> {
        self.validate()?;
        wire::encode(self, &compact::Schemas::with_mode(schemas, mode)?, kind)
    }

    /// Returns the bindings for valid animation owners in this document.
    pub fn valid_animation_targets(&self) -> Cow<'_, AnimationTargetBindings> {
        if self.animation_targets.is_empty() {
            return Cow::Borrowed(&self.animation_targets);
        }
        let owners = self.animation_owners();
        if self
            .animation_targets
            .validate(|owner| owners.contains(&owner))
        {
            return Cow::Borrowed(&self.animation_targets);
        }
        // A flattened document remains editable. Removing an entity or its AnimationSource
        // also removes its derived binding from subsequent snapshots and cooked scenes.
        let mut current = AnimationTargetBindings::default();
        current.extend_from(&self.animation_targets, |owner| owners.contains(&owner));
        Cow::Owned(current)
    }

    fn animation_owners(&self) -> BTreeSet<EntityUuid> {
        let animation = ComponentTypeId::new(crate::components::AnimationSource::COMPONENT_ID);
        self.entities
            .iter()
            .filter(|row| row.components.contains_key(&animation))
            .map(|row| row.id)
            .collect()
    }

    /// Materializes opaque records newly covered by the supplied schemas.
    ///
    /// Each record is replaced only after it decodes and validates in full. Failed matching
    /// records are reported and retain their original bytes. Missing schemas and mismatched
    /// versions leave records untouched. Invalid document or schema setup makes no changes.
    pub fn resolve_unknown_components(
        &mut self,
        schemas: &[ComponentSchema],
    ) -> Result<Vec<SceneDocumentError>, SceneDocumentError> {
        self.validate()?;
        let schemas = compact::Schemas::new(schemas)?;
        let rows = self
            .variant
            .as_mut()
            .map_or(&mut self.entities, |v| &mut v.added_children);
        rebind_rows(rows, &self.assets, None, &schemas)
    }

    /// Checks document-local identities, parent links, asset aliases, and record metadata.
    pub fn validate(&self) -> Result<(), SceneDocumentError> {
        for (alias, asset) in &self.assets {
            if alias.is_empty() || alias.chars().any(char::is_control) {
                return Err(SceneDocumentError::InvalidAssetAlias {
                    alias: alias.clone(),
                });
            }
            if asset.hint == VfsPath::ROOT {
                return Err(SceneDocumentError::EmptyAssetHint {
                    alias: alias.clone(),
                });
            }
        }

        let rows = if let Some(variant) = &self.variant {
            if !self.entities.is_empty() || !self.animation_targets.is_empty() {
                return Err(SceneDocumentError::MixedVariant);
            }
            &variant.added_children
        } else {
            &self.entities
        };
        let mut indices = HashMap::with_capacity(rows.len());
        for (index, entity) in rows.iter().enumerate() {
            if indices.insert(entity.id, index).is_some() {
                return Err(SceneDocumentError::DuplicateEntity { entity: entity.id });
            }
            let added = entity
                .prefab
                .iter()
                .flat_map(|prefab| &prefab.added_components);
            for (component, record) in entity.components.iter().chain(added) {
                validate_component_id(entity.id, component)?;
                if record.version().get() == 0 {
                    return Err(SceneDocumentError::InvalidComponentVersion {
                        entity: entity.id,
                        component: component.clone(),
                    });
                }
                if let SceneComponent::Unknown(unknown) = record
                    && &unknown.type_id != component
                {
                    return Err(SceneDocumentError::UnknownComponentIdMismatch {
                        entity: entity.id,
                        component: component.clone(),
                        payload: unknown.type_id.clone(),
                    });
                }
            }
            if let Some(prefab) = &entity.prefab {
                for component in &prefab.removed_components {
                    validate_component_id(entity.id, component)?;
                }
            }
        }

        let mut visited_by = vec![None; rows.len()];
        for origin in 0..rows.len() {
            let mut next = Some(origin);
            while let Some(index) = next {
                let entity = &rows[index];
                match visited_by[index] {
                    Some(visitor) if visitor == origin => {
                        return Err(SceneDocumentError::HierarchyCycle { entity: entity.id });
                    }
                    Some(_) => break,
                    None => visited_by[index] = Some(origin),
                }
                next = match entity.parent {
                    // Inherited parents are validated after loading the base.
                    Some(parent) if self.variant.is_some() => indices.get(&parent).copied(),
                    Some(parent) => Some(*indices.get(&parent).ok_or(
                        SceneDocumentError::MissingParent {
                            entity: entity.id,
                            parent,
                        },
                    )?),
                    None => None,
                };
            }
        }
        Ok(())
    }
}

/// Prepares a change of schemas for authored documents and partial editor history snapshots.
pub struct SceneSchemaRebind<'a> {
    previous: compact::Schemas<'a>,
    current: compact::Schemas<'a>,
}

impl<'a> SceneSchemaRebind<'a> {
    pub fn new(
        previous: &'a [ComponentSchema],
        current: &'a [ComponentSchema],
    ) -> Result<Self, SceneDocumentError> {
        Ok(Self {
            previous: compact::Schemas::new(previous)?,
            current: compact::Schemas::new(current)?,
        })
    }

    /// Rebinds both sides of an editor schema refresh under the same draft policy.
    pub fn new_authoring_draft(
        previous: &'a [ComponentSchema],
        current: &'a [ComponentSchema],
    ) -> Result<Self, SceneDocumentError> {
        Ok(Self {
            previous: compact::Schemas::with_mode(previous, SchemaMode::AuthoringDraft)?,
            current: compact::Schemas::with_mode(current, SchemaMode::AuthoringDraft)?,
        })
    }

    /// Rebinds validated rows using their original document's asset aliases.
    ///
    /// A known record the current schema cannot encode becomes opaque at its original version.
    /// Previously opaque records that still cannot decode retain their exact payload, with
    /// diagnostics for matching schemas. If a known record cannot be preserved, no rows change.
    pub fn rebind_rows(
        &self,
        entities: &mut [SceneEntity],
        assets: &BTreeMap<String, SceneAssetRecord>,
    ) -> Result<Vec<SceneDocumentError>, SceneDocumentError> {
        rebind_rows(entities, assets, Some(&self.previous), &self.current)
    }
}

fn rebind_rows(
    entities: &mut [SceneEntity],
    assets: &BTreeMap<String, SceneAssetRecord>,
    previous: Option<&compact::Schemas<'_>>,
    current: &compact::Schemas<'_>,
) -> Result<Vec<SceneDocumentError>, SceneDocumentError> {
    let mut replacements = Vec::new();
    let mut diagnostics = Vec::new();
    for entity in entities {
        let added = entity
            .prefab
            .iter_mut()
            .flat_map(|prefab| &mut prefab.added_components);
        for (component, record) in entity.components.iter_mut().chain(added) {
            let entity = entity.id;
            let version = record.version();
            let invalid = |source| SceneDocumentError::InvalidComponentValue {
                entity,
                component: component.clone(),
                source,
            };
            let replacement = match record {
                SceneComponent::Unknown(unknown) => {
                    let Some(schema) = current.matching(component, version) else {
                        continue;
                    };
                    match compact::decode_component(&unknown.raw, schema, assets) {
                        Ok(value) => SceneComponent::known(version, value),
                        Err(source) => {
                            diagnostics.push(invalid(source));
                            continue;
                        }
                    }
                }
                SceneComponent::Known { value, .. } => {
                    let Some(previous) = previous else {
                        continue;
                    };
                    if let Some(schema) = current.matching(component, version) {
                        match compact::encode_component(value, schema, assets) {
                            Ok(_) => continue,
                            Err(source) => diagnostics.push(invalid(source)),
                        }
                    }
                    let schema = previous.matching(component, version).ok_or_else(|| {
                        SceneDocumentError::MissingComponentSchema {
                            entity,
                            component: component.clone(),
                            version,
                        }
                    })?;
                    let raw = preserve_component(value, schema, assets).map_err(invalid)?;
                    SceneComponent::Unknown(UnknownComponent {
                        type_id: component.clone(),
                        version,
                        raw,
                    })
                }
            };
            replacements.push((record, replacement));
        }
    }
    for (record, replacement) in replacements {
        *record = replacement;
    }
    Ok(diagnostics)
}

fn preserve_component(
    value: &ComponentValue,
    schema: &ComponentSchema,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<RawRon, CompactValueError> {
    if schema
        .fields()
        .iter()
        .all(|field| field.default_value().is_none())
    {
        return compact::encode_component(value, schema, assets);
    }
    let value = schema.with_defaults(value.clone())?;
    let mut schema = schema.clone();
    for field in &mut schema.fields {
        field.default_value = None;
    }
    compact::encode_component(&value, &schema, assets)
}

fn validate_component_id(
    entity: EntityUuid,
    component: &ComponentTypeId,
) -> Result<(), SceneDocumentError> {
    ComponentTypeId::try_new(component.as_str())
        .map(drop)
        .map_err(|source| SceneDocumentError::InvalidComponentId { entity, source })
}

/// An asset alias binds a short source name to an ID and an asset-root-relative path hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneAssetRecord {
    pub id: AssetId,
    pub hint: VfsPath,
}

/// One entity in the flat source table.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneEntity {
    pub id: EntityUuid,
    pub name: String,
    pub parent: Option<EntityUuid>,
    pub components: BTreeMap<ComponentTypeId, SceneComponent>,
    pub prefab: Option<PrefabInstance>,
}

impl SceneEntity {
    /// Exact 3D products and their expected kinds for Cook and Export validation.
    pub fn asset_links_3d(
        &self,
    ) -> Result<
        impl Iterator<Item = (nara_asset::AssetProductRef, nara_asset::NpakEntryKind)> + use<>,
        SceneComponentError,
    > {
        use crate::components::Links3d;

        let mut links = Vec::new();
        Links3d {
            skybox: self.typed()?.as_ref(),
            environment: self.typed()?.as_ref(),
            probe: self.typed()?.as_ref(),
            mesh: self.typed()?.as_ref(),
            material: self.typed()?.as_ref(),
            model: self.typed()?.as_ref(),
            collider: self.typed()?.as_ref(),
            sprite_3d: self.typed()?.as_ref(),
            billboard: self.typed()?.as_ref(),
            particles: self.typed()?.as_ref(),
            trail: self.typed()?.as_ref(),
            blade_trail: self.typed()?.as_ref(),
            decal: self.typed()?.as_ref(),
            vfx_effect: self.typed()?.as_ref(),
        }
        .visit(&mut |_, reference, kind| links.push((reference, kind)));
        Ok(links.into_iter())
    }

    #[must_use]
    pub fn new(id: EntityUuid, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            parent: None,
            components: BTreeMap::new(),
            prefab: None,
        }
    }

    /// Encodes a typed component at its current schema version.
    pub fn set<T: Schema>(&mut self, component: &T) -> Result<(), SceneComponentError> {
        let schema = provider_schema::<T>()?;
        let value = schema.with_defaults(component.encode_component()?)?;
        self.components.insert(
            schema.id().clone(),
            SceneComponent::known(schema.version(), value),
        );
        Ok(())
    }

    /// Reads the component selected by the schema's ID. An absent component returns `None`.
    pub fn typed<T: Schema>(&self) -> Result<Option<T>, SceneComponentError> {
        let id = ComponentTypeId::try_new(T::COMPONENT_ID)?;
        self.components
            .get(&id)
            .map(SceneComponent::typed::<T>)
            .transpose()
    }
}

/// Sparse baseline captured from the effective parent value when an override was authored.
///
/// Allows 3-way prefab reconciliation to distinguish unchanged base values, explicit removals,
/// and true concurrent edits without guessing from the current base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverrideBaseline {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<RawRon>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub removed: bool,
    #[serde(default)]
    pub schema_version: ComponentSchemaVersion,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Raw RON insertion entry stored inside a [`RawKeyedListPatch`] so project-schema items survive
/// schema-free scene parsing and round-trip cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawKeyedListInsert {
    pub anchor: nara_reflect::InsertAnchor,
    pub value: RawRon,
}

/// Sparse, schema-optional wire form of [`nara_reflect::KeyedListPatch`] persisted inline on a
/// [`PrefabInstance`] or [`prefab::PrefabVariant`] and lowered to flat data during expansion/cook.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawKeyedListPatch {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub remove: BTreeSet<nara_reflect::ComponentPropertyKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub insert: Vec<RawKeyedListInsert>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reorder: Vec<nara_reflect::KeyedListReorder>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub patch: BTreeMap<nara_reflect::ComponentPropertyKey, BTreeMap<String, RawRon>>,
}

impl RawKeyedListPatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty()
            && self.insert.is_empty()
            && self.reorder.is_empty()
            && self.patch.is_empty()
    }
}

/// An instance's source reference and sparse edits.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefabInstance {
    pub asset: AssetId,
    pub overrides: BTreeMap<String, RawRon>,
    pub override_baselines: BTreeMap<String, OverrideBaseline>,
    pub keyed_list_patches: BTreeMap<String, RawKeyedListPatch>,
    pub added_components: BTreeMap<ComponentTypeId, SceneComponent>,
    pub removed_components: BTreeSet<ComponentTypeId>,
}

impl PrefabInstance {
    #[must_use]
    pub fn new(asset: AssetId) -> Self {
        Self {
            asset,
            overrides: BTreeMap::new(),
            override_baselines: BTreeMap::new(),
            keyed_list_patches: BTreeMap::new(),
            added_components: BTreeMap::new(),
            removed_components: BTreeSet::new(),
        }
    }
}

/// One versioned component payload, decoded only when its schema is available.
#[derive(Debug, Clone)]
pub enum SceneComponent {
    Known {
        version: ComponentSchemaVersion,
        value: ComponentValue,
    },
    Unknown(UnknownComponent),
}

// Source snapshots must detect edits that change only the sign bit of a float.
impl PartialEq for SceneComponent {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Known { value: a, .. }, Self::Known { value: b, .. }) => {
                self.version() == other.version() && nara_reflect::same_representation(a, b)
            }
            (Self::Unknown(a), Self::Unknown(b)) => a == b,
            _ => false,
        }
    }
}

impl SceneComponent {
    #[must_use]
    pub const fn known(version: ComponentSchemaVersion, value: ComponentValue) -> Self {
        Self::Known { version, value }
    }

    #[must_use]
    pub const fn version(&self) -> ComponentSchemaVersion {
        match self {
            Self::Known { version, .. } => *version,
            Self::Unknown(unknown) => unknown.version,
        }
    }

    #[must_use]
    pub const fn value(&self) -> Option<&ComponentValue> {
        match self {
            Self::Known { value, .. } => Some(value),
            Self::Unknown(_) => None,
        }
    }

    #[must_use]
    pub const fn value_mut(&mut self) -> Option<&mut ComponentValue> {
        match self {
            Self::Known { value, .. } => Some(value),
            Self::Unknown(_) => None,
        }
    }

    /// Decodes a known record already selected by the schema's component ID.
    pub fn typed<T: Schema>(&self) -> Result<T, SceneComponentError> {
        let schema = provider_schema::<T>()?;
        Ok(T::decode_component(self.validated_value(&schema)?.into())?)
    }

    fn validated_value(
        &self,
        schema: &ComponentSchema,
    ) -> Result<&ComponentValue, SceneComponentError> {
        let stored = self.version();
        if stored != schema.version() {
            return Err(SceneComponentError::VersionMismatch {
                component: schema.id().clone(),
                stored,
                current: schema.version(),
            });
        }
        let value = self.value().ok_or_else(|| SceneComponentError::Opaque {
            component: schema.id().clone(),
        })?;
        nara_reflect::validate_component_value(schema, value)?;
        Ok(value)
    }
}

/// A component whose payload cannot be bound to the available schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownComponent {
    pub type_id: ComponentTypeId,
    pub version: ComponentSchemaVersion,
    pub raw: RawRon,
}

/// One validated RON value, retaining token spelling and comments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RawRon(Box<RawValue>);

impl RawRon {
    pub fn from_ron(source: &str) -> Result<Self, ron::error::SpannedError> {
        RawValue::from_ron(source).map(|raw| Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_ron(&self) -> &str {
        self.0.get_ron()
    }
}

fn provider_schema<T: Schema>() -> Result<ComponentSchema, SceneComponentError> {
    let id = ComponentTypeId::try_new(T::COMPONENT_ID)?;
    let schema = T::type_schema()?;
    if schema.id() != &id {
        return Err(SceneComponentError::ProviderIdMismatch {
            expected: T::COMPONENT_ID,
            actual: schema.id().clone(),
        });
    }
    if schema.version().get() == 0 {
        return Err(SceneComponentError::InvalidProviderVersion { component: id });
    }
    Ok(schema)
}

#[derive(Debug, Error)]
pub enum SceneDocumentError {
    #[error("a prefab variant cannot also contain concrete entities or animation bindings")]
    MixedVariant,
    #[error("resolve prefab variants before using a concrete scene")]
    UnresolvedVariant,
    #[error("scene document exceeds 64 MiB")]
    DocumentTooLarge,
    #[error("invalid flattened animation target bindings")]
    InvalidAnimationTargets,
    #[cfg(any(unix, windows))]
    #[error("could not access scene document {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid source scene RON: {0}")]
    Parse(#[from] ron::error::SpannedError),
    #[error("could not serialize source scene: {0}")]
    Serialize(#[source] ron::Error),
    #[error("unsupported scene document version {0}; expected version 1")]
    UnsupportedVersion(u32),
    #[error("scene documents use the standard RON syntax without extension directives")]
    Extensions,
    #[error("could not load built-in scene schemas: {0}")]
    BuiltinSchemas(#[source] ComponentCodecError),
    #[error("duplicate project schema for {component}")]
    DuplicateSchema { component: ComponentTypeId },
    #[error("invalid asset alias {alias:?}")]
    InvalidAssetAlias { alias: String },
    #[error("asset alias {alias:?} has an empty path hint")]
    EmptyAssetHint { alias: String },
    #[error("duplicate entity UUID {entity}")]
    DuplicateEntity { entity: EntityUuid },
    #[error("entity {entity} has missing parent {parent}")]
    MissingParent {
        entity: EntityUuid,
        parent: EntityUuid,
    },
    #[error("entity {entity} participates in a parent cycle")]
    HierarchyCycle { entity: EntityUuid },
    #[error("entity {entity} has an invalid component ID: {source}")]
    InvalidComponentId {
        entity: EntityUuid,
        #[source]
        source: ComponentTypeIdError,
    },
    #[error("entity {entity} has schema version zero for {component}")]
    InvalidComponentVersion {
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[error("entity {entity} supplies a version for absent component {component}")]
    OrphanComponentVersion {
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[error("entity {entity} has opaque payload for {payload} under component key {component}")]
    UnknownComponentIdMismatch {
        entity: EntityUuid,
        component: ComponentTypeId,
        payload: ComponentTypeId,
    },
    #[error(
        "entity {entity} cannot save known {component} without schema version {}",
        .version.get()
    )]
    MissingComponentSchema {
        entity: EntityUuid,
        component: ComponentTypeId,
        version: ComponentSchemaVersion,
    },
    #[error("entity {entity} has an invalid {component} value: {source}")]
    InvalidComponentValue {
        entity: EntityUuid,
        component: ComponentTypeId,
        #[source]
        source: CompactValueError,
    },
    #[error("entity {entity} has prefab edits without a prefab reference")]
    OrphanPrefabEdits { entity: EntityUuid },
    #[error("entity {entity} removes component {component} more than once")]
    DuplicateRemovedComponent {
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[error("entity {entity} has an invalid prefab reference: {source}")]
    InvalidPrefabReference {
        entity: EntityUuid,
        #[source]
        source: CompactValueError,
    },
}

#[cfg(test)]
#[test]
fn source_document_limit_is_inclusive() {
    let document = SceneDocument::new("f2ccaa32-1010-7000-8000-000000000001".parse().unwrap());
    let mut source = document.to_ron().unwrap();
    source.extend(std::iter::repeat_n(
        ' ',
        MAX_SOURCE_DOCUMENT_BYTES - 1 - source.len(),
    ));
    assert_eq!(SceneDocument::parse(&source).unwrap(), document);
    source.push(' ');
    assert_eq!(SceneDocument::parse(&source).unwrap(), document);
    source.push(' ');
    assert!(matches!(
        SceneDocument::parse_with(&source, &[]),
        Err(SceneDocumentError::DocumentTooLarge)
    ));
}

#[derive(Debug, Error)]
pub enum SceneComponentError {
    #[error(transparent)]
    InvalidId(#[from] ComponentTypeIdError),
    #[error("component provider declares '{expected}' but provided schema '{actual}'")]
    ProviderIdMismatch {
        expected: &'static str,
        actual: ComponentTypeId,
    },
    #[error("component provider for '{component}' has schema version zero")]
    InvalidProviderVersion { component: ComponentTypeId },
    #[error("component '{component}' has schema version {}, provider uses {}", .stored.get(), .current.get())]
    VersionMismatch {
        component: ComponentTypeId,
        stored: ComponentSchemaVersion,
        current: ComponentSchemaVersion,
    },
    #[error("component '{component}' is opaque; refresh the scene's schema before reading it")]
    Opaque { component: ComponentTypeId },
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
}
