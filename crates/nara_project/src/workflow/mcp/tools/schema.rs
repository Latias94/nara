use serde_json::{Map, Value, json};

use super::{McpOptions, Tool};

const EDITOR: &str = "expected_editor_boot_epoch:i expected_editor_owner_nonce";

pub(super) fn definition(tool: Tool, options: &McpOptions) -> Value {
    let (description, selector, choices, fields, read_only) = match tool {
        Tool::Find => (
            "Search contracts and diagnostics.",
            "topic",
            "api prelude capabilities shader-abi fret cookbook actions explain",
            "query limit:i",
            true,
        ),
        Tool::Inspect => (
            "Inspect authored data.",
            "kind",
            "project scene asset space schema probe plan",
            "target scene prefix query:o spatial_digest:b",
            true,
        ),
        Tool::Session => (
            "Control Play and async ops.",
            "op",
            "start status pause resume restart rebuild cancel stop",
            "op_id mode",
            false,
        ),
        Tool::Observe => (
            "Read live view or Play fence.",
            "view",
            "entities components camera ui audio animation physics materials pick perf why snapshot status",
            "expected_play_epoch:i expected_control_gen:i expected_fixed_tick:i expected_sample_phase max_bytes:i",
            true,
        ),
        Tool::Run => (
            "Step or send input.",
            "op",
            "step_fixed step_until host_frame input action",
            "ticks:i input:o action:o",
            false,
        ),
        Tool::Patch => (
            "Write fields or propose.",
            "op",
            "field_write field_revert",
            "proposal:o fence:o edits:a",
            false,
        ),
        Tool::Sync => (
            "Sync reload.",
            "stage",
            "observed applied presented",
            "timeout_ms:i",
            false,
        ),
        Tool::Capture => (
            "Capture visual evidence.",
            "mode",
            "offline live ui_preview",
            "out scene archive width:i height:i timeout_secs:i cameras:a aovs:a probes:a cook:b helper async:b",
            false,
        ),
        Tool::Events => (
            "Read events.",
            "",
            "",
            "since:i limit:i channels:a level",
            true,
        ),
        Tool::Read => (
            "Read report or status.",
            "",
            "",
            "report_id expected_revision cursor:i max_bytes:i proposal_id",
            true,
        ),
        Tool::Edit => (
            "Stage/submit proposals (see nara_find).",
            "op",
            "submit_proposal status begin stage validate diff commit abort",
            "proposal:o proposal_id transaction_id:i",
            false,
        ),
        Tool::Asset => (
            "Probe or cook assets.",
            "op",
            "probe plan apply sprite_slice sprite_atlas shader_check cook bake_lighting schema_refresh",
            "path scene options:o async:b",
            false,
        ),
        Tool::Verify => (
            "Run checks or replay.",
            "suite",
            "check static gameplay perf budget all replay_compare",
            "scene fix_sidecars:b replay_log actual_log budgets:o budget_limits:o budget_report budget_file trace_out strict:b helper async:b",
            false,
        ),
        Tool::Checkpoint => (
            "Roll back or replay.",
            "op",
            "rollback replay",
            "mode log wasm async:b",
            false,
        ),
    };
    let mut properties = fields
        .split_whitespace()
        .map(property)
        .collect::<Map<_, _>>();
    if matches!(tool, Tool::Observe | Tool::Patch | Tool::Read | Tool::Edit) {
        properties.extend(EDITOR.split_whitespace().map(property));
    }
    if !selector.is_empty() {
        properties.insert(selector.into(), choices_schema(choices));
    }
    match tool {
        Tool::Session => {
            properties.insert("mode".into(), choices_schema("headless offscreen windowed"))
        }
        Tool::Checkpoint => {
            properties.insert("mode".into(), choices_schema("regression reconstruction"))
        }
        Tool::Events => {
            properties.insert("level".into(), choices_schema("error warning info debug"))
        }
        _ => None,
    };
    properties.insert("detail".into(), choices_schema("summary focused"));
    let mut input = json!({ "type": "object", "properties": properties });
    if !selector.is_empty() && !matches!(tool, Tool::Find | Tool::Observe | Tool::Verify) {
        input["required"] = json!([selector]);
    }
    json!({
        "name": tool.name(), "description": description, "inputSchema": input,
        "_meta": { "nara.dev/enabled": !matches!(tool, Tool::Capture | Tool::Checkpoint | Tool::Edit | Tool::Patch) || options.trusted },
        "annotations": { "readOnlyHint": read_only },
    })
}

fn choices_schema(choices: &str) -> Value {
    json!({ "enum": choices.split_whitespace().collect::<Vec<_>>() })
}

fn property(field: &str) -> (String, Value) {
    let (name, kind) = field.split_once(':').unwrap_or((field, "s"));
    let kind = match kind {
        "i" => "integer",
        "b" => "boolean",
        "o" => "object",
        "a" => "array",
        _ => "string",
    };
    (name.into(), json!({ "type": kind }))
}
