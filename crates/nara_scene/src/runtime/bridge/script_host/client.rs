use super::*;

pub struct ScriptBridgeClient<'a> {
    pub(super) world: &'a mut World,
    pub(super) session: u64,
    pub(super) expected_revision: Option<u64>,
    pub(super) grants: &'a ScriptGrantRequirements,
    pub(super) transport: ScriptTransport,
    pub(super) limits: RuntimeBridgeLimits,
    pub(super) remaining: ScriptStepLimits,
    pub(super) mutations: &'a mut u64,
    pub(super) failure: Option<GuestScriptError>,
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
                execute_metered(
                    self.world,
                    request,
                    &mut budget,
                    Some(self.grants),
                    (),
                    |_, _| true,
                ),
                0,
            ),
            #[cfg(any(feature = "serde", feature = "postcard"))]
            codec => codec.round_trip(self.world, request, self.grants, &mut budget, maximum)?,
        };
        *self.mutations += response
            .results
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    RuntimeOpResult::Written
                        | RuntimeOpResult::Inserted
                        | RuntimeOpResult::Removed(true)
                )
            })
            .count() as u64;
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
