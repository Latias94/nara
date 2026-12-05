use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nara_core::{
    DocumentId, EntityUuid,
    dev_channel::{DevFrameEncoding, DevFrameKind, TOPIC_BRIDGE},
};
use nara_reflect::{
    ActionDescriptor, ComponentFieldPath, ComponentFieldPathError, ComponentTypeId, ComponentValue,
    RuntimeComponentCapability,
    runtime_wire::{decode_json, encode_json_to_writer},
};
use nara_scene::authoring::{
    SceneAsset, SceneComponent, SceneEntity, document_digest,
    prefab::{
        ExpandedScene, PrefabOverrideError, PrefabOverridePath, decode_override_value,
        encode_override_value,
    },
};
use serde::{Deserialize, Serialize};

use super::*;
use crate::{
    EditorCommand, EditorError, EditorSession, PrefabApplyWorkspace,
    document::{check_editable_field, compact_assets},
};

const PROTOCOL_VERSION: u32 = 1;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

mod writes;
pub(super) use writes::PendingWrites;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplePhase {
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LiveSampleStamp {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
    pub sample_phase: SamplePhase,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LiveFence {
    pub session_epoch: Option<u64>,
    pub control_gen: Option<u64>,
    pub fixed_tick: Option<u64>,
    pub sample_phase: Option<SamplePhase>,
}

impl From<LiveSampleStamp> for LiveFence {
    fn from(stamp: LiveSampleStamp) -> Self {
        Self {
            session_epoch: Some(stamp.session_epoch),
            control_gen: Some(stamp.control_gen),
            fixed_tick: Some(stamp.fixed_tick),
            sample_phase: Some(stamp.sample_phase),
        }
    }
}

/// A world-scoped SceneInstanceId on the wire. The authoring-only supervisor does not link
/// the scene runtime or construct an ECS instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LiveSceneInstanceId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct LiveEntityAddress {
    pub instance: LiveSceneInstanceId,
    pub entity: EntityUuid,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiveFieldAddress {
    pub target: LiveEntityAddress,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveFieldSample {
    pub stamp: LiveSampleStamp,
    pub field: LiveFieldAddress,
    pub value: ComponentValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayProvenance {
    pub session_epoch: u64,
    pub target: LiveEntityAddress,
}

/// The exact authored values used to launch Snapshot Play, including expanded prefab values.
/// Binding an instance does not replace or refresh any of those values.
#[derive(Debug, Clone)]
pub struct PlayBaselineSnapshot {
    scene: SceneDocument,
    entities: BTreeMap<EntityUuid, usize>,
    instance: Option<(u64, LiveSceneInstanceId)>,
    mounted_asset: Option<AssetId>,
    schemas: Option<ComponentSchemaCatalog>,
    prefab_origins: BTreeMap<EntityUuid, PrefabOrigin>,
}

impl PlayBaselineSnapshot {
    pub fn from_scene(mut scene: SceneDocument) -> Self {
        let prefab_origins = take_prefab_origins(&mut scene);
        let entities = scene
            .entities
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id, index))
            .collect();
        Self {
            scene,
            entities,
            instance: None,
            mounted_asset: None,
            schemas: None,
            prefab_origins,
        }
    }

    pub(super) fn for_launch(
        scene: SceneDocument,
        schemas: ComponentSchemaCatalog,
        mounted_asset: Option<AssetId>,
    ) -> Self {
        let mut baseline = Self::from_scene(scene);
        baseline.schemas = Some(schemas);
        baseline.mounted_asset = mounted_asset;
        baseline
    }

    pub(super) fn write_scene(&self, path: &Path) -> Result<(), SceneDocumentError> {
        let schemas = self
            .schemas
            .as_ref()
            .map_or(&[][..], ComponentSchemaCatalog::components);
        self.scene.write_with(path, schemas)
    }

    /// Constructs a pure-data baseline when the caller already knows the launched instance.
    /// Use [`Self::for_instance_with_schemas`] to retain the defaults of the launch schema.
    pub fn for_instance(scene: SceneDocument, epoch: u64, instance: LiveSceneInstanceId) -> Self {
        let mut baseline = Self::from_scene(scene);
        baseline.instance = Some((epoch, instance));
        baseline
    }

    /// Constructs a bound baseline with the schemas used for the launch snapshot.
    pub fn for_instance_with_schemas(
        scene: SceneDocument,
        schemas: ComponentSchemaCatalog,
        epoch: u64,
        instance: LiveSceneInstanceId,
    ) -> Self {
        let mut baseline = Self::for_launch(scene, schemas, None);
        baseline.instance = Some((epoch, instance));
        baseline
    }

    pub fn document_id(&self) -> DocumentId {
        self.scene.id
    }

    pub fn mounted_asset(&self) -> Option<AssetId> {
        self.mounted_asset
    }

    fn check_sample_epoch(&self, sample: &LiveFieldSample) -> Result<(), CaptureError> {
        if self
            .instance
            .is_some_and(|(epoch, _)| epoch == sample.stamp.session_epoch)
        {
            Ok(())
        } else {
            Err(CaptureError::ProvenanceMismatch)
        }
    }

    pub fn provenance(&self, entity: EntityUuid) -> Option<PlayProvenance> {
        let (session_epoch, instance) = self.instance?;
        self.entities
            .contains_key(&entity)
            .then_some(PlayProvenance {
                session_epoch,
                target: LiveEntityAddress { instance, entity },
            })
    }

    fn bind_main_scene(&mut self, capabilities: &LiveCapabilities) {
        if self.instance.is_none()
            && let Some(main) = capabilities.main_scene
            && self.mounted_asset.is_none_or(|asset| main.asset == asset)
            && capabilities
                .startup_document
                .map_or(self.mounted_asset == Some(main.asset), |document| {
                    document == self.document_id()
                })
        {
            self.mounted_asset = Some(main.asset);
            self.instance = Some((capabilities.stamp.session_epoch, main.instance));
        }
    }

    fn compared_values(
        &self,
        authoring: &EditorSession,
        sample: &LiveFieldSample,
    ) -> Result<(ComponentValue, ComponentValue), CaptureError> {
        CaptureComparison::new(self, authoring)?.values(sample)
    }

    pub fn diff(
        &self,
        authoring: &EditorSession,
        sample: &LiveFieldSample,
    ) -> Result<LiveFieldDiff3Way, CaptureError> {
        let (baseline, current) = self.compared_values(authoring, sample)?;
        Ok(LiveFieldDiff3Way::compare(&baseline, sample, &current))
    }

    /// Captures the sampled value exactly once through the ordinary authoring history.
    pub fn capture_live_value(
        &self,
        authoring: &mut EditorSession,
        sample: &LiveFieldSample,
        resolution: CaptureResolution,
    ) -> Result<bool, CaptureError> {
        let (baseline, current) = self.compared_values(authoring, sample)?;
        if current == sample.value {
            return Ok(false);
        }
        if current != baseline && resolution != CaptureResolution::OverwriteWithLive {
            return Err(CaptureError::Conflict(Box::new(CaptureConflict {
                baseline,
                live: sample.value.clone(),
                authoring: current,
                stamp: sample.stamp,
            })));
        }
        let command = capture_command(authoring, sample)?;
        let mut staged = authoring.snapshot_for_background()?;
        if !staged.apply(command.clone())? {
            return Ok(false);
        }
        let schemas = staged.registry().catalog();
        staged
            .document()
            .scene()
            .to_ron_with(schemas.components())?;
        CompactScene::new(staged.preview_scene(), schemas)
            .field(&sample.field)?
            .ok_or(CaptureError::MissingAuthoringField)?;
        Ok(authoring.apply(command)?)
    }

    /// Applies selected live changes as one authoring edit after validating the whole batch.
    pub fn capture_live_batch(
        &self,
        authoring: &mut EditorSession,
        samples: &[LiveFieldSample],
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        self.capture_matching(authoring, samples, policy, false)
    }

    pub fn capture_live_component(
        &self,
        authoring: &mut EditorSession,
        samples: &[LiveFieldSample],
        entity: EntityUuid,
        component: &ComponentTypeId,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        self.capture_matching(
            authoring,
            samples.iter().filter(|sample| {
                sample.field.target.entity == entity && &sample.field.component == component
            }),
            policy,
            false,
        )
    }

    pub fn capture_live_entity(
        &self,
        authoring: &mut EditorSession,
        samples: &[LiveFieldSample],
        entity: EntityUuid,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        self.capture_matching(
            authoring,
            samples
                .iter()
                .filter(|sample| sample.field.target.entity == entity),
            policy,
            false,
        )
    }

    /// Uses the workspace's normal publication and paired history checks.
    pub fn capture_live_batch_in_workspace(
        &self,
        workspace: &mut PrefabApplyWorkspace,
        document: DocumentId,
        samples: &[LiveFieldSample],
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let (command, report) =
            self.prepare_capture(workspace.session(document)?, samples, policy, false)?;
        if let Some(command) = command {
            workspace.apply(document, command)?;
        }
        Ok(report)
    }

    fn capture_matching<'a>(
        &self,
        authoring: &mut EditorSession,
        samples: impl IntoIterator<Item = &'a LiveFieldSample>,
        policy: BatchCapturePolicy,
        skip_detached: bool,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let (command, report) = self.prepare_capture(authoring, samples, policy, skip_detached)?;
        if let Some(command) = command {
            apply_capture(authoring, command, skip_detached)?;
        }
        Ok(report)
    }

    fn prepare_capture<'a>(
        &self,
        authoring: &EditorSession,
        samples: impl IntoIterator<Item = &'a LiveFieldSample>,
        policy: BatchCapturePolicy,
        skip_detached: bool,
    ) -> Result<(Option<EditorCommand>, BatchCaptureReport), BatchCaptureError> {
        let samples: Vec<_> = samples.into_iter().collect();
        validate_batch_addresses(samples.iter().map(|sample| &sample.field))?;
        let mut comparison = CaptureComparison::new(self, authoring)?;
        let mut report = BatchCaptureReport::default();
        let mut conflicts = Vec::new();
        let mut invalid_sample = None;
        let mut accepted = Vec::new();
        for (index, sample) in samples.into_iter().enumerate() {
            let field = &sample.field;
            let (baseline, current) = match comparison.values(sample) {
                Ok(values) => values,
                Err(error) => match DetachedLiveReason::from_error(&error) {
                    Some(reason) if skip_detached => {
                        report.detached.push(DetachedLiveField {
                            field: field.clone(),
                            reason,
                        });
                        continue;
                    }
                    _ => {
                        invalid_sample
                            .get_or_insert_with(|| BatchCaptureError::invalid(index, field, error));
                        continue;
                    }
                },
            };
            if let Err(error) = validate_live_value(authoring, sample) {
                invalid_sample
                    .get_or_insert_with(|| BatchCaptureError::invalid(index, field, error));
            }
            match LiveFieldDiff3Way::compare(&baseline, sample, &current) {
                LiveFieldDiff3Way::LiveOnlyChanged => accepted.push((index, sample)),
                LiveFieldDiff3Way::ConflictBothChanged => {
                    let resolution = policy.resolve(field);
                    if resolution == Some(CaptureResolution::OverwriteWithLive) {
                        accepted.push((index, sample));
                        continue;
                    }
                    let conflict = BatchCaptureConflict {
                        field: field.clone(),
                        values: CaptureConflict {
                            baseline,
                            live: sample.value.clone(),
                            authoring: current,
                            stamp: sample.stamp,
                        },
                    };
                    if resolution.is_some() {
                        report.skipped_conflicts.push(conflict);
                    } else {
                        conflicts.push(conflict);
                    }
                }
                LiveFieldDiff3Way::ConvergedSameValue => report.converged.push(field.clone()),
                _ => {}
            }
        }
        if !conflicts.is_empty() {
            return Err(BatchCaptureError::Conflicts(conflicts));
        }
        if let Some(error) = invalid_sample {
            return Err(error);
        }
        let command = stage_capture(authoring, &comparison, &accepted, skip_detached)?;
        if command.is_some() {
            report.captured_count = accepted.len();
        }
        Ok((command, report))
    }
}

fn validate_batch_addresses<'a>(
    fields: impl IntoIterator<Item = &'a LiveFieldAddress>,
) -> Result<(), BatchCaptureError> {
    let mut sorted = BTreeSet::new();
    for (index, field) in fields.into_iter().enumerate() {
        if !sorted.insert(field) {
            return Err(BatchCaptureError::DuplicateField {
                index,
                field: field.clone(),
            });
        }
    }
    let mut fields = sorted.into_iter();
    if let Some(mut ancestor) = fields.next() {
        for descendant in fields {
            if ancestor.target == descendant.target
                && ancestor.component == descendant.component
                && descendant
                    .path
                    .segments()
                    .starts_with(ancestor.path.segments())
            {
                return Err(BatchCaptureError::OverlappingFields(Box::new(
                    OverlappingLiveFields {
                        ancestor: ancestor.clone(),
                        descendant: descendant.clone(),
                    },
                )));
            }
            ancestor = descendant;
        }
    }
    Ok(())
}

fn validate_live_value(
    authoring: &EditorSession,
    sample: &LiveFieldSample,
) -> Result<(), CaptureError> {
    let field = &sample.field;
    let registry = authoring.registry();
    let schema = registry.editable(&field.component)?;
    check_editable_field(schema, &field.path)?;
    let path = override_path(field)?;
    let schemas = registry.catalog();
    let assets = &authoring.preview_scene().assets;
    if path
        .value_shape(schemas)?
        .is_some_and(|shape| !compact_assets(&shape, &sample.value))
    {
        return Err(EditorError::NonCompactAssetReference(field.path.clone()).into());
    }
    let encoded = encode_override_value(&path, &sample.value, schemas, assets)?;
    if decode_override_value(&path, &encoded, schemas, assets)? != sample.value {
        return Err(CaptureError::RoundTripMismatch);
    }
    Ok(())
}

fn override_path(field: &LiveFieldAddress) -> Result<PrefabOverridePath, PrefabOverrideError> {
    PrefabOverridePath::new([], field.component.clone(), field.path.clone())
}

fn stage_capture(
    authoring: &EditorSession,
    comparison: &CaptureComparison<'_>,
    accepted: &[(usize, &LiveFieldSample)],
    skip_detached: bool,
) -> Result<Option<EditorCommand>, BatchCaptureError> {
    if accepted.is_empty() {
        return Ok(None);
    }
    let mut local = BTreeMap::new();
    let mut commands = Vec::new();
    for &(index, sample) in accepted {
        let field = &sample.field;
        if comparison.origins.contains_key(&field.target.entity) {
            commands.push((index, set_field_command(sample)));
        } else {
            local
                .entry((field.target.entity, &field.component))
                .or_insert_with(Vec::new)
                .push((index, sample));
        }
    }
    for ((entity, component), edits) in local {
        let (index, _) = edits[0];
        let record = &comparison.source[&entity].components[component];
        let schema = authoring.registry().editable(component)?;
        let mut value = record
            .value()
            .ok_or_else(|| EditorError::ReadOnlyComponent(component.clone()))?
            .clone();
        for (index, sample) in edits {
            set_sparse_field(schema, &mut value, sample)
                .map_err(|error| BatchCaptureError::invalid(index, &sample.field, error))?;
        }
        let command = EditorCommand::SetComponent {
            entities: vec![entity],
            component: component.clone(),
            value: SceneComponent::known(record.version(), value),
        };
        commands.push((index, command));
    }
    commands.sort_unstable_by_key(|(index, _)| *index);
    let mut commands: Vec<_> = commands.into_iter().map(|(_, command)| command).collect();
    let command = if commands.len() == 1 {
        commands.remove(0)
    } else {
        EditorCommand::Batch(commands)
    };
    let mut staged = authoring.snapshot_for_background()?;
    if !apply_capture(&mut staged, command.clone(), skip_detached)? {
        return Ok(None);
    }
    let round_tripped = compact_capture_scene(&staged)?;
    let mut saved = CompactScene::new(&round_tripped, staged.registry().catalog());
    for &(index, sample) in accepted {
        let normalized = saved
            .field(&sample.field)
            .map_err(|error| BatchCaptureError::invalid(index, &sample.field, error))?;
        if normalized.as_ref() != Some(&sample.value) {
            return Err(BatchCaptureError::invalid(
                index,
                &sample.field,
                CaptureError::RoundTripMismatch,
            ));
        }
    }
    Ok(Some(command))
}

fn apply_capture(
    authoring: &mut EditorSession,
    command: EditorCommand,
    review: bool,
) -> Result<bool, EditorError> {
    if review {
        authoring.apply_live_review(command)
    } else {
        authoring.apply(command)
    }
}

fn compact_capture_scene(authoring: &EditorSession) -> Result<SceneDocument, CaptureError> {
    let schemas = authoring.registry().catalog();
    let ron = authoring
        .document()
        .scene()
        .to_ron_with(schemas.components())?;
    let saved = SceneDocument::parse_with(&ron, schemas.components())?;
    if authoring.expanded_scene().is_some() {
        let projection = expand_prefabs_for_editor(&saved, schemas, |asset| {
            authoring
                .prefab_sources()
                .get(&asset)
                .cloned()
                .ok_or("missing prefab source")
        })?;
        Ok(projection.document)
    } else {
        Ok(saved)
    }
}

fn set_field_command(sample: &LiveFieldSample) -> EditorCommand {
    EditorCommand::SetField {
        entities: vec![sample.field.target.entity],
        component: sample.field.component.clone(),
        path: sample.field.path.clone(),
        value: sample.value.clone(),
    }
}

fn capture_command(
    authoring: &EditorSession,
    sample: &LiveFieldSample,
) -> Result<EditorCommand, CaptureError> {
    let field = &sample.field;
    let entity = field.target.entity;
    let schema = authoring.registry().editable(&field.component)?;
    check_editable_field(schema, &field.path)?;
    if authoring.is_inherited_entity(entity) {
        return Ok(set_field_command(sample));
    }
    let Some(record) = authoring
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == entity)
        .and_then(|row| row.components.get(&field.component))
    else {
        return Err(CaptureError::MissingAuthoringField);
    };
    let mut value = record
        .value()
        .ok_or_else(|| EditorError::ReadOnlyComponent(field.component.clone()))?
        .clone();
    set_sparse_field(schema, &mut value, sample)?;
    Ok(EditorCommand::SetComponent {
        entities: vec![entity],
        component: field.component.clone(),
        value: SceneComponent::known(record.version(), value),
    })
}

fn set_sparse_field(
    schema: &ComponentSchema,
    value: &mut ComponentValue,
    sample: &LiveFieldSample,
) -> Result<(), CaptureError> {
    let path = &sample.field.path;
    let segments = path.segments();
    for length in 1..segments.len() {
        let prefix = ComponentFieldPath::new(segments[..length].iter().cloned());
        if matches!(
            value.get_path(&prefix),
            Err(ComponentFieldPathError::MissingField { .. })
        ) {
            // A declared composite default supplies its own structure. Parents shared by
            // separately declared fields only need an empty record to hold the selected leaf.
            let container = schema
                .fields()
                .iter()
                .find(|field| field.path() == &prefix)
                .and_then(|field| field.default_value())
                .cloned()
                .unwrap_or_else(|| ComponentValue::Map(BTreeMap::new()));
            value
                .set_path(&prefix, container)
                .map_err(EditorError::from)?;
        }
    }
    value
        .set_path(path, sample.value.clone())
        .map_err(EditorError::from)?;
    Ok(())
}

fn index_entities(scene: &SceneDocument) -> BTreeMap<EntityUuid, &SceneEntity> {
    scene.entities.iter().map(|row| (row.id, row)).collect()
}

struct CompactScene<'a> {
    probe: SceneDocument,
    schemas: &'a ComponentSchemaCatalog,
    rows: BTreeMap<EntityUuid, &'a SceneEntity>,
    values: BTreeMap<EntityUuid, BTreeMap<ComponentTypeId, ComponentValue>>,
}

impl<'a> CompactScene<'a> {
    fn new(scene: &'a SceneDocument, schemas: &'a ComponentSchemaCatalog) -> Self {
        Self {
            probe: SceneDocument {
                assets: scene.assets.clone(),
                ..SceneDocument::new(scene.id)
            },
            schemas,
            rows: index_entities(scene),
            values: BTreeMap::new(),
        }
    }

    fn record(&self, field: &LiveFieldAddress) -> Option<&'a SceneComponent> {
        self.rows
            .get(&field.target.entity)?
            .components
            .get(&field.component)
    }

    fn field(&mut self, field: &LiveFieldAddress) -> Result<Option<ComponentValue>, CaptureError> {
        let Some(record) = self.record(field) else {
            return Ok(None);
        };
        let values = self.values.entry(field.target.entity).or_default();
        if !values.contains_key(&field.component) {
            let schemas = self.schemas.components();
            let schema = schemas
                .binary_search_by(|schema| schema.id().cmp(&field.component))
                .ok()
                .map(|index| &schemas[index])
                .filter(|schema| schema.version() == record.version())
                .ok_or(CaptureError::StaleSchema)?;
            let value = record.value().ok_or(CaptureError::StaleSchema)?;
            let mut row = SceneEntity::new(field.target.entity, "Field sample");
            row.components.insert(
                field.component.clone(),
                SceneComponent::known(record.version(), schema.with_defaults(value.clone())?),
            );
            self.probe.entities.clear();
            self.probe.entities.push(row);
            let schema = std::slice::from_ref(schema);
            let mut normalized =
                SceneDocument::parse_with(&self.probe.to_ron_with(schema)?, schema)?;
            let Some(value) = normalized
                .entities
                .pop()
                .and_then(|mut row| row.components.remove(&field.component))
                .and_then(|record| record.value().cloned())
            else {
                return Err(CaptureError::StaleSchema);
            };
            values.insert(field.component.clone(), value);
        }
        Ok(values[&field.component].read_path(&field.path).ok())
    }
}

struct CaptureComparison<'a> {
    baseline: &'a PlayBaselineSnapshot,
    source: BTreeMap<EntityUuid, &'a SceneEntity>,
    origins: BTreeMap<EntityUuid, PrefabOrigin>,
    snapshot_values: CompactScene<'a>,
    current_values: CompactScene<'a>,
    unresolved_prefabs: bool,
}

impl<'a> CaptureComparison<'a> {
    fn new(
        baseline: &'a PlayBaselineSnapshot,
        authoring: &'a EditorSession,
    ) -> Result<Self, CaptureError> {
        let source = authoring.document().scene();
        if source.id != baseline.document_id() {
            return Err(CaptureError::DocumentMismatch);
        }
        let expanded = authoring.expanded_scene();
        let origins = match expanded {
            Some(expanded) => prefab_origins(source, authoring.prefab_sources(), expanded)
                .ok_or(CaptureError::ProvenanceMismatch)?,
            None => BTreeMap::new(),
        };
        let schemas = authoring.registry().catalog();
        Ok(Self {
            baseline,
            source: index_entities(source),
            origins,
            snapshot_values: CompactScene::new(
                &baseline.scene,
                baseline.schemas.as_ref().unwrap_or(schemas),
            ),
            current_values: CompactScene::new(authoring.preview_scene(), schemas),
            unresolved_prefabs: expanded.is_none()
                && source.entities.iter().any(|row| row.prefab.is_some()),
        })
    }

    fn values(
        &mut self,
        sample: &LiveFieldSample,
    ) -> Result<(ComponentValue, ComponentValue), CaptureError> {
        let field = &sample.field;
        let entity = field.target.entity;
        if self.baseline.provenance(entity)
            != Some(PlayProvenance {
                session_epoch: sample.stamp.session_epoch,
                target: field.target,
            })
        {
            return Err(CaptureError::ProvenanceMismatch);
        }
        let origin = self.baseline.prefab_origins.get(&entity);
        let mount = origin.map_or(entity, |origin| origin.mount);
        if self.unresolved_prefabs
            && self
                .source
                .get(&mount)
                .is_some_and(|row| row.prefab.is_some())
        {
            return Err(CaptureError::UnresolvedPrefab);
        }
        if self.origins.get(&entity) != origin {
            return Err(CaptureError::ProvenanceMismatch);
        }
        let baseline = self
            .snapshot_values
            .record(field)
            .ok_or(CaptureError::MissingBaselineField)?;
        let current = self
            .current_values
            .record(field)
            .ok_or(CaptureError::MissingAuthoringField)?;
        if baseline.version() != current.version() {
            return Err(CaptureError::StaleSchema);
        }
        let path = override_path(field)?;
        if matches!(
            path.value_shape(self.current_values.schemas),
            Err(PrefabOverrideError::UnknownField | PrefabOverrideError::MissingSchema(_))
        ) {
            return Err(CaptureError::StaleSchema);
        }
        let baseline = self
            .snapshot_values
            .field(field)?
            .ok_or(CaptureError::MissingBaselineField)?;
        let current = self
            .current_values
            .field(field)?
            .ok_or(CaptureError::MissingAuthoringField)?;
        Ok((baseline, current))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct PrefabOrigin {
    mount: EntityUuid,
    chain: Vec<(AssetId, EntityUuid)>,
}

pub(super) fn prefab_origins(
    source: &SceneDocument,
    prefabs: &BTreeMap<AssetId, SceneDocument>,
    expanded: &ExpandedScene,
) -> Option<BTreeMap<EntityUuid, PrefabOrigin>> {
    let mounts: BTreeMap<_, _> = source
        .entities
        .iter()
        .filter_map(|row| Some((row.id, row.prefab.as_ref()?.asset)))
        .collect();
    let mut indices = BTreeMap::<AssetId, (EntityUuid, BTreeMap<EntityUuid, &SceneEntity>)>::new();
    expanded
        .provenance
        .iter()
        .map(|(&entity, origin)| {
            let mut asset = *mounts.get(&origin.instance)?;
            let mut path = origin.child_path.iter();
            let mut chain = Vec::new();
            loop {
                let (root, rows) = match indices.entry(asset) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let document = prefabs.get(&asset)?;
                        let root = document
                            .entities
                            .iter()
                            .find(|row| row.parent.is_none())?
                            .id;
                        entry.insert((
                            root,
                            document.entities.iter().map(|row| (row.id, row)).collect(),
                        ))
                    }
                };
                let id = path.next().copied().unwrap_or(*root);
                let row = rows.get(&id)?;
                chain.push((asset, id));
                if let Some(nested) = &row.prefab {
                    if chain.len() >= nara_scene::authoring::prefab::MAX_PREFAB_DEPTH {
                        return None;
                    }
                    asset = nested.asset;
                } else {
                    return path.next().is_none().then_some((
                        entity,
                        PrefabOrigin {
                            mount: origin.instance,
                            chain,
                        },
                    ));
                }
            }
        })
        .collect()
}

const PREFAB_ORIGIN_ALIAS: &str = "__nara_play_origin_v1:";
const PREFAB_ORIGIN_HINT: &str = "play-prefab-origin";

// The frozen shell passes a flat SceneDocument between flattening and launch. Keep its source
// coordinates in snapshot-only aliases and strip them before writing the child's scene.
pub(super) fn attach_prefab_origins(
    scene: &mut SceneDocument,
    origins: &BTreeMap<EntityUuid, PrefabOrigin>,
) -> Result<(), PlayError> {
    if scene
        .assets
        .keys()
        .any(|alias| alias.starts_with(PREFAB_ORIGIN_ALIAS))
    {
        return Err(PlayError::PrefabProvenance);
    }
    for (entity, origin) in origins {
        let encoded = ron::to_string(&(entity, origin)).map_err(|_| PlayError::PrefabProvenance)?;
        scene.assets.insert(
            format!("{PREFAB_ORIGIN_ALIAS}{encoded}"),
            SceneAsset {
                id: origin.chain.first().ok_or(PlayError::PrefabProvenance)?.0,
                hint: nara_core::vfs::AssetPath::new(PREFAB_ORIGIN_HINT)
                    .map_err(|_| PlayError::PrefabProvenance)?,
            },
        );
    }
    Ok(())
}

fn take_prefab_origins(scene: &mut SceneDocument) -> BTreeMap<EntityUuid, PrefabOrigin> {
    let mut origins = BTreeMap::new();
    scene.assets.retain(|alias, asset| {
        let Some(encoded) = alias.strip_prefix(PREFAB_ORIGIN_ALIAS) else {
            return true;
        };
        if asset.hint.as_str() == PREFAB_ORIGIN_HINT
            && let Ok((entity, origin)) = ron::from_str::<(EntityUuid, PrefabOrigin)>(encoded)
            && origin
                .chain
                .first()
                .is_some_and(|&(source, _)| source == asset.id)
        {
            origins.insert(entity, origin);
            return false;
        }
        true
    });
    origins
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveFieldDiff3Way {
    Unchanged,
    LiveOnlyChanged,
    AuthoringOnlyChanged,
    ConvergedSameValue,
    ConflictBothChanged,
}

impl LiveFieldDiff3Way {
    pub fn compare(
        baseline: &ComponentValue,
        live: &LiveFieldSample,
        authoring: &ComponentValue,
    ) -> Self {
        match (
            &live.value == baseline,
            authoring == baseline,
            &live.value == authoring,
        ) {
            (true, true, _) => Self::Unchanged,
            (false, true, _) => Self::LiveOnlyChanged,
            (true, false, _) => Self::AuthoringOnlyChanged,
            (false, false, true) => Self::ConvergedSameValue,
            (false, false, false) => Self::ConflictBothChanged,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CaptureResolution {
    #[default]
    PreserveAuthoring,
    OverwriteWithLive,
}

#[derive(Debug, Clone, PartialEq, Error)]
#[error("the authoring field differs from the Play baseline and the sampled live value")]
pub struct CaptureConflict {
    pub baseline: ComponentValue,
    pub live: ComponentValue,
    pub authoring: ComponentValue,
    pub stamp: LiveSampleStamp,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("this sample does not belong to the Play baseline")]
    ProvenanceMismatch,
    #[error("the current document is not the document used for Play")]
    DocumentMismatch,
    #[error("the Play snapshot does not have an editable baseline for this field")]
    MissingBaselineField,
    #[error("the current authoring scene does not have the sampled field")]
    MissingAuthoringField,
    #[error("the sampled field uses a different or unavailable Schema")]
    StaleSchema,
    #[error("the sampled prefab mount has not been resolved")]
    UnresolvedPrefab,
    #[error(transparent)]
    FieldValue(#[from] PrefabOverrideError),
    #[error("the live value cannot be represented by the authoring scene: {0}")]
    Unsavable(#[from] SceneDocumentError),
    #[error("the prepared edit does not round-trip to the sampled live value")]
    RoundTripMismatch,
    #[error("live samples require an active Snapshot Play session")]
    LiveSamplesUnavailable,
    #[error(transparent)]
    Schema(#[from] nara_reflect::ComponentCodecError),
    #[error(transparent)]
    Prefab(#[from] PrefabError),
    #[error(transparent)]
    Conflict(Box<CaptureConflict>),
    #[error(transparent)]
    Editor(#[from] EditorError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BatchCapturePolicy {
    #[default]
    FailOnAnyConflict,
    SkipConflicts,
    OverwriteConflicts,
    /// A conflict without a decision blocks the entire batch.
    PerField(BTreeMap<LiveFieldAddress, CaptureResolution>),
}

impl BatchCapturePolicy {
    fn resolve(&self, field: &LiveFieldAddress) -> Option<CaptureResolution> {
        match self {
            Self::FailOnAnyConflict => None,
            Self::SkipConflicts => Some(CaptureResolution::PreserveAuthoring),
            Self::OverwriteConflicts => Some(CaptureResolution::OverwriteWithLive),
            Self::PerField(decisions) => decisions.get(field).copied(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchCaptureConflict {
    pub field: LiveFieldAddress,
    pub values: CaptureConflict,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct BatchCaptureReport {
    pub captured_count: usize,
    pub skipped_conflicts: Vec<BatchCaptureConflict>,
    pub converged: Vec<LiveFieldAddress>,
    /// Samples that no longer correspond to an authoring field during post-Play review.
    pub detached: Vec<DetachedLiveField>,
}

#[derive(Debug, Error)]
#[error("live batch paths overlap: {ancestor:?}, {descendant:?}")]
pub struct OverlappingLiveFields {
    pub ancestor: LiveFieldAddress,
    pub descendant: LiveFieldAddress,
}

#[derive(Debug, Error)]
pub enum BatchCaptureError {
    #[error("duplicate live field at batch index {index}: {field:?}")]
    DuplicateField {
        index: usize,
        field: LiveFieldAddress,
    },
    #[error("invalid live field at batch index {index}: {source}")]
    InvalidSample {
        index: usize,
        field: LiveFieldAddress,
        #[source]
        source: Box<CaptureError>,
    },
    #[error("the batch has unresolved live field conflicts")]
    Conflicts(Vec<BatchCaptureConflict>),
    #[error(transparent)]
    OverlappingFields(Box<OverlappingLiveFields>),
    #[error("no retained sample for selection index {index}: {field:?}")]
    MissingSample {
        index: usize,
        field: LiveFieldAddress,
    },
    #[error(transparent)]
    Capture(#[from] CaptureError),
    #[error(transparent)]
    Editor(#[from] EditorError),
}

impl BatchCaptureError {
    fn invalid(index: usize, field: &LiveFieldAddress, error: CaptureError) -> Self {
        Self::InvalidSample {
            index,
            field: field.clone(),
            source: Box::new(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedLiveReason {
    StaleSchema,
    UnresolvedPrefab,
    ProvenanceMismatch,
    MissingBaselineField,
    MissingAuthoringField,
}

impl DetachedLiveReason {
    fn from_error(error: &CaptureError) -> Option<Self> {
        match error {
            CaptureError::StaleSchema => Some(Self::StaleSchema),
            CaptureError::UnresolvedPrefab => Some(Self::UnresolvedPrefab),
            CaptureError::ProvenanceMismatch => Some(Self::ProvenanceMismatch),
            CaptureError::MissingBaselineField => Some(Self::MissingBaselineField),
            CaptureError::MissingAuthoringField => Some(Self::MissingAuthoringField),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedLiveField {
    pub field: LiveFieldAddress,
    pub reason: DetachedLiveReason,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingLiveChange {
    Changed {
        sample: LiveFieldSample,
        diff: LiveFieldDiff3Way,
        baseline: ComponentValue,
        authoring: ComponentValue,
    },
    Detached(DetachedLiveField),
}

/// The latest observed sample for each of at most this many distinct fields.
pub const LIVE_SAMPLE_CACHE_CAPACITY: usize = 4096;

#[derive(Debug, Default)]
pub(super) struct LiveSampleCache {
    samples: VecDeque<LiveFieldSample>,
    invalidations: VecDeque<(LiveFieldAddress, LiveSampleStamp)>,
}

impl LiveSampleCache {
    fn record(&mut self, sample: LiveFieldSample) {
        if self
            .invalidations
            .iter()
            .any(|(field, stamp)| *stamp > sample.stamp && fields_intersect(field, &sample.field))
        {
            return;
        }
        if let Some(index) = self
            .samples
            .iter()
            .position(|seen| seen.field == sample.field)
        {
            if self.samples[index].stamp > sample.stamp {
                return;
            }
            self.samples.remove(index);
        } else if self.samples.len() == LIVE_SAMPLE_CACHE_CAPACITY {
            self.samples.pop_front();
        }
        // At the same runtime stamp, the last observation wins.
        self.samples.push_back(sample);
    }

    fn invalidate(&mut self, field: &LiveFieldAddress, stamp: LiveSampleStamp) {
        self.samples
            .retain(|seen| seen.stamp > stamp || !fields_intersect(&seen.field, field));
        if let Some(index) = self
            .invalidations
            .iter()
            .position(|(seen, _)| seen == field)
        {
            if self.invalidations[index].1 > stamp {
                return;
            }
            self.invalidations.remove(index);
        } else if self.invalidations.len() == LIVE_SAMPLE_CACHE_CAPACITY {
            self.invalidations.pop_front();
        }
        self.invalidations.push_back((field.clone(), stamp));
    }
}

fn fields_intersect(left: &LiveFieldAddress, right: &LiveFieldAddress) -> bool {
    left.target == right.target
        && left.component == right.component
        && (left.path.segments().starts_with(right.path.segments())
            || right.path.segments().starts_with(left.path.segments()))
}

/// Retains the launch baseline and last observed runtime values after Snapshot Play ends.
#[derive(Debug)]
pub struct PostPlayReview {
    pub baseline: PlayBaselineSnapshot,
    pub exit_status: Option<ExitStatus>,
    pub ended_unexpectedly: bool,
    samples: LiveSampleCache,
}

impl PostPlayReview {
    /// Constructs a review from data already collected by a caller.
    pub fn new(
        baseline: PlayBaselineSnapshot,
        exit_status: Option<ExitStatus>,
        ended_unexpectedly: bool,
        samples: impl IntoIterator<Item = LiveFieldSample>,
    ) -> Result<Self, CaptureError> {
        let mut review = Self {
            baseline,
            exit_status,
            ended_unexpectedly,
            samples: LiveSampleCache::default(),
        };
        for sample in samples {
            review.baseline.check_sample_epoch(&sample)?;
            review.samples.record(sample);
        }
        Ok(review)
    }

    pub(super) fn from_snapshot(
        snapshot: Snapshot,
        exit_status: ExitStatus,
        ended_unexpectedly: bool,
    ) -> Self {
        Self {
            baseline: snapshot.baseline,
            exit_status: Some(exit_status),
            ended_unexpectedly,
            samples: snapshot.samples,
        }
    }

    /// Samples in observation order. Older stamps are ignored and equal stamps use last arrival.
    /// At capacity, the least recently updated field is evicted.
    pub fn latest_samples(&self) -> impl ExactSizeIterator<Item = &LiveFieldSample> {
        self.samples.samples.iter()
    }

    /// Recomputes pending changes against current authoring, including detached sample diagnostics.
    pub fn pending_changes(
        &self,
        authoring: &EditorSession,
    ) -> Result<Vec<PendingLiveChange>, CaptureError> {
        let mut comparison = CaptureComparison::new(&self.baseline, authoring)?;
        let mut pending = Vec::new();
        for sample in self.latest_samples() {
            match comparison.values(sample) {
                Ok((baseline, authoring)) => {
                    let diff = LiveFieldDiff3Way::compare(&baseline, sample, &authoring);
                    if matches!(
                        diff,
                        LiveFieldDiff3Way::LiveOnlyChanged | LiveFieldDiff3Way::ConflictBothChanged
                    ) {
                        pending.push(PendingLiveChange::Changed {
                            sample: sample.clone(),
                            diff,
                            baseline,
                            authoring,
                        });
                    }
                }
                Err(error) => {
                    let reason = DetachedLiveReason::from_error(&error).ok_or(error)?;
                    pending.push(PendingLiveChange::Detached(DetachedLiveField {
                        field: sample.field.clone(),
                        reason,
                    }));
                }
            }
        }
        Ok(pending)
    }

    pub fn keep_all(
        &self,
        authoring: &mut EditorSession,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        self.baseline
            .capture_matching(authoring, self.latest_samples(), policy, true)
    }

    pub fn keep_entity(
        &self,
        authoring: &mut EditorSession,
        entity: EntityUuid,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let samples = self
            .latest_samples()
            .filter(|sample| sample.field.target.entity == entity);
        self.baseline
            .capture_matching(authoring, samples, policy, true)
    }

    pub fn keep_component(
        &self,
        authoring: &mut EditorSession,
        entity: EntityUuid,
        component: &ComponentTypeId,
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let samples = self.latest_samples().filter(|sample| {
            sample.field.target.entity == entity && &sample.field.component == component
        });
        self.baseline
            .capture_matching(authoring, samples, policy, true)
    }

    pub fn keep_fields(
        &self,
        authoring: &mut EditorSession,
        fields: &[LiveFieldAddress],
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        validate_batch_addresses(fields)?;
        let retained: BTreeMap<_, _> = self
            .latest_samples()
            .map(|sample| (&sample.field, sample))
            .collect();
        let samples = fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                retained
                    .get(field)
                    .copied()
                    .ok_or_else(|| BatchCaptureError::MissingSample {
                        index,
                        field: field.clone(),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.baseline
            .capture_matching(authoring, samples, policy, true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LiveScene {
    pub instance: LiveSceneInstanceId,
    pub asset: AssetId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LiveBridgeLimits {
    pub max_batch_ops: u32,
    pub max_page_size: u32,
    pub max_bulk_transforms: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LiveCapabilities {
    pub protocol_version: u32,
    pub stamp: LiveSampleStamp,
    pub scene_revision: u64,
    pub main_scene: Option<LiveScene>,
    pub components: Vec<RuntimeComponentCapability>,
    pub startup_document: Option<DocumentId>,
    pub registered_actions: Vec<ActionDescriptor>,
    pub callable_actions: Vec<ActionDescriptor>,
    pub limits: LiveBridgeLimits,
    pub supported_fence_checks: Vec<FenceCheck>,
    pub idempotency_window_capacity: u32,
    pub max_reliable_callers: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OperationKey {
    pub session_epoch: u64,
    pub caller_id: u64,
    pub op_id: u64,
    pub request_digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceCheck {
    SessionEpoch,
    ControlGen,
    FixedTick,
    SamplePhase,
    ExpectedValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWriteError {
    FenceMismatch(FenceCheck),
    ExpectedValueMismatch,
    UnsupportedOperation,
    InvalidPrecondition,
    StaleRevision,
    MissingSceneManager,
    EntityNotLive,
    Unauthorized,
    UnknownComponent,
    MissingComponent,
    ComponentAlreadyPresent,
    UnknownField,
    ReadOnlyField,
    Codec,
    Validation,
    TooManyTransformTargets,
    RuntimeRejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBridgeRejection {
    SessionClosed,
    SessionMismatch,
    DigestMismatch,
    NotFoundOrExpired,
    ReceiptBudgetExhausted,
    InvalidPayload,
    InvalidBatchLength,
    ReadFailed(LiveWriteError),
    InvalidRequest,
    ResponseUnavailable,
    BridgeUnavailable,
    EndpointError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct FailedWrite {
    pub index: u32,
    pub error: LiveWriteError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ReliableWriteReceipt {
    pub key: OperationKey,
    pub stamp: LiveSampleStamp,
    pub committed_prefix: u32,
    pub failed_op: Option<FailedWrite>,
    pub unattempted_suffix: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Recorded { receipt: ReliableWriteReceipt },
    DigestMismatch,
    SessionMismatch,
    NotFoundOrExpired,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWriteOp {
    WriteField {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        value: ComponentValue,
    },
    InsertComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        value: ComponentValue,
    },
    RemoveComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
    },
    WriteTransforms2d {
        targets: Vec<LiveEntityAddress>,
        values: Vec<f32>,
    },
    WriteTransforms3d {
        targets: Vec<LiveEntityAddress>,
        values: Vec<f32>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct FencedWrite {
    pub operation: LiveWriteOp,
    pub expected_value: Option<ComponentValue>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReliableWritePayload {
    pub fence: LiveFence,
    pub expected_revision: Option<u64>,
    pub operations: Vec<FencedWrite>,
}

#[derive(Debug, Clone)]
pub struct ReliableWriteBatch {
    key: OperationKey,
    encoded: Vec<u8>,
    op_count: u32,
    effects: std::sync::Arc<[writes::WriteEffect]>,
}

#[derive(Default)]
struct RequestBuffer(Vec<u8>);

impl io::Write for RequestBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_REQUEST_BYTES - self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl RequestBuffer {
    fn write_json(&mut self, value: &impl Serialize) -> Result<(), LiveRequestError> {
        encode_json_to_writer(self, value).map_err(|_| LiveRequestError::InvalidRequest)
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), LiveRequestError> {
        io::Write::write_all(self, bytes).map_err(|_| LiveRequestError::InvalidRequest)
    }
}

impl ReliableWriteBatch {
    /// Caller IDs are scoped to a Play session and op IDs must increase per caller.
    pub fn new(
        session_epoch: u64,
        caller_id: u64,
        op_id: u64,
        payload: ReliableWritePayload,
    ) -> Result<Self, LiveRequestError> {
        let op_count = u32::try_from(payload.operations.len())
            .map_err(|_| LiveRequestError::InvalidRequest)?;
        if op_count == 0 || op_count > 4096 || op_id == 0 {
            return Err(LiveRequestError::InvalidRequest);
        }
        let mut encoded = RequestBuffer::default();
        encoded.append(br#"{"reliable_write":{"payload":"#)?;
        let start = encoded.0.len();
        encoded.write_json(&payload)?;
        let key = OperationKey {
            session_epoch,
            caller_id,
            op_id,
            request_digest: document_digest(&encoded.0[start..]),
        };
        encoded.append(br#","key":"#)?;
        encoded.write_json(&key)?;
        encoded.append(b"}}")?;
        Ok(Self {
            key,
            encoded: encoded.0,
            op_count,
            effects: payload
                .operations
                .iter()
                .map(|write| writes::WriteEffect::from(&write.operation))
                .collect(),
        })
    }

    pub fn key(&self) -> OperationKey {
        self.key
    }

    pub fn operation_count(&self) -> u32 {
        self.op_count
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Request<'a> {
    DescribeCapabilities,
    ReadField {
        session_epoch: u64,
        target: LiveEntityAddress,
        component: &'a ComponentTypeId,
        path: &'a ComponentFieldPath,
    },
    LookupOperationStatus(OperationKey),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Response {
    Capabilities(LiveCapabilities),
    Field {
        stamp: LiveSampleStamp,
        value: ComponentValue,
    },
    Receipt(ReliableWriteReceipt),
    OperationStatus(OperationStatus),
    Error(LiveBridgeRejection),
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveReply {
    Capabilities(LiveCapabilities),
    Field(LiveFieldSample),
    Receipt(ReliableWriteReceipt),
    OperationStatus(OperationStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRequestTicket {
    session: u64,
    sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownOutcomeReason {
    Timeout,
    InvalidReply,
    Disconnected,
    SessionExited,
}

#[derive(Debug, Error)]
pub enum LiveRequestError {
    #[error("Live Bridge needs a ready Snapshot Play session")]
    Unavailable,
    #[error("discover the Snapshot Play baseline before reading or writing live fields")]
    BaselineUnbound,
    #[error("the requested live epoch does not match the bound Snapshot Play baseline")]
    BaselineEpochMismatch,
    #[error(
        "too many unresolved reliable writes; look up their receipts before sending another batch"
    )]
    UnresolvedWriteLimit,
    #[error("a Live Bridge request is already pending or has not been collected")]
    Busy,
    #[error("invalid Live Bridge request")]
    InvalidRequest,
    #[error("the game did not acknowledge the Live Bridge request")]
    TimedOut,
    #[error("the game disconnected before answering the Live Bridge request")]
    Disconnected,
    #[error("the Play session exited before answering the Live Bridge request")]
    SessionExited,
    #[error("the Live Bridge response does not match the request")]
    InvalidResponse,
    #[error("the game rejected the Live Bridge request: {0:?}")]
    Rejected(LiveBridgeRejection),
    #[error("the outcome of reliable write {key:?} is unknown ({reason:?})")]
    UnknownOutcome {
        key: OperationKey,
        request_op_count: u32,
        reason: UnknownOutcomeReason,
    },
    #[error(transparent)]
    Play(#[from] PlayError),
}

enum ReplyKind {
    Capabilities,
    Field {
        session_epoch: u64,
        field: LiveFieldAddress,
    },
    Write(OperationKey, u32),
    Lookup(OperationKey, u32),
}

pub(super) struct PendingLiveReply {
    ticket: LiveRequestTicket,
    deadline: Instant,
    kind: ReplyKind,
    result: Option<Result<LiveReply, LiveRequestError>>,
}

impl PendingLiveReply {
    pub(super) fn is_pending(&self) -> bool {
        self.result.is_none()
    }

    pub(super) fn receive(&mut self, frame: &DevChannelFrame, snapshot: Option<&mut Snapshot>) {
        if frame.topic != TOPIC_BRIDGE
            || frame.kind != DevFrameKind::Ack
            || frame.sequence != self.ticket.sequence
            || self.result.is_some()
        {
            return;
        }
        let expired = Instant::now() >= self.deadline;
        let result = if frame.encoding != DevFrameEncoding::Json {
            Err(self.uncertain(UnknownOutcomeReason::InvalidReply))
        } else {
            self.decode(&frame.payload)
        };
        if let Some(snapshot) = snapshot {
            snapshot.observe_live_reply(&self.kind, &result);
        }
        // A matched frame can inform review even after the caller's ticket deadline.
        self.result = Some(if expired {
            Err(self.uncertain(UnknownOutcomeReason::Timeout))
        } else {
            result
        });
    }

    pub(super) fn close(&mut self, reason: UnknownOutcomeReason) {
        if self.result.is_none() {
            self.result = Some(Err(self.uncertain(reason)));
        }
    }

    fn uncertain(&self, reason: UnknownOutcomeReason) -> LiveRequestError {
        match self.kind {
            ReplyKind::Write(key, request_op_count) => LiveRequestError::UnknownOutcome {
                key,
                request_op_count,
                reason,
            },
            _ => match reason {
                UnknownOutcomeReason::Timeout => LiveRequestError::TimedOut,
                UnknownOutcomeReason::InvalidReply => LiveRequestError::InvalidResponse,
                UnknownOutcomeReason::Disconnected => LiveRequestError::Disconnected,
                UnknownOutcomeReason::SessionExited => LiveRequestError::SessionExited,
            },
        }
    }

    fn decode(&self, bytes: &[u8]) -> Result<LiveReply, LiveRequestError> {
        match (&self.kind, decode_json(bytes)) {
            (ReplyKind::Capabilities, Ok(Response::Capabilities(capabilities)))
                if capabilities.protocol_version == PROTOCOL_VERSION =>
            {
                Ok(LiveReply::Capabilities(capabilities))
            }
            (
                ReplyKind::Field {
                    session_epoch,
                    field,
                },
                Ok(Response::Field { stamp, value }),
            ) if *session_epoch == stamp.session_epoch => Ok(LiveReply::Field(LiveFieldSample {
                stamp,
                field: field.clone(),
                value,
            })),
            (ReplyKind::Write(key, count), Ok(Response::Receipt(receipt)))
                if valid_receipt(receipt, *key, *count) =>
            {
                Ok(LiveReply::Receipt(receipt))
            }
            (ReplyKind::Lookup(key, count), Ok(Response::OperationStatus(status))) if !matches!(status, OperationStatus::Recorded { receipt } if !valid_receipt(receipt, *key, *count)) => {
                Ok(LiveReply::OperationStatus(status))
            }
            (
                ReplyKind::Write(..),
                Ok(Response::Error(
                    LiveBridgeRejection::ResponseUnavailable | LiveBridgeRejection::EndpointError,
                )),
            ) => Err(self.uncertain(UnknownOutcomeReason::InvalidReply)),
            (_, Ok(Response::Error(error))) => Err(LiveRequestError::Rejected(error)),
            _ => Err(self.uncertain(UnknownOutcomeReason::InvalidReply)),
        }
    }
}

fn valid_receipt(receipt: ReliableWriteReceipt, key: OperationKey, count: u32) -> bool {
    let prefix = receipt.committed_prefix;
    let suffix = receipt.unattempted_suffix;
    receipt.key == key
        && receipt.stamp.session_epoch == key.session_epoch
        && match receipt.failed_op {
            Some(failed) => {
                failed.index == prefix
                    && prefix
                        .checked_add(1)
                        .and_then(|total| total.checked_add(suffix))
                        == Some(count)
            }
            None => prefix == count && suffix == 0,
        }
}

impl Snapshot {
    pub(super) fn record_sample(&mut self, sample: &LiveFieldSample) -> Result<(), CaptureError> {
        self.baseline.check_sample_epoch(sample)?;
        self.samples.record(sample.clone());
        Ok(())
    }

    fn observe_live_reply(
        &mut self,
        kind: &ReplyKind,
        result: &Result<LiveReply, LiveRequestError>,
    ) {
        match (kind, result) {
            (_, Ok(LiveReply::Capabilities(capabilities))) => {
                self.baseline.bind_main_scene(capabilities)
            }
            (_, Ok(LiveReply::Field(sample))) => self.samples.record(sample.clone()),
            (
                _,
                Ok(
                    LiveReply::Receipt(receipt)
                    | LiveReply::OperationStatus(OperationStatus::Recorded { receipt }),
                ),
            ) => {
                self.writes.reconcile(*receipt, &mut self.samples);
            }
            (ReplyKind::Write(key, _), Err(LiveRequestError::Rejected(_)))
            | (ReplyKind::Lookup(key, _), Ok(LiveReply::OperationStatus(_))) => {
                self.writes.discard(*key)
            }
            _ => {}
        }
    }
}

impl PlayModeSession {
    pub fn play_baseline(&self) -> Option<&PlayBaselineSnapshot> {
        self.snapshot
            .as_ref()
            .map(|snapshot| &snapshot.baseline)
            .or_else(|| {
                self.post_play_review
                    .as_ref()
                    .map(|review| &review.baseline)
            })
    }

    /// Records an observed field from the bound session for later review.
    pub fn record_live_sample(&mut self, sample: &LiveFieldSample) -> Result<(), CaptureError> {
        self.snapshot
            .as_mut()
            .ok_or(CaptureError::LiveSamplesUnavailable)?
            .record_sample(sample)
    }

    /// Records a group of fields after checking every sample belongs to the bound session.
    pub fn record_live_samples(&mut self, samples: &[LiveFieldSample]) -> Result<(), CaptureError> {
        let snapshot = self
            .snapshot
            .as_mut()
            .ok_or(CaptureError::LiveSamplesUnavailable)?;
        for sample in samples {
            snapshot.baseline.check_sample_epoch(sample)?;
        }
        for sample in samples {
            snapshot.samples.record(sample.clone());
        }
        Ok(())
    }

    pub fn describe_live_capabilities(
        &mut self,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.request_live(
            Request::DescribeCapabilities,
            ReplyKind::Capabilities,
            timeout,
        )
    }

    pub fn read_live_field(
        &mut self,
        session_epoch: u64,
        field: LiveFieldAddress,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.require_live_epoch(session_epoch)?;
        let request = Request::ReadField {
            session_epoch,
            target: field.target,
            component: &field.component,
            path: &field.path,
        };
        self.request_live(
            request,
            ReplyKind::Field {
                session_epoch,
                field: field.clone(),
            },
            timeout,
        )
    }

    pub fn write_live_reliably(
        &mut self,
        batch: &ReliableWriteBatch,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.require_live_epoch(batch.key.session_epoch)?;
        if let Some(snapshot) = self.snapshot.as_ref() {
            snapshot.writes.check_capacity(batch.key)?;
        }
        let ticket = self.send_live(
            batch.encoded.clone(),
            ReplyKind::Write(batch.key, batch.op_count),
            timeout,
        )?;
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.writes.remember(batch);
        }
        Ok(ticket)
    }

    fn require_live_epoch(&self, session_epoch: u64) -> Result<(), LiveRequestError> {
        let snapshot = self
            .snapshot
            .as_ref()
            .ok_or(LiveRequestError::Unavailable)?;
        let (epoch, _) = snapshot
            .baseline
            .instance
            .ok_or(LiveRequestError::BaselineUnbound)?;
        if epoch != session_epoch {
            return Err(LiveRequestError::BaselineEpochMismatch);
        }
        Ok(())
    }

    /// Use the original operation count from the submitted batch or its `UnknownOutcome`.
    pub fn lookup_live_operation_status(
        &mut self,
        key: OperationKey,
        request_op_count: u32,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        if !(1..=4096).contains(&request_op_count) {
            return Err(LiveRequestError::InvalidRequest);
        }
        self.request_live(
            Request::LookupOperationStatus(key),
            ReplyKind::Lookup(key, request_op_count),
            timeout,
        )
    }

    /// Collects a result after `poll` or `poll_channel_frames`. Field replies are recorded on
    /// arrival so they remain available for review even if the game has already exited.
    pub fn take_live_reply(
        &mut self,
        ticket: LiveRequestTicket,
    ) -> Option<Result<LiveReply, LiveRequestError>> {
        let pending = self
            .live_reply
            .as_mut()
            .filter(|pending| pending.ticket == ticket)?;
        let result = pending.result.take().or_else(|| {
            (Instant::now() >= pending.deadline)
                .then(|| Err(pending.uncertain(UnknownOutcomeReason::Timeout)))
        })?;
        self.live_reply = None;
        Some(result)
    }

    fn request_live(
        &mut self,
        request: Request<'_>,
        kind: ReplyKind,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        let mut encoded = RequestBuffer::default();
        encoded.write_json(&request)?;
        self.send_live(encoded.0, kind, timeout)
    }

    fn send_live(
        &mut self,
        payload: Vec<u8>,
        kind: ReplyKind,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        if self.live_reply.is_some() {
            return Err(LiveRequestError::Busy);
        }
        if !self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| matches!(snapshot.reply, SnapshotReply::Idle))
            || !matches!(self.state, PlayState::Running | PlayState::Paused)
        {
            return Err(LiveRequestError::Unavailable);
        }
        if payload.len() > MAX_REQUEST_BYTES || timeout.is_zero() {
            return Err(LiveRequestError::InvalidRequest);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(LiveRequestError::InvalidRequest)?;
        let sequence = self.send_channel_frame(DevChannelFrame::request(
            TOPIC_BRIDGE,
            DevFrameEncoding::Json,
            payload,
        ))?;
        let ticket = LiveRequestTicket {
            session: self.local_id,
            sequence,
        };
        self.live_reply = Some(PendingLiveReply {
            ticket,
            deadline,
            kind,
            result: None,
        });
        Ok(ticket)
    }
}

#[cfg(test)]
mod tests;
