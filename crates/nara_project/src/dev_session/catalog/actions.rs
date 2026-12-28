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
        json!({"name":"nara_observe", "owner":"nara_dev_protocol", "views":["route_clearance","sightline","ai"],
            "causal":{"views":{"audio":["audio"],"ui":["ui"],"status":["input","lifecycle"],"perf":["input","lifecycle"]},"modes":["summary","why","history"],"selectors":["window","seat","target_id","since"],"history_limit":16},
            "ai":"Managed Play only. Modes include summary, decision, spatial, htn and crowd.",
            "example":r#"nara_observe(view="ai", filter={"ai": {"mode": "decision", "agent_id": 1, "limit": 16}})"#,
            "filter":{"route_clearance":{"waypoints":[[0,0,0],[0,0,1]]},"sightline":{"target_entity":"UUID","landmark_entities":[]}},
            "offline":"nara inspect space --query with kind route_clearance or camera_sightline"}),
        json!({"name":"nara_run", "owner":"nara_dev_protocol", "ops":["step_fixed","step_until","host_frame","input","action"],
            "lifecycle_faults":{"requires":"Trusted MCP, a mutation lease and an explicitly installed LifecycleTestHost. Excluded from gameplay replay.",
                "actions":{"test.surface_lost":{"window":1},"test.device_lost":{},"test.application_suspend":{},"test.application_resume":{"elapsed_ms":180000},"test.audio_interrupted":{},"test.audio_resume":{},"test.memory_pressure":{"level":"critical"}},
                "max_elapsed_ms":604800000,"levels":["normal","warning","critical"]},
            "batch":"Use ticks for step_fixed, max_ticks and condition for step_until. Schedule inputs and actions by tick_offset. Invoke action with action_id and args.",
            "limits":{"ticks":crate::dev_session::MAX_STEP_FIXED_TICKS,"inputs":nara_dev_protocol::session_rpc::MAX_SYNTHETIC_INPUTS_PER_BATCH,"actions":nara_dev_protocol::session_rpc::MAX_ACTIONS_PER_BATCH}}),
        json!({"name":"nara_patch", "owner":"nara_dev_protocol", "ops":["field_write","multi_mesh_write","field_revert","lookup_op"],
            "multi_mesh_write":{"target":["session_epoch","scene_instance","entity_uuid","instance_index","instance_revision"],
                "fields":["transform","color","custom"]},
            "key":["session_epoch","caller_id","op_id"],"revert":"Supply target_operation while paused on the same tick."}),
        json!({"name":"nara_sync", "owner":"nara_dev_protocol", "stages":["observed","applied","presented"],"options":["paths","timeout_ms"]}),
        json!({"name":"nara_checkpoint", "owner":"nara_dev_protocol", "ops":["capabilities","capture","rollback","drop"],
            "admission":"Check capabilities before capture. Use checkpoint_id for rollback or drop."}),
        json!({
            "name": "clean",
            "command": "nara clean",
            "owner": "nara_cli",
            "summary": "Reclaim derived caches, trash, stale run state, or OS-level caches safely.",
            "default_scope": ".nara/derived",
            "scopes": ["--cache", "--cook", "--rebuild", "--run", "--trash", "--local", "--all", "--shared-cache", "--gpu-cache"],
            "options": ["--dry-run"],
            "protections": [
                "Preserves .nara/local by default.",
                "Skips active lockfiles and leased rebuild generations.",
                "Protects pending save-journal/pending.ron and pending tx WAL journals."
            ]
        }),
    ]
}
