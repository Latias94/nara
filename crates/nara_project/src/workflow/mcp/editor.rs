//! Editor Control tools attach to the workspace's authenticated endpoint for each call.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use nara_dev_protocol::editor_ipc::{
    EditorControlEnvelope, EditorControlRequest, EditorControlResponse, EditorIpcErrorCode as Code,
    MAX_LIVE_SNAPSHOT_BYTES, MAX_PROPOSAL_ID_BYTES, PlayEpochFence, PlaySamplePhaseWire,
    QueryPrefabProvenanceWire, SubmitProposalWire,
    transport::{DiscoveredEndpoint, EditorControlClient, EditorIpcError},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::tools::ToolOutput;
use crate::workflow::diagnostics::Diagnostic;

use nara_dev_protocol::editor_ipc::EDITOR_IPC_DIR_ENV as DISCOVERY_ENV;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct Transactions {
    next: u64,
    proposals: BTreeMap<u64, Option<SubmitArgs>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransactionArgs {
    op: TransactionOp,
    transaction_id: Option<u64>,
    proposal: Option<SubmitProposalWire>,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransactionOp {
    Begin,
    Stage,
    Validate,
    Diff,
    Status,
    Commit,
    Abort,
}

impl Transactions {
    pub(super) fn execute(
        &mut self,
        project: &Path,
        editor_dir: Option<&Path>,
        args: Value,
    ) -> ToolOutput {
        super::tools::with_args(args, |args: TransactionArgs| {
            if matches!(args.op, TransactionOp::Begin) {
                if self.proposals.len() >= 16 {
                    return ToolOutput::invalid("Too many open transactions");
                }
                self.next += 1;
                self.proposals.insert(self.next, None);
                return transaction(self.next, "open");
            }
            let Some(id) = args.transaction_id else {
                return ToolOutput::invalid("Specify a transaction_id");
            };
            let Some(staged) = self.proposals.get_mut(&id) else {
                return ToolOutput::invalid("Unknown transaction_id");
            };
            match args.op {
                TransactionOp::Stage => {
                    let Some(proposal) = args.proposal else {
                        return ToolOutput::invalid("Specify a proposal to stage");
                    };
                    if let Err(code) = proposal.validate_bounds() {
                        return Failure::new(code, "Invalid staged proposal bounds").into_output();
                    }
                    if args.expected_editor_boot_epoch.is_none()
                        || args.expected_editor_owner_nonce.is_none()
                    {
                        return ToolOutput::invalid(
                            "Staging a proposal requires the Editor boot epoch and owner nonce",
                        );
                    }
                    *staged = Some(SubmitArgs {
                        proposal,
                        expected_editor_boot_epoch: args.expected_editor_boot_epoch,
                        expected_editor_owner_nonce: args.expected_editor_owner_nonce,
                    });
                    transaction(id, "staged")
                }
                TransactionOp::Status => {
                    transaction(id, if staged.is_some() { "staged" } else { "open" })
                }
                TransactionOp::Abort => {
                    self.proposals.remove(&id);
                    transaction(id, "aborted")
                }
                TransactionOp::Begin => unreachable!("Handled above"),
                op => {
                    let Some(staged) = staged else {
                        return ToolOutput::invalid("This transaction has no staged proposal");
                    };
                    match op {
                        TransactionOp::Validate => transaction(id, "validated_bounds"),
                        TransactionOp::Diff => ToolOutput::report(
                            &json!({"transaction_id":id,"proposal":staged.proposal}),
                            &[],
                        ),
                        TransactionOp::Commit => {
                            let mut receipt = submit(project, editor_dir, staged.clone());
                            if receipt.ok {
                                self.proposals.remove(&id);
                            }
                            receipt.value["transaction_id"] = json!(id);
                            receipt
                        }
                        _ => unreachable!("Handled above"),
                    }
                }
            }
        })
    }
}

fn transaction(id: u64, state: &str) -> ToolOutput {
    ToolOutput::report(&json!({"transaction_id": id, "state": state}), &[])
}

pub(super) fn submit(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    args: SubmitArgs,
) -> ToolOutput {
    let proposal = args.proposal;
    if let Err(code) = proposal.validate_bounds() {
        return Failure::new(
            code,
            "Proposal ID, operation, or revision map bounds are invalid",
        )
        .into_output();
    }
    let proposal_id = proposal.proposal_id.clone();
    with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            let reply = exchange(
                client,
                EditorControlRequest::SubmitProposal { proposal },
                Some(&proposal_id),
            )?;
            match &reply {
                EditorControlResponse::ProposalStatus {
                    proposal_id: returned,
                    ..
                } if returned == &proposal_id => Ok(reply),
                _ => Err(unknown_outcome(&proposal_id)),
            }
        },
    )
}

pub(super) fn prefab_provenance(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    args: PrefabProvenanceArgs,
) -> ToolOutput {
    let query = QueryPrefabProvenanceWire {
        document_id: args.document_id,
        entity: args.entity,
        component: args.component,
        include_field_provenance: args.include_field_provenance,
        cursor: args.cursor,
        limit: args.limit,
        max_bytes: args.max_bytes,
    };
    if let Err(code) = query.validate_bounds() {
        return Failure::new(
            code,
            "Prefab provenance query limit or max_bytes bounds are invalid",
        )
        .into_output();
    }
    with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            let reply = exchange(
                client,
                EditorControlRequest::QueryPrefabProvenance {
                    query: query.clone(),
                },
                None,
            )?;
            match reply {
                EditorControlResponse::PrefabProvenance { .. } => Ok(reply),
                _ => Err(Failure::new(
                    Code::InvalidFrame,
                    "Expected a prefab provenance reply",
                )),
            }
        },
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PrefabProvenanceArgs {
    document_id: nara_core::DocumentId,
    entity: Option<nara_core::EntityUuid>,
    component: Option<String>,
    #[serde(default)]
    include_field_provenance: bool,
    #[serde(default)]
    cursor: u32,
    limit: Option<u32>,
    max_bytes: Option<u32>,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
}

pub(super) fn status(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    args: StatusArgs,
) -> ToolOutput {
    let proposal_id = args.proposal_id;
    if proposal_id.is_empty() || proposal_id.len() > MAX_PROPOSAL_ID_BYTES {
        return Failure::new(Code::InvalidRequest, "Invalid proposal ID length").into_output();
    }
    with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            let reply = exchange(
                client,
                EditorControlRequest::GetProposalStatus {
                    proposal_id: proposal_id.clone(),
                },
                None,
            )?;
            match &reply {
                EditorControlResponse::ProposalStatus {
                    proposal_id: returned,
                    ..
                } if returned == &proposal_id => Ok(reply),
                _ => Err(Failure::new(
                    Code::InvalidFrame,
                    "The editor returned a status for a different request",
                )),
            }
        },
    )
}

pub(super) fn live(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    args: LiveArgs,
    view: Option<&str>,
) -> ToolOutput {
    let max_bytes = args.max_bytes.unwrap_or(8 * 1024);
    if !(1..=MAX_LIVE_SNAPSHOT_BYTES).contains(&max_bytes) {
        return Failure::new(
            Code::InvalidRequest,
            format!("max_bytes must be between 1 and {MAX_LIVE_SNAPSHOT_BYTES}"),
        )
        .into_output();
    }
    let mut output = with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            if args.mode == LiveMode::Status {
                let status = exchange(client, EditorControlRequest::GetPlayStatus, None)?;
                let EditorControlResponse::PlayStatus { active, fence } = status else {
                    return Err(Failure::new(
                        Code::InvalidFrame,
                        "Expected editor Play status",
                    ));
                };
                if args.has_expected_play_fence() {
                    if !active {
                        return Err(Failure::new(Code::PlayInactive, "Editor Play is inactive"));
                    }
                    let fence = fence.ok_or_else(|| {
                        Failure::new(Code::FenceMismatch, "Editor Play has no sampled fence yet")
                    })?;
                    args.check_fence(fence)?;
                }
                return Ok(status);
            }
            // The editor applies these preconditions to the same sample it returns. A separate
            // status sample could pick a tick that has already advanced by the time this arrives.
            let reply = exchange(
                client,
                EditorControlRequest::ReadLiveSnapshot {
                    expected_play_epoch: args.expected_play_epoch,
                    expected_control_gen: args.expected_control_gen,
                    expected_fixed_tick: args.expected_fixed_tick,
                    expected_sample_phase: args.expected_sample_phase,
                    max_bytes,
                },
                None,
            )?;
            match &reply {
                EditorControlResponse::LiveSnapshot {
                    fence: observed,
                    payload_json,
                } => {
                    args.check_fence(*observed)?;
                    if payload_json.len() > max_bytes as usize {
                        return Err(Failure::new(
                            Code::PayloadTooLarge,
                            "The editor snapshot exceeds max_bytes. Narrow the request or use mode=status.",
                        ));
                    }
                    if serde_json::from_str::<serde::de::IgnoredAny>(payload_json).is_err() {
                        return Err(Failure::new(
                            Code::InvalidFrame,
                            "Invalid editor snapshot JSON",
                        ));
                    }
                    Ok(reply)
                }
                _ => Err(Failure::new(Code::InvalidFrame, "Expected a live snapshot")),
            }
        },
    );
    if let Some(payload) = output.value.get_mut("payload_json") {
        let snapshot = payload
            .as_str()
            .and_then(|payload| serde_json::from_str::<Value>(payload).ok());
        if let Some(snapshot) = snapshot {
            let projection = match view {
                Some(view) if view != "snapshot" => {
                    let Some(projection) = snapshot.get(view).cloned() else {
                        let mut error = ToolOutput::unsupported(
                            "The Editor snapshot has no projection for this view.",
                        );
                        for field in ["fence", "editor_boot_epoch", "editor_owner_nonce"] {
                            error.value[field] = output.value[field].clone();
                        }
                        return error;
                    };
                    projection
                }
                _ => snapshot,
            };
            super::tools::take(&mut output.value, "payload_json");
            output.value["view"] = json!(view.unwrap_or("snapshot"));
            output.value["projection"] = projection;
        }
    }
    output
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubmitArgs {
    proposal: SubmitProposalWire,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusArgs {
    proposal_id: String,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LiveMode {
    #[default]
    Snapshot,
    Status,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LiveArgs {
    #[serde(default)]
    mode: LiveMode,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
    expected_play_epoch: Option<u64>,
    expected_control_gen: Option<u64>,
    expected_fixed_tick: Option<u64>,
    expected_sample_phase: Option<PlaySamplePhaseWire>,
    max_bytes: Option<u32>,
}

impl LiveArgs {
    fn has_expected_play_fence(&self) -> bool {
        self.expected_play_epoch.is_some()
            || self.expected_control_gen.is_some()
            || self.expected_fixed_tick.is_some()
            || self.expected_sample_phase.is_some()
    }

    fn check_fence(&self, fence: PlayEpochFence) -> Result<(), Failure> {
        if self
            .expected_play_epoch
            .is_some_and(|epoch| epoch != fence.session_epoch)
            || self
                .expected_control_gen
                .is_some_and(|generation| generation != fence.control_gen)
            || self
                .expected_fixed_tick
                .is_some_and(|tick| tick != fence.fixed_tick)
            || self
                .expected_sample_phase
                .is_some_and(|phase| phase != fence.sample_phase)
        {
            return Err(Failure::fence_mismatch(fence));
        }
        Ok(())
    }
}

fn with_client(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    expected_boot_epoch: Option<u64>,
    expected_owner_nonce: Option<&str>,
    operation: impl FnOnce(&mut EditorControlClient) -> Result<EditorControlResponse, Failure>,
) -> ToolOutput {
    let result = (|| {
        let runtime_dir = runtime_directory(editor_ipc_dir)?;
        let endpoint = DiscoveredEndpoint::discover(&runtime_dir, project)?;
        let boot_epoch = endpoint.record().boot_epoch;
        let owner_nonce = endpoint.record().owner_nonce.clone();
        if expected_boot_epoch.is_some_and(|expected| expected != boot_epoch)
            || expected_owner_nonce.is_some_and(|expected| expected != owner_nonce)
        {
            return Err(
                Failure::new(Code::FenceMismatch, "The editor has restarted")
                    .with_identity(boot_epoch, &owner_nonce),
            );
        }
        let mut client = endpoint.connect()?;
        let response = operation(&mut client)
            .map_err(|error| error.with_identity(boot_epoch, &owner_nonce))?;
        let mut result = ToolOutput::report(&response, &[]);
        result.value["editor_boot_epoch"] = json!(boot_epoch);
        result.value["editor_owner_nonce"] = json!(owner_nonce);
        Ok(result)
    })();
    result.unwrap_or_else(Failure::into_output)
}

fn runtime_directory(editor_ipc_dir: Option<&Path>) -> Result<PathBuf, Failure> {
    let root = nara_dev_protocol::editor_ipc::explicit_client_runtime_dir(editor_ipc_dir)
        .ok_or_else(|| {
            Failure::new(
                Code::NotFound,
                format!("Set {DISCOVERY_ENV} to the editor's runtime directory"),
            )
        })?;
    if !root.is_absolute() {
        return Err(Failure::new(
            Code::InvalidRequest,
            format!("{DISCOVERY_ENV} must be an absolute runtime directory"),
        ));
    }
    Ok(root)
}

fn exchange(
    client: &mut EditorControlClient,
    request: EditorControlRequest,
    submitted_proposal: Option<&str>,
) -> Result<EditorControlResponse, Failure> {
    let envelope = EditorControlEnvelope {
        request_id: 1,
        request,
    };
    let reply = client
        .request_with_timeout(envelope, REQUEST_TIMEOUT)
        .map_err(|error| {
            if let (Code::UnknownOutcome, Some(id)) = (error.code, submitted_proposal) {
                let mut failure = unknown_outcome(id);
                failure.timed_out = error.is_timeout();
                failure
            } else {
                error.into()
            }
        })?;
    match reply.response {
        EditorControlResponse::Error { code, message } => {
            let failure = if let (Code::UnknownOutcome, Some(id)) = (code, submitted_proposal) {
                unknown_outcome(id)
            } else {
                Failure::new(code, "Editor rejected the control request")
            };
            Err(failure.with_message(message))
        }
        response => Ok(response),
    }
}

fn unknown_outcome(proposal_id: &str) -> Failure {
    Failure::new(
        Code::UnknownOutcome,
        "The editor did not confirm proposal submission",
    )
    .with_receipt(proposal_id)
}

struct Failure {
    code: Code,
    message: String,
    context: Option<Box<Value>>,
    identity: Option<(u64, String)>,
    timed_out: bool,
}

impl Failure {
    fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            context: None,
            identity: None,
            timed_out: false,
        }
    }

    fn with_message(mut self, message: String) -> Self {
        if !message.is_empty() {
            self.message = message;
        }
        self
    }

    fn with_identity(mut self, boot_epoch: u64, owner_nonce: &str) -> Self {
        self.identity = Some((boot_epoch, owner_nonce.to_owned()));
        self
    }

    fn with_receipt(mut self, proposal_id: &str) -> Self {
        self.context = Some(Box::new(json!({
            "proposal_id": proposal_id,
            "hint": "Look up this proposal_id using nara_read and the returned Editor fence before resubmitting.",
        })));
        self
    }

    fn fence_mismatch(observed: PlayEpochFence) -> Self {
        let mut failure = Self::new(
            Code::FenceMismatch,
            "The editor Play sample differs from the requested fence",
        );
        failure.context = Some(Box::new(json!({ "fence": observed })));
        failure
    }

    fn into_output(self) -> ToolOutput {
        let code = json!(self.code);
        let diagnostic_code = if self.timed_out {
            "timeout"
        } else {
            code.as_str().unwrap_or("internal")
        };
        let mut output = ToolOutput::failed(Diagnostic::error(
            &format!("nara.editor_ipc.{diagnostic_code}"),
            "editor_ipc",
            self.message,
        ));
        output.value["ipc_code"] = code;
        if let Some(context) = self.context {
            output.value["receipt"] = *context;
        }
        if let Some((epoch, nonce)) = self.identity {
            output.value["editor_boot_epoch"] = json!(epoch);
            output.value["editor_owner_nonce"] = json!(nonce);
        }
        output
    }
}

impl From<EditorIpcError> for Failure {
    fn from(error: EditorIpcError) -> Self {
        let timed_out = error.is_timeout() && error.code != Code::AuthFailed;
        let mut failure = Self::new(error.code, error.message);
        failure.timed_out = timed_out;
        failure
    }
}
