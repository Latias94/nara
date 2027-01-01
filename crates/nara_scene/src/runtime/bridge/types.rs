use super::*;

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(deny_unknown_fields)
)]
pub struct RuntimeBatchRequest {
    pub protocol_version: u32,
    pub session: u64,
    pub expected_revision: Option<u64>,
    #[cfg_attr(
        any(feature = "serde", feature = "postcard"),
        serde(deserialize_with = "wire::deserialize_operations")
    )]
    pub operations: Vec<RuntimeOp>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case", deny_unknown_fields)
)]
pub enum RuntimeOp {
    DescribeCapabilities,
    /// An address-ordered page starting strictly after the supplied address.
    ListEntities {
        instance: Option<SceneInstanceId>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_required_components")
        )]
        required_components: Vec<ComponentTypeId>,
        after: Option<LiveEntityAddress>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(with = "page_index")
        )]
        limit: usize,
    },
    ReadComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
    },
    ReadField {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    WriteField {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_component_value")
        )]
        value: ComponentValue,
    },
    InsertComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_component_value")
        )]
        value: ComponentValue,
    },
    RemoveComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
    },
    /// A supplied ID deduplicates the last 256 committed IDs in this session. Up to 8 MiB of
    /// results are retained, with older values reduced to truncated receipts. Reuse the same
    /// action and arguments only. Never retry after eviction or session replacement without
    /// reconciling world state. Revision and capability checks still apply on replay.
    InvokeAction {
        action: RuntimeActionId,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_action_args")
        )]
        args: BTreeMap<String, ComponentValue>,
        #[cfg_attr(any(feature = "serde", feature = "postcard"), serde(default))]
        operation_id: Option<u64>,
    },
    ReadTransformsXy {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
    },
    WriteTransformsXy {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_values::<2, _>")
        )]
        values: Vec<f32>,
    },
    ReadTransforms {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
    },
    WriteTransforms {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_values::<10, _>")
        )]
        values: Vec<f32>,
    },
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RuntimeBatchResponse {
    pub protocol_version: u32,
    pub session: u64,
    pub revision: u64,
    /// A rejected envelope has no results. If a later operation exhausts the response budget,
    /// earlier confirmations remain in order. Only the unreported suffix was stopped.
    pub error: Option<RuntimeBridgeError>,
    pub results: Vec<RuntimeOpResult>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum RuntimeOpResult {
    Capabilities {
        components: Vec<RuntimeComponentCapability>,
        actions: Vec<ActionDescriptor>,
    },
    Entities {
        entities: Vec<LiveEntityAddress>,
        next_cursor: Option<LiveEntityAddress>,
        has_more: bool,
    },
    Value(ComponentValue),
    Written,
    Inserted,
    Removed(bool),
    Error(RuntimeBridgeError),
    TransformsXy {
        values: Vec<f32>,
    },
    Transforms {
        values: Vec<f32>,
    },
    /// The action committed. Never repeat its side effects to recover a truncated value.
    /// Successful unkeyed actions with a complete value return `Value` directly.
    ActionReceipt {
        operation_id: Option<u64>,
        /// Logical heap charge of the result, excluding the fixed receipt itself.
        result_bytes: u64,
        /// The value exceeded the response limit or has left the session's value cache.
        result_truncated: bool,
        value: Option<ComponentValue>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum RuntimeBridgeError {
    #[error("unsupported bridge protocol version {received}, expected {expected}")]
    UnsupportedProtocol { expected: u32, received: u32 },
    #[error("the runtime bridge session is closed")]
    SessionClosed,
    #[error("runtime bridge session IDs are exhausted")]
    SessionIdsExhausted,
    #[error("runtime bridge session {received} is stale, current session is {current}")]
    StaleSession { received: u64, current: u64 },
    #[error("scene revision {expected} is stale, current revision is {current}")]
    StaleRevision { expected: u64, current: u64 },
    #[error("runtime batch exceeds the limit of {maximum} operations")]
    TooManyOperations { maximum: u32 },
    #[error("entity page exceeds the limit of {maximum} entries")]
    PageTooLarge { maximum: u32 },
    #[error("there is no scene manager in this world")]
    MissingSceneManager,
    #[error("scene instance {0:?} is not ready")]
    InstanceNotReady(SceneInstanceId),
    #[error("entity address {0:?} is not live")]
    EntityNotLive(LiveEntityAddress),
    #[error(transparent)]
    Access(#[from] RuntimeAccessError),
    #[error(transparent)]
    Action(#[from] RuntimeActionError),
    #[error("entity filter exceeds the limit of {maximum} component IDs")]
    TooManyRequiredComponents { maximum: u32 },
    #[error("packed transform operation exceeds the limit of {maximum} targets")]
    TooManyTransformTargets { maximum: u32 },
    #[error("runtime bridge batch exceeds its response budget")]
    ResponseBudgetExceeded,
    #[error("operation ID {operation_id} already committed with different action or arguments")]
    OperationConflict { operation_id: u64 },
    #[error("operation ID {operation_id} is already executing")]
    OperationInProgress { operation_id: u64 },
    #[error("action arguments cannot be encoded for idempotency")]
    InvalidActionArguments,
    #[error("action receipts are unavailable until a new session is opened")]
    ActionCacheFault,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
mod page_index {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        index: &usize,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let index = u32::try_from(*index).map_err(serde::ser::Error::custom)?;
        serializer.serialize_u32(index)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<usize, D::Error> {
        let index = u32::deserialize(deserializer)?;
        usize::try_from(index).map_err(serde::de::Error::custom)
    }
}
