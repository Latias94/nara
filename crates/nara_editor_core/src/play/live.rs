use std::collections::BTreeMap;

use nara_core::{
    DocumentId, EntityUuid,
    dev_channel::{DevFrameEncoding, DevFrameKind, TOPIC_BRIDGE},
};
use nara_reflect::{
    ActionDescriptor, ComponentCapability, ComponentFieldPath, ComponentFieldPathError,
    ComponentTypeId, ComponentValue, RuntimeComponentCapability,
    runtime_wire::{decode_json, encode_json_to_writer},
};
use nara_scene::authoring::{
    SceneAsset, SceneComponent, SceneEntity, document_digest, prefab::ExpandedScene,
};
use serde::{Deserialize, Serialize};

use super::*;
use crate::{EditorCommand, EditorError, EditorSession};

const PROTOCOL_VERSION: u32 = 1;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplePhase {
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LiveSceneInstanceId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LiveEntityAddress {
    pub instance: LiveSceneInstanceId,
    pub entity: EntityUuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub fn for_instance(scene: SceneDocument, epoch: u64, instance: LiveSceneInstanceId) -> Self {
        let mut baseline = Self::from_scene(scene);
        baseline.instance = Some((epoch, instance));
        baseline
    }

    pub fn document_id(&self) -> DocumentId {
        self.scene.id
    }

    pub fn mounted_asset(&self) -> Option<AssetId> {
        self.mounted_asset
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
        let field = &sample.field;
        let provenance = self.provenance(field.target.entity);
        if provenance
            != Some(PlayProvenance {
                session_epoch: sample.stamp.session_epoch,
                target: field.target,
            })
        {
            return Err(CaptureError::ProvenanceMismatch);
        }
        if authoring.document().scene().id != self.document_id() {
            return Err(CaptureError::DocumentMismatch);
        }
        let entity = field.target.entity;
        let schemas = self
            .schemas
            .as_ref()
            .unwrap_or_else(|| authoring.registry().catalog());
        let source = authoring.document().scene();
        let prefabs = authoring.prefab_sources();
        if !self.prefab_origins.is_empty() || source.entities.iter().any(|row| row.prefab.is_some())
        {
            let expanded =
                expand_prefabs_for_editor(source, authoring.registry().catalog(), |asset| {
                    prefabs.get(&asset).cloned().ok_or("missing prefab source")
                })?;
            let current_origins = prefab_origins(source, prefabs, &expanded)
                .ok_or(CaptureError::ProvenanceMismatch)?;
            if current_origins.get(&entity) != self.prefab_origins.get(&entity) {
                return Err(CaptureError::ProvenanceMismatch);
            }
        }
        let baseline = compact_field(&self.scene, schemas, field)?
            .ok_or(CaptureError::MissingBaselineField)?;
        let current = compact_field(authoring.preview_scene(), schemas, field)?
            .ok_or(CaptureError::MissingAuthoringField)?;
        Ok((baseline, current))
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
        compact_field(staged.preview_scene(), schemas, &sample.field)?
            .ok_or(CaptureError::MissingAuthoringField)?;
        Ok(authoring.apply(command)?)
    }
}

fn capture_command(
    authoring: &EditorSession,
    sample: &LiveFieldSample,
) -> Result<EditorCommand, CaptureError> {
    let field = &sample.field;
    let entity = field.target.entity;
    let set_field = || EditorCommand::SetField {
        entities: vec![entity],
        component: field.component.clone(),
        path: field.path.clone(),
        value: sample.value.clone(),
    };
    let Some((_, parents)) = field.path.segments().split_last() else {
        return Ok(set_field());
    };
    let Some(record) = authoring
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == entity)
        .and_then(|row| row.components.get(&field.component))
    else {
        return Ok(set_field());
    };
    let Some(original) = record.value() else {
        return Ok(set_field());
    };
    let parent_path = ComponentFieldPath::new(parents.iter().cloned());
    if !matches!(
        original.get_path(&parent_path),
        Err(ComponentFieldPathError::MissingField { .. })
    ) {
        return Ok(set_field());
    }
    let schema = authoring
        .registry()
        .schema(&field.component)
        .filter(|schema| schema.version() == record.version())
        .ok_or_else(|| EditorError::ReadOnlyComponent(field.component.clone()))?;
    let editable = schema
        .fields()
        .iter()
        .filter(|declared| {
            field
                .path
                .segments()
                .starts_with(declared.path().segments())
        })
        .max_by_key(|declared| declared.path().segments().len())
        .is_some_and(|declared| declared.has_capability(ComponentCapability::Edit));
    if !editable {
        return Err(EditorError::ReadOnlyField(field.path.clone()).into());
    }
    let mut replacement = original.clone();
    let defaults = schema.with_defaults(original.clone())?;
    for length in 1..=parents.len() {
        let prefix = ComponentFieldPath::new(parents[..length].iter().cloned());
        if matches!(
            replacement.get_path(&prefix),
            Err(ComponentFieldPathError::MissingField { .. })
        ) {
            let default = defaults.read_path(&prefix).map_err(EditorError::from)?;
            replacement
                .set_path(&prefix, default)
                .map_err(EditorError::from)?;
            break;
        }
    }
    replacement
        .set_path(&field.path, sample.value.clone())
        .map_err(EditorError::from)?;
    Ok(EditorCommand::SetComponent {
        entities: vec![entity],
        component: field.component.clone(),
        value: SceneComponent::known(record.version(), replacement),
    })
}

fn compact_field(
    scene: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    field: &LiveFieldAddress,
) -> Result<Option<ComponentValue>, CaptureError> {
    let Some(record) = scene
        .entities
        .iter()
        .find(|row| row.id == field.target.entity)
        .and_then(|row| row.components.get(&field.component))
    else {
        return Ok(None);
    };
    let mut probe = SceneDocument::new(scene.id);
    probe.assets.clone_from(&scene.assets);
    let mut row = SceneEntity::new(field.target.entity, "Field sample");
    let mut record = record.clone();
    if let Some(value) = record.value()
        && let Some(schema) = schemas
            .components()
            .iter()
            .find(|schema| schema.id() == &field.component && schema.version() == record.version())
    {
        record = SceneComponent::known(record.version(), schema.with_defaults(value.clone())?);
    }
    row.components.insert(field.component.clone(), record);
    probe.entities.push(row);
    let schemas = schemas.components();
    let normalized = SceneDocument::parse_with(&probe.to_ron_with(schemas)?, schemas)?;
    Ok(normalized
        .entities
        .first()
        .and_then(|row| row.components.get(&field.component))
        .and_then(SceneComponent::value)
        .and_then(|value| value.read_path(&field.path).ok()))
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
    #[error("the live value cannot be represented by the authoring scene: {0}")]
    Unsavable(#[from] SceneDocumentError),
    #[error(transparent)]
    Schema(#[from] nara_reflect::ComponentCodecError),
    #[error(transparent)]
    Prefab(#[from] PrefabError),
    #[error(transparent)]
    Conflict(Box<CaptureConflict>),
    #[error(transparent)]
    Editor(#[from] EditorError),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    pub(super) fn receive(&mut self, frame: &DevChannelFrame) {
        if frame.topic != TOPIC_BRIDGE
            || frame.kind != DevFrameKind::Ack
            || frame.sequence != self.ticket.sequence
            || self.result.is_some()
        {
            return;
        }
        let result = if Instant::now() >= self.deadline {
            Err(self.uncertain(UnknownOutcomeReason::Timeout))
        } else if frame.encoding != DevFrameEncoding::Json {
            Err(self.uncertain(UnknownOutcomeReason::InvalidReply))
        } else {
            self.decode(&frame.payload)
        };
        self.result = Some(result);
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

impl PlayModeSession {
    pub fn play_baseline(&self) -> Option<&PlayBaselineSnapshot> {
        self.snapshot.as_ref().map(|snapshot| &snapshot.baseline)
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
        self.send_live(
            batch.encoded.clone(),
            ReplyKind::Write(batch.key, batch.op_count),
            timeout,
        )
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

    /// Collects a result after `poll` or `poll_channel_frames`. Never resubmits a timed-out write.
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
        if let Ok(LiveReply::Capabilities(capabilities)) = &result
            && let Some(snapshot) = &mut self.snapshot
        {
            snapshot.baseline.bind_main_scene(capabilities);
        }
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
