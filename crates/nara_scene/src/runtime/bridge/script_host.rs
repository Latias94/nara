//! Optional guest adapters own their VM, compilation and CPU/fuel policy. This host only
//! lends a value client for the duration of one exclusive, metered world step.
use super::*;
use nara_reflect::RuntimeComponentPermissions;
use transforms::PackedTransform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptStepLimits {
    pub max_batches: u32,
    pub max_ops_per_step: u32,
    pub max_response_bytes: usize,
}

impl Default for ScriptStepLimits {
    fn default() -> Self {
        Self {
            max_batches: 16,
            max_ops_per_step: 256,
            max_response_bytes: MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptGrantRequirements {
    pub components: BTreeMap<ComponentTypeId, RuntimeComponentPermissions>,
    pub actions: BTreeSet<RuntimeActionId>,
}

fn covers(granted: &FieldScope, requested: &FieldScope) -> bool {
    match (granted, requested) {
        (_, FieldScope::None) | (FieldScope::All, _) => true,
        (FieldScope::AllowList(have), FieldScope::AllowList(need)) => need.is_subset(have),
        _ => false,
    }
}

fn permits(scope: &FieldScope, field: &ComponentFieldPath) -> bool {
    match scope {
        FieldScope::All => true,
        FieldScope::AllowList(paths) => paths.contains(field),
        FieldScope::None => false,
    }
}

impl ScriptGrantRequirements {
    fn verify(&self, world: &World) -> Result<(), ScriptHostError> {
        let components = world
            .get_resource::<RuntimeCapabilities>()
            .map(RuntimeCapabilities::describe_components)
            .unwrap_or_default();
        for (id, need) in &self.components {
            if !components.iter().any(|cap| {
                let have = &cap.permissions;
                cap.component == *id
                    && covers(&have.read, &need.read)
                    && covers(&have.write, &need.write)
                    && (!need.insert || have.insert)
                    && (!need.remove || have.remove)
            }) {
                return Err(ScriptHostError::UnauthorizedCapability(id.to_string()));
            }
        }
        let actions = world
            .get_resource::<RuntimeActionRegistry>()
            .map(RuntimeActionRegistry::describe_actions)
            .unwrap_or_default();
        if let Some(id) = self
            .actions
            .iter()
            .find(|id| !actions.iter().any(|a| &a.id == *id))
        {
            return Err(ScriptHostError::UnauthorizedCapability(id.to_string()));
        }
        Ok(())
    }

    fn packed<T: PackedTransform>(&self, write: bool) -> bool {
        self.components
            .get(&ComponentTypeId::new(T::COMPONENT_ID))
            .is_some_and(|grant| {
                let scope = if write { &grant.write } else { &grant.read };
                T::FIELDS
                    .iter()
                    .all(|field| permits(scope, &ComponentFieldPath::from_fields([*field])))
            })
    }

    fn allows(&self, op: &RuntimeOp) -> bool {
        let readable = |component: &ComponentTypeId| {
            self.components
                .get(component)
                .is_some_and(|p| match &p.read {
                    FieldScope::None => false,
                    FieldScope::All => true,
                    FieldScope::AllowList(fields) => !fields.is_empty(),
                })
        };
        match op {
            RuntimeOp::DescribeCapabilities => false,
            RuntimeOp::ListEntities {
                required_components,
                ..
            } => required_components.iter().all(readable),
            RuntimeOp::ReadComponent { component, .. } => readable(component),
            RuntimeOp::ReadField {
                component, path, ..
            } => self
                .components
                .get(component)
                .is_some_and(|p| permits(&p.read, path)),
            RuntimeOp::WriteField {
                component, path, ..
            } => self
                .components
                .get(component)
                .is_some_and(|p| permits(&p.write, path)),
            RuntimeOp::InsertComponent { component, .. } => {
                self.components.get(component).is_some_and(|p| p.insert)
            }
            RuntimeOp::RemoveComponent { component, .. } => {
                self.components.get(component).is_some_and(|p| p.remove)
            }
            RuntimeOp::InvokeAction { action, .. } => self.actions.contains(action),
            RuntimeOp::ReadTransforms2d { .. } => self.packed::<Transform2d>(false),
            RuntimeOp::WriteTransforms2d { .. } => self.packed::<Transform2d>(true),
            RuntimeOp::ReadTransforms3d { .. } => self.packed::<Transform3d>(false),
            RuntimeOp::WriteTransforms3d { .. } => self.packed::<Transform3d>(true),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GuestScriptError {
    #[error("guest failed: {0}")]
    Guest(String),
    #[error("guest operation {0} is outside declared grants")]
    UndeclaredOperation(usize),
    #[error("guest step exceeded {0}")]
    BudgetExceeded(&'static str),
    #[error("guest wire codec failed: {0}")]
    Codec(String),
    #[error(transparent)]
    Bridge(#[from] RuntimeBridgeError),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScriptHostError {
    #[error("capability {0} was not granted by the game")]
    UnauthorizedCapability(String),
    #[error("no guest module is active")]
    Inactive,
    #[error(transparent)]
    Guest(#[from] GuestScriptError),
    #[error(transparent)]
    Bridge(#[from] RuntimeBridgeError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptReloadDiagnostic {
    pub candidate: String,
    pub retained: Option<String>,
    pub error: ScriptHostError,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GuestStepContext {
    pub tick: u64,
    pub expected_revision: Option<u64>,
}

pub trait GuestScriptModule {
    fn id(&self) -> &str;
    fn declared_grants(&self) -> ScriptGrantRequirements;
    /// Compile and initialize candidate-local state without access to the live world.
    fn initialize(&mut self) -> Result<(), GuestScriptError> {
        Ok(())
    }
    fn step(
        &mut self,
        ctx: &GuestStepContext,
        bridge: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub enum ScriptTransport {
    #[default]
    Value,
    #[cfg(feature = "serde")]
    Json,
    #[cfg(feature = "postcard")]
    Postcard,
}

struct Active {
    module: Box<dyn GuestScriptModule>,
    grants: ScriptGrantRequirements,
}

/// One last-good module bound to an existing world session. Opening a new session invalidates it.
pub struct GuestScriptHost {
    session: u64,
    transport: ScriptTransport,
    active: Option<Active>,
    diagnostic: Option<ScriptReloadDiagnostic>,
}

impl GuestScriptHost {
    pub fn new(world: &World, transport: ScriptTransport) -> Result<Self, ScriptHostError> {
        let session = RuntimeBridgeSession::current(world)
            .ok_or(RuntimeBridgeError::SessionClosed)?
            .session_id();
        Ok(Self {
            session,
            transport,
            active: None,
            diagnostic: None,
        })
    }

    pub fn reload_diagnostic(&self) -> Option<&ScriptReloadDiagnostic> {
        self.diagnostic.as_ref()
    }

    pub fn stage_candidate(
        &mut self,
        world: &World,
        mut candidate: impl GuestScriptModule + 'static,
    ) -> Result<(), ScriptHostError> {
        let grants = candidate.declared_grants();
        let checked = check_stamp(world, self.session, None)
            .map_err(ScriptHostError::from)
            .and_then(|_| grants.verify(world))
            .and_then(|()| candidate.initialize().map_err(Into::into));
        if let Err(error) = checked {
            self.diagnostic = Some(ScriptReloadDiagnostic {
                candidate: candidate.id().into(),
                retained: self.active.as_ref().map(|a| a.module.id().into()),
                error: error.clone(),
            });
            return Err(error);
        }
        self.active = Some(Active {
            module: Box::new(candidate),
            grants,
        });
        self.diagnostic = None;
        Ok(())
    }

    pub fn step(
        &mut self,
        world: &mut World,
        ctx: &GuestStepContext,
    ) -> Result<(), ScriptHostError> {
        let active = self.active.as_mut().ok_or(ScriptHostError::Inactive)?;
        let limits = check_stamp(world, self.session, ctx.expected_revision)?;
        let mut client = ScriptBridgeClient {
            world,
            session: self.session,
            expected_revision: ctx.expected_revision,
            grants: &active.grants,
            transport: self.transport,
            limits,
            remaining: limits.script,
            failure: None,
        };
        let result = active.module.step(ctx, &mut client);
        client.failure.map_or(result, Err)?;
        Ok(())
    }
}

pub struct ScriptBridgeClient<'a> {
    world: &'a mut World,
    session: u64,
    expected_revision: Option<u64>,
    grants: &'a ScriptGrantRequirements,
    transport: ScriptTransport,
    limits: RuntimeBridgeLimits,
    remaining: ScriptStepLimits,
    failure: Option<GuestScriptError>,
}

impl ScriptBridgeClient<'_> {
    /// A failed submission closes this step. Individual operation errors remain ordered results.
    pub fn batch(
        &mut self,
        operations: Vec<RuntimeOp>,
    ) -> Result<RuntimeBatchResponse, GuestScriptError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        self.submit(operations)
            .inspect_err(|error| self.failure = Some(error.clone()))
    }

    fn submit(
        &mut self,
        operations: Vec<RuntimeOp>,
    ) -> Result<RuntimeBatchResponse, GuestScriptError> {
        use GuestScriptError::BudgetExceeded;
        let step = &mut self.remaining;
        step.max_batches = step
            .max_batches
            .checked_sub(1)
            .ok_or(BudgetExceeded("max_batches"))?;
        if operations.len() > self.limits.max_batch_ops as usize {
            return Err(RuntimeBridgeError::TooManyOperations {
                maximum: self.limits.max_batch_ops,
            }
            .into());
        }
        step.max_ops_per_step = step
            .max_ops_per_step
            .checked_sub(operations.len() as u32)
            .ok_or(BudgetExceeded("max_ops_per_step"))?;
        if let Some(index) = operations.iter().position(|op| !self.grants.allows(op)) {
            return Err(GuestScriptError::UndeclaredOperation(index));
        }
        let request = RuntimeBatchRequest {
            protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
            session: self.session,
            expected_revision: self.expected_revision,
            operations,
        };
        let maximum = step
            .max_response_bytes
            .min(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
        let mut budget = ResponseBudget(maximum);
        budget
            .reserve::<RuntimeBatchResponse>(1)
            .map_err(|_| BudgetExceeded("max_response_bytes"))?;
        let (response, encoded) = match self.transport {
            ScriptTransport::Value => (
                execute_metered(self.world, request, &mut budget, Some(self.grants), |_| {
                    true
                }),
                0,
            ),
            #[cfg(any(feature = "serde", feature = "postcard"))]
            codec => codec.round_trip(self.world, request, self.grants, &mut budget, maximum)?,
        };
        if response.error == Some(RuntimeBridgeError::ResponseBudgetExceeded) {
            step.max_response_bytes = 0;
            if response.results.is_empty() {
                return Err(BudgetExceeded("max_response_bytes"));
            }
            return Ok(response);
        }
        step.max_response_bytes -= (maximum - budget.0).max(encoded);
        Ok(response)
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl ScriptTransport {
    fn round_trip(
        self,
        world: &mut World,
        request: RuntimeBatchRequest,
        grants: &ScriptGrantRequirements,
        budget: &mut ResponseBudget,
        maximum: usize,
    ) -> Result<(RuntimeBatchResponse, usize), GuestScriptError> {
        use nara_reflect::runtime_wire;
        let mut input = wire::FrameWriter::new(MAX_RUNTIME_BRIDGE_REQUEST_BYTES);
        let wire_error = |error: RuntimeBridgeCodecError| match error {
            RuntimeBridgeCodecError::ResponseTooLarge => {
                GuestScriptError::BudgetExceeded("max_response_bytes")
            }
            other => GuestScriptError::Codec(other.to_string()),
        };
        let (response, len) = match self {
            Self::Value => unreachable!(),
            #[cfg(feature = "serde")]
            Self::Json => {
                runtime_wire::encode_json_to_writer(&mut input, &request)
                    .map_err(|e| GuestScriptError::Codec(e.to_string()))?;
                let bytes =
                    execute_json_metered(world, input.as_bytes(), budget, Some(grants), maximum)
                        .map_err(wire_error)?;
                (
                    runtime_wire::decode_json(&bytes)
                        .map_err(|e| GuestScriptError::Codec(e.to_string()))?,
                    bytes.len(),
                )
            }
            #[cfg(feature = "postcard")]
            Self::Postcard => {
                runtime_wire::encode_postcard_to_writer(&request, &mut input)
                    .map_err(|e| GuestScriptError::Codec(e.to_string()))?;
                let bytes = execute_postcard_metered(
                    world,
                    input.as_bytes(),
                    budget,
                    Some(grants),
                    maximum,
                )
                .map_err(wire_error)?;
                let (response, _) = runtime_wire::decode_postcard_prefix(&bytes)
                    .map_err(|e| GuestScriptError::Codec(e.to_string()))?;
                (response, bytes.len())
            }
        };
        if len > maximum {
            return Err(GuestScriptError::BudgetExceeded("max_response_bytes"));
        }
        Ok((response, len))
    }
}
