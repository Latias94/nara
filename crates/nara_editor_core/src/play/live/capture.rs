use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use nara_core::{DocumentId, EntityUuid};
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathError, ComponentSchema, ComponentTypeId, ComponentValue,
};
use nara_scene::authoring::{
    SceneComponent, SceneDocument,
    prefab::{decode_override_value, encode_override_value, expand_prefabs_for_editor},
};

use super::{
    BatchCaptureConflict, BatchCaptureError, BatchCapturePolicy, BatchCaptureReport,
    CaptureComparison, CaptureConflict, CaptureError, CaptureResolution, CompactScene,
    DetachedLiveField, DetachedLiveReason, LiveFieldAddress, LiveFieldDiff3Way, LiveFieldSample,
    OverlappingLiveFields, PlayBaselineSnapshot, baseline::override_path,
};
use crate::{
    DocumentWorkspaceEdit, EditorCommand, EditorError, EditorSession, check_editable_field,
    contains_compact_assets,
};

impl PlayBaselineSnapshot {
    /// Captures the sampled value exactly once through the ordinary authoring history.
    pub fn capture_live_value(
        &self,
        authoring: &mut EditorSession,
        sample: &LiveFieldSample,
        resolution: CaptureResolution,
    ) -> Result<bool, CaptureError> {
        let (baseline, current) = self.compared_values(authoring, sample)?;
        if sample.matches_authored(&current) {
            return Ok(false);
        }
        if !sample.equivalent(&current, &baseline)
            && resolution != CaptureResolution::OverwriteWithLive
        {
            return Err(CaptureError::Conflict(Box::new(CaptureConflict {
                baseline,
                live: sample.value.clone(),
                authoring: current,
                stamp: sample.stamp,
            })));
        }
        let sample = sample.for_capture(&current);
        let command = capture_command(authoring, &sample)?;
        let mut staged = authoring.snapshot_for_background()?;
        if !staged.apply(command.clone())? {
            return Ok(false);
        }
        let saved = compact_capture_scene(&staged)?;
        let normalized = CompactScene::new(&saved, staged.registry().catalog())
            .field(&sample.field)?
            .ok_or(CaptureError::MissingAuthoringField)?;
        if normalized != sample.value {
            return Err(CaptureError::RoundTripMismatch);
        }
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
    pub fn capture_live_batch_in_workspace<'a>(
        &self,
        workspace: impl Into<DocumentWorkspaceEdit<'a>>,
        document: DocumentId,
        samples: &[LiveFieldSample],
        policy: BatchCapturePolicy,
    ) -> Result<BatchCaptureReport, BatchCaptureError> {
        let mut workspace = workspace.into();
        let (command, report) =
            self.prepare_capture(workspace.session(document)?, samples, policy, false)?;
        if let Some(command) = command {
            workspace.apply(document, command)?;
        }
        Ok(report)
    }

    pub(super) fn capture_matching<'a>(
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
                LiveFieldDiff3Way::LiveOnlyChanged => {
                    accepted.push((index, sample.for_capture(&current)))
                }
                LiveFieldDiff3Way::ConflictBothChanged => {
                    let resolution = policy.resolve(field);
                    if resolution == Some(CaptureResolution::OverwriteWithLive) {
                        accepted.push((index, sample.for_capture(&current)));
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

impl BatchCaptureError {
    fn invalid(index: usize, field: &LiveFieldAddress, error: CaptureError) -> Self {
        Self::InvalidSample {
            index,
            field: field.clone(),
            source: Box::new(error),
        }
    }
}

pub(super) fn validate_batch_addresses<'a>(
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
        .is_some_and(|shape| !contains_compact_assets(&shape, &sample.value))
    {
        return Err(EditorError::NonCompactAssetReference(field.path.clone()).into());
    }
    let encoded = encode_override_value(&path, &sample.value, schemas, assets)?;
    if decode_override_value(&path, &encoded, schemas, assets)? != sample.value {
        return Err(CaptureError::RoundTripMismatch);
    }
    Ok(())
}

fn stage_capture(
    authoring: &EditorSession,
    comparison: &CaptureComparison<'_>,
    accepted: &[(usize, Cow<'_, LiveFieldSample>)],
    skip_detached: bool,
) -> Result<Option<EditorCommand>, BatchCaptureError> {
    if accepted.is_empty() {
        return Ok(None);
    }
    let mut local = BTreeMap::new();
    let mut commands = Vec::new();
    for &(index, ref sample) in accepted {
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
    for &(index, ref sample) in accepted {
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
    let schemas = authoring.registry().draft_catalog();
    let ron = authoring
        .document()
        .scene()
        .to_ron_authoring_draft_with(schemas.components())?;
    let saved = SceneDocument::parse_authoring_draft_with(&ron, schemas.components())?;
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
