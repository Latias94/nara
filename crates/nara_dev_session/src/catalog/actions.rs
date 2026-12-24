use serde_json::{Value, json};

pub(super) fn items() -> Vec<Value> {
    vec![
        json!({
            "name":"RuntimeAction", "owner":"nara_reflect",
            "source":"RuntimeActionRegistry::describe_actions",
            "schema": {
                "type":"object", "required":["action_id","description","params_schema","state"],
                "properties":{
                    "action_id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$"},
                    "description":{"type":"string"},"side_effects":{"type":"boolean"},
                    "params_schema":{"type":"array","items":{"type":"object","required":["name","kind","required","doc"],
                        "properties":{"name":{"type":"string"},"kind":{"description":"ComponentValueKind"},"required":{"type":"boolean"},"doc":{"type":"string"}}}},
                    "state":{"enum":["registered","callable"]}
                }
            },
            "mapping":{"action_id":"ActionDescriptor.id", "description":"ActionDescriptor.doc", "params_schema":"ActionDescriptor.params"},
            "states":{"registered":"Descriptor known. No permission to invoke is implied.","callable":"Live host allows this action in the current session."},
            "dispatch":{"stage":"FixedUpdate", "queue":"RuntimeActionQueue", "max_calls":256,"drain":"drain_runtime_action_queue",
                "policy":"Gate mutations on the session lease. Schedule a FIFO drain at a fixed tick boundary. The registry validates argument names, required fields and kinds on invocation. Calls queued by handlers wait for the next drain. Record tick, order and arguments for replay."},
            "scope":"Discovery schema only. Query the running game's registry for actual IDs."
        }),
        json!({
            "name":"EditorProposal", "owner":"nara_dev_protocol",
            "tool":"nara_edit",
            "ops":[
                {
                    "op":"set_transform",
                    "required":["op","entity","translation","rotation","scale"],
                    "properties":{
                        "op":{"const":"set_transform"},
                        "entity":{"type":"string","description":"EntityUuid"},
                        "translation":{"type":"array","minItems":3,"maxItems":3},
                        "rotation":{"type":"array","minItems":4,"maxItems":4,"description":"Unit quaternion in XYZW order"},
                        "scale":{"type":"array","minItems":3,"maxItems":3}
                    }
                }
            ],
            "fence_fields":["expected_editor_boot_epoch","expected_editor_owner_nonce"]
        }),
        json!({
            "name":"CaptureOffline", "owner":"nara_project",
            "tool":"nara_capture",
            "mode":"offline",
            "required":["mode","out"],
            "options":["scene","archive","cook","helper","timeout_secs","width","height","steps","frames","fixed_dt_ms","camera_2d","camera_3d","cameras","aovs","probes","default_light","require_gi","strict","color_conversion","backend","compare","channel_tolerance","max_channel_diff","max_mean_abs_error","max_outlier_ratio","async"]
        }),
    ]
}
