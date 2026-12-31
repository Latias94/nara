use serde_json::{Map, Value, json};

use super::{McpOptions, Tool};

const EDITOR: &str = "expected_editor_boot_epoch:i expected_editor_owner_nonce";

pub(super) fn definition(tool: Tool, options: &McpOptions) -> Value {
    let (description, selector, choices, fields, read_only) = match tool {
        Tool::Find => (
            "Find contracts.",
            "topic",
            "api prelude capabilities shader-abi fret cookbook actions explain",
            "query limit:i",
            true,
        ),
        Tool::Inspect => (
            "Inspect authored data.",
            "kind",
            "project scene asset space schema probe plan prefab_provenance",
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
            "Observe Play.",
            "view",
            "entities components camera ui audio animation physics materials pick perf why snapshot status route_clearance sightline ai",
            "expected_play_epoch:i expected_control_gen:i expected_fixed_tick:i expected_sample_phase max_bytes:i filter:o fence:o",
            true,
        ),
        Tool::Run => (
            "Step or send input.",
            "op",
            "step_fixed step_until host_frame input action",
            "ticks:i max_ticks:i input:o action:o condition:o inputs:a actions:a action_id args:o",
            false,
        ),
        Tool::Patch => (
            "Write fields or propose. Use nara.MultiMesh3d and expected_revision or pass the picked target.",
            "op",
            "field_write multi_mesh_write field_revert lookup_op",
            "proposal:o fence:o edits:a key:o target_operation:o expected_revision:i atomicity",
            false,
        ),
        Tool::Sync => (
            "Sync reload.",
            "stage",
            "observed applied presented",
            "timeout_ms:i paths:a",
            false,
        ),
        Tool::Capture => (
            "Capture PNGs.",
            "mode",
            "offline ui_preview",
            "out scene archive fret_file scale:n width:i height:i timeout_secs:i timeout_ms:i max_nodes:i backend cameras:a aovs:a probes:a cook:b helper async:b",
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
            "Read reports. All tools accept detail=summary|focused.",
            "",
            "",
            "report_id expected_revision cursor:i max_bytes:i proposal_id",
            true,
        ),
        Tool::Edit => (
            "Edit proposals.",
            "op",
            "submit_proposal status begin stage validate diff commit abort",
            "proposal:o proposal_id transaction_id:i",
            false,
        ),
        Tool::Asset => (
            "Probe or cook assets.",
            "op",
            "probe plan apply sprite_slice aseprite_slices sprite_atlas shader_check cook bake_lighting schema_refresh",
            "path scene preset options:o async:b",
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
            "capabilities capture rollback drop replay",
            "mode log wasm async:b checkpoint_id:i label",
            false,
        ),
    };
    let parse = |spec: &str| spec.split_whitespace().map(property).collect::<Map<_, _>>();
    let mut properties = parse(fields);
    // Publish the shared detail enum once to fit the worst-case escaped request ID.
    properties.insert("detail".into(), json!({}));
    if matches!(tool, Tool::Observe | Tool::Patch | Tool::Read | Tool::Edit) {
        properties.extend(EDITOR.split_whitespace().map(property));
    }
    if !selector.is_empty() {
        properties.insert(selector.into(), choices_schema(choices));
    }
    let extra = match tool {
        Tool::Session => Some(("mode", "headless offscreen windowed")),
        Tool::Checkpoint => Some(("mode", "regression reconstruction")),
        Tool::Events => Some(("level", "error warning info debug")),
        Tool::Read => Some(("detail", "summary focused")),
        _ => None,
    };
    if let Some((name, choices)) = extra {
        properties.insert(name.into(), choices_schema(choices));
    }
    if matches!(tool, Tool::Patch) {
        let target = "session_epoch:i scene_instance:i entity_uuid component instance_index:i instance_revision:i expected_revision:i";
        let address = json!({"type":"object","properties":parse(target)});
        properties.insert("target".into(), address);
        for (field, len) in [("transform", 16), ("color", 4), ("custom", 4)] {
            properties.insert(
                field.into(),
                json!({"type":"array","items":{"type":"number"},
                "minItems":len,"maxItems":len}),
            );
        }
    }
    let mut input = json!({ "type": "object", "properties": properties });
    if !selector.is_empty() && !matches!(tool, Tool::Find | Tool::Observe | Tool::Verify) {
        input["required"] = json!([selector]);
    }
    json!({
        "name": tool.name(), "description": description, "inputSchema": input,
        "_meta": { "nara.dev/enabled": !matches!(tool, Tool::Capture | Tool::Checkpoint | Tool::Edit | Tool::Patch) || options.trusted },
        "annotations": if read_only { json!({"readOnlyHint": true}) } else { json!({}) },
    })
}

fn choices_schema(choices: &str) -> Value {
    json!({ "enum": choices.split_whitespace().collect::<Vec<_>>() })
}

fn property(field: &str) -> (String, Value) {
    let (name, kind) = field.split_once(':').unwrap_or((field, "s"));
    let kind = match kind {
        "i" => "integer",
        "n" => "number",
        "b" => "boolean",
        "o" => "object",
        "a" => "array",
        _ => "string",
    };
    (name.into(), json!({ "type": kind }))
}
