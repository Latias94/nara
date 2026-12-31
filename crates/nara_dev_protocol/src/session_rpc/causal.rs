use serde_json::{Map, Value};

/// Project untrusted provider data before buffering, recording or reducing it. Both keys
/// and string values are closed sets. In particular a numeric-looking field is not a
/// license to carry an arbitrary label or a map keyed by a user identifier.
pub fn project_causal(value: &mut Value) {
    fn project(v: &mut Value) -> bool {
        match v {
            Value::String(s) => matches!(
                s.as_str(),
                "headless"
                    | "offscreen"
                    | "windowed"
                    | "paused"
                    | "post_fixed"
                    | "post_present"
                    | "status"
                    | "snapshot"
                    | "entities"
                    | "components"
                    | "camera"
                    | "animation"
                    | "physics"
                    | "materials"
                    | "pick"
                    | "perf"
                    | "why"
                    | "route_clearance"
                    | "sightline"
                    | "ai"
                    | "idle"
                    | "mode_a_arena"
                    | "mode_b_authoritative"
                    | "mode_c_relay"
                    | "connecting"
                    | "in_game"
                    | "resyncing"
                    | "disconnected"
                    | "poisoned"
                    | "ui"
                    | "audio"
                    | "input"
                    | "lifecycle"
                    | "provider_unavailable"
                    | "target_unavailable"
                    | "history_unavailable"
                    | "no_target"
                    | "consumed"
                    | "blocked"
                    | "rejected"
                    | "modal_scope"
                    | "group_limit"
                    | "eligible"
                    | "disabled"
                    | "Idle"
                    | "Playing"
                    | "Paused"
                    | "Stopped"
                    | "Finished"
                    | "Virtual"
                    | "Failed"
                    | "WaitingForClip"
                    | "Device"
                    | "Mock"
            ),
            Value::Array(rows) => {
                rows.retain_mut(project);
                true
            }
            Value::Object(o) => {
                o.retain(|k, v| {
                    matches!(
                        k.as_str(),
                        "readiness"
                            | "active_mode"
                            | "simulation_ready"
                            | "content_ready"
                            | "first_output_ready"
                            | "output_applicable"
                            | "stamp"
                            | "session_epoch"
                            | "control_gen"
                            | "scene_revision"
                            | "sample_phase"
                            | "runtime_dropped_events"
                            | "views"
                            | "admitted"
                            | "registered_checkpoints"
                            | "world_tainted"
                            | "incompatible_plugins"
                            | "uncovered_checkpointable_plugins"
                            | "unknown_plugins"
                            | "ok"
                            | "state_digest"
                            | "cameras"
                            | "ui_surfaces"
                            | "animation_warnings"
                            | "perf"
                            | "available"
                            | "domain"
                            | "reason"
                            | "why"
                            | "summary"
                            | "history"
                            | "rows"
                            | "candidates"
                            | "preview"
                            | "total_items"
                            | "truncated"
                            | "since"
                            | "next_cursor"
                            | "target_id"
                            | "event_id"
                            | "window"
                            | "seat"
                            | "id"
                            | "count"
                            | "code"
                            | "sequence"
                            | "frame_index"
                            | "fixed_tick"
                            | "kind"
                            | "outcome"
                            | "decision"
                            | "generations"
                            | "generation"
                            | "rect"
                            | "clip_rect"
                            | "visible_rect"
                            | "extent"
                            | "flags"
                            | "state"
                            | "elapsed_ms"
                            | "transition_seq"
                            | "network"
                            | "mode"
                            | "health"
                            | "local_tick"
                            | "settled_tick"
                            | "rollback_count"
                            | "max_rollback_depth"
                            | "desync_count"
                            | "rtt_ms"
                            | "packet_loss_pct"
                            | "peer_count"
                            | "total_replay_steps"
                            | "tx_bytes_per_sec"
                            | "rx_bytes_per_sec"
                            | "aoi_visible_entities"
                            | "aoi_quarantined_entities"
                            | "physics_soft_reconciles"
                            | "physics_hard_rollbacks"
                            | "physics_wakes"
                            | "ai_settled_effects"
                            | "trace_frames_retained"
                            | "peers"
                            | "components"
                            | "peer_id"
                            | "connected"
                            | "jitter_ms"
                            | "ack_lag_ticks"
                            | "quarantined_entities"
                            | "component_id"
                            | "updates_sent"
                            | "updates_received"
                            | "bytes_sent"
                            | "bytes_received"
                            | "entity_count"
                            | "fixed_dt"
                            | "frame"
                            | "real_dt"
                            | "residency"
                            | "meshes"
                            | "materials"
                            | "images"
                            | "lifecycle"
                            | "lifecycle_metrics"
                            | "application"
                            | "gpu"
                            | "audio"
                            | "surface"
                            | "phase"
                            | "attempt"
                            | "attempts"
                            | "retry_after_ms"
                            | "next_retry_ms"
                            | "overwritten"
                            | "window_generation"
                            | "surface_generation"
                            | "geometry_revision"
                            | "gpu_epoch"
                            | "audio_epoch"
                            | "pressure"
                            | "focused"
                            | "occluded"
                            | "input"
                            | "input_metrics"
                            | "active_device"
                            | "gamepad"
                            | "layout"
                            | "confirm"
                            | "binding_revision"
                            | "contexts"
                            | "context_id"
                            | "priority"
                            | "policy"
                            | "last_action"
                            | "action_id"
                            | "buffers"
                            | "pending"
                            | "expired"
                            | "discarded"
                            | "capture"
                            | "pointer"
                            | "touches"
                            | "remapping"
                            | "haptics"
                            | "capability"
                            | "supported"
                            | "active"
                            | "device"
                            | "control"
                            | "raw_value"
                            | "calibrated_value"
                            | "binding_id"
                            | "winning_context_id"
                            | "consumed_by"
                            | "trigger_phase"
                            | "fixed_action_emitted"
                            | "stage"
                            | "ui"
                            | "surface_id"
                            | "surfaces"
                            | "nodes"
                            | "node_count"
                            | "ui_id"
                            | "parent_id"
                            | "node_id"
                            | "layout_revision"
                            | "scale_factor"
                            | "logical_width"
                            | "logical_height"
                            | "visible"
                            | "interactive"
                            | "clipped_text"
                            | "depth"
                            | "focus"
                            | "scope_id"
                            | "trapped"
                            | "restore_node_id"
                            | "modal_depth"
                            | "virtualization"
                            | "visible_items"
                            | "mounted_items"
                            | "pinned_items"
                            | "first_visible"
                            | "ime"
                            | "enabled"
                            | "composing"
                            | "candidate_valid"
                            | "client_current"
                            | "presentation"
                            | "geometry_valid"
                            | "presentation_sequence"
                            | "binding_diagnostics"
                            | "blocking_scope_id"
                            | "materialized"
                            | "top_interactive_id"
                            | "requested_geometry"
                            | "current_geometry"
                            | "presented_geometry"
                            | "consumed_by_scope"
                            | "rank"
                            | "eligible"
                            | "transport"
                            | "sample_rate"
                            | "rendered_frame"
                            | "estimated_audible_frame"
                            | "estimated_latency_ms"
                            | "voices"
                            | "physical"
                            | "virtual_voices"
                            | "retiring"
                            | "promotions"
                            | "demotions"
                            | "stolen"
                            | "rejected"
                            | "master"
                            | "pre_limiter_peak"
                            | "post_limiter_peak"
                            | "gain_reduction_db"
                            | "nonfinite_samples"
                            | "hard_clip_samples"
                            | "limiter_delay_frames"
                            | "realtime"
                            | "command_capacity"
                            | "command_backlog"
                            | "command_high_watermark"
                            | "late_commands"
                            | "rejected_commands"
                            | "retirement_backlog"
                            | "underruns"
                            | "underrun_frames"
                            | "buffered_frames"
                            | "target_buffer_frames"
                            | "music"
                            | "state_id"
                            | "pending_id"
                            | "transition_frame"
                            | "beat"
                            | "bar"
                            | "rollback"
                            | "confirmed_tick"
                            | "deduplicated"
                            | "cancelled"
                            | "duplicate_starts"
                            | "grace_fades"
                            | "acoustics"
                            | "ray_budget"
                            | "rays_used"
                            | "deferred"
                            | "active_zones"
                            | "wet_sends"
                            | "requested_frame"
                            | "request_id"
                            | "voice"
                            | "victim"
                            | "group_limit"
                            | "active_in_group"
                            | "candidate_gain_db"
                            | "bus_id"
                            | "sidechain_bus_id"
                            | "threshold_db"
                            | "detector_db"
                            | "attack_frames"
                            | "release_frames"
                            | "players"
                            | "playing"
                            | "listeners"
                            | "entity"
                            | "volume"
                            | "spatial_2d"
                            | "spatial_3d"
                            | "buses"
                            | "paused"
                            | "peak"
                            | "output"
                            | "physical_voices"
                            | "pcm"
                            | "frames"
                            | "sampled_frames"
                            | "profile"
                    ) && match k.as_str() {
                        "rect" | "clip_rect" | "visible_rect" => {
                            v.is_null()
                                || v.as_array()
                                    .is_some_and(|a| a.len() == 4 && a.iter().all(Value::is_number))
                        }
                        "generations" | "voice" | "victim" | "extent" | "peak" | "state_digest"
                            if v.is_array() =>
                        {
                            v.as_array()
                                .is_some_and(|a| a.iter().all(|v| v.is_null() || v.is_number()))
                        }
                        "why" => v.is_object() && project(v),
                        _ => project(v),
                    }
                });
                true
            }
            _ => true,
        }
    }
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    project(value);
}

/// One reduction step, shared by the session envelope and the escaped MCP envelope.
/// Structural arrays, decisions and generation identities are indivisible.
pub fn shrink_causal(data: &mut Value) -> bool {
    fn reduce(v: &mut Value, keys: &[&str], rows: bool) -> bool {
        let Some(obj) = v.as_object_mut() else {
            return false;
        };
        for &k in keys {
            if rows {
                if let Some(a) = obj.get_mut(k).and_then(Value::as_array_mut)
                    && !a.is_empty()
                {
                    a.truncate(a.len() / 2);
                    return true;
                }
            } else if obj.remove(k).is_some() {
                return true;
            }
        }
        obj.values_mut().any(|child| reduce(child, keys, rows))
    }
    reduce(data, &["history"], true)
        || reduce(
            data,
            &[
                "candidates",
                "rows",
                "players",
                "buses",
                "contexts",
                "surfaces",
                "nodes",
                "binding_diagnostics",
            ],
            true,
        )
        || reduce(data, &["preview", "pcm"], false)
        || reduce(
            data,
            &[
                "acoustics",
                "music",
                "rollback",
                "haptics",
                "capture",
                "virtualization",
                "binding_diagnostics",
                "realtime",
                "master",
                "surfaces",
                "contexts",
                "players",
                "buses",
                "nodes",
            ],
            false,
        )
}
