#[cfg(feature = "delivery")]
use nara_bake_lighting::{BakeLightingMode, BakeLightingOptions};
use nara_dev_protocol::editor_ipc::{
    MAX_LIVE_SNAPSHOT_BYTES, MAX_PROPOSAL_ENTITY_REVS, MAX_PROPOSAL_ID_BYTES, MAX_PROPOSAL_OPS,
};
use serde_json::{Value, json};

use super::{McpOptions, Tool};

pub(super) fn definition(tool: Tool, options: &McpOptions) -> Value {
    let scene = json!({ "type": "string", "description": "Project scene or prefab path or UUID" });
    let boot_epoch = json!({ "type": "integer", "minimum": 0, "description": "Expected editor boot epoch from a prior result" });
    let owner_nonce = json!({ "type": "string", "pattern": "^[0-9a-f]{32}$", "description": "Expected editor owner nonce from a prior result" });
    let (description, input, read_only) = match tool {
        Tool::InspectProject => (
            "Inspect project metadata and the asset inventory without writing files.",
            object(
                json!({ "asset_prefix": { "type": "string", "description": "Return assets whose paths start with this prefix" } }),
                &[],
            ),
            true,
        ),
        Tool::InspectAsset => (
            "Read an asset's source metadata and cooked products by path or UUID.",
            object(json!({"asset": {"type": "string"}}), &["asset"]),
            true,
        ),
        Tool::InspectScene => (
            "Inspect authored scene data or request the expanded spatial digest. Supply a scene unless spatial_digest is true.",
            object(
                json!({ "scene": scene, "spatial_digest": { "type": "boolean", "default": false } }),
                &[],
            ),
            true,
        ),
        Tool::SpatialQuery => (
            "Query static scene colliders or navigation in world coordinates.",
            object(
                json!({ "scene": scene, "query": spatial_query() }),
                &["query"],
            ),
            true,
        ),
        Tool::SchemaExample => (
            "Read schema metadata and a canonical RON example for a built-in or cached component.",
            object(
                json!({ "component_type": { "type": "string", "description": "Stable component type ID" } }),
                &["component_type"],
            ),
            true,
        ),
        Tool::SchemaList => (
            "List the stable IDs of built-in and cached component schemas.",
            object(json!({"component_prefix": {"type": "string"}}), &[]),
            true,
        ),
        Tool::SchemaRefresh => (
            "Build and run nara_schema and refresh .nara/schema_cache.json. Requires --trusted.",
            object(json!({}), &[]),
            false,
        ),
        Tool::Check => (
            "Validate manifests and asset sidecars. Read-only unless fix_sidecars is true in a trusted session.",
            object(
                json!({"fix_sidecars": {"type": "boolean", "default": false, "description": "Create missing unambiguous sidecars; requires --trusted"}}),
                &[],
            ),
            !options.trusted,
        ),
        Tool::Verify => (
            "Run project verification. The static suite is read-only; other suites and runtime budget options require --trusted.",
            verify(scene),
            !options.trusted,
        ),
        Tool::Shot => (
            "Capture a scene with the version-matched GPU helper. Requires --trusted. Relative file paths are resolved under the project.",
            shot(scene),
            false,
        ),
        Tool::Cook => (
            "Publish project delivery artifacts. Requires --trusted.",
            object(json!({}), &[]),
            false,
        ),
        #[cfg(feature = "delivery")]
        Tool::BakeLighting => (
            "Bake diffuse lighting into authored scene copies. Requires --trusted.",
            bake_lighting(scene),
            false,
        ),
        #[cfg(not(feature = "delivery"))]
        Tool::BakeLighting => unreachable!("BakeLighting requires the delivery feature"),
        Tool::SubmitProposal => (
            "Submit an editor proposal for human review. Requires --trusted and --editor-ipc.",
            object(
                json!({ "proposal": proposal(), "expected_editor_boot_epoch": boot_epoch, "expected_editor_owner_nonce": owner_nonce }),
                &["proposal"],
            ),
            false,
        ),
        Tool::ProposalStatus => (
            "Look up a proposal by ID. Requires --trusted and --editor-ipc.",
            object(
                json!({ "proposal_id": proposal_id(), "expected_editor_boot_epoch": boot_epoch, "expected_editor_owner_nonce": owner_nonce }),
                &["proposal_id"],
            ),
            true,
        ),
        Tool::LiveSnapshot => (
            "Read the current editor Play status or snapshot at a fenced sample. Requires --trusted and --editor-ipc.",
            object(
                json!({
                    "mode": { "enum": ["snapshot", "status"], "default": "snapshot" },
                    "expected_editor_boot_epoch": boot_epoch, "expected_editor_owner_nonce": owner_nonce,
                    "expected_play_epoch": nonnegative_integer(), "expected_control_gen": nonnegative_integer(),
                    "expected_fixed_tick": nonnegative_integer(),
                    "expected_sample_phase": { "enum": ["pre_fixed", "post_fixed", "paused", "post_present"] },
                    "max_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_LIVE_SNAPSHOT_BYTES, "default": 8192 },
                }),
                &[],
            ),
            true,
        ),
    };
    let enabled =
        (!tool.requires_trust() || options.trusted) && (!tool.is_editor() || options.editor_ipc);
    json!({
        "name": tool.name(), "description": description, "inputSchema": input,
        "_meta": { "nara.dev/enabled": enabled },
        "annotations": { "readOnlyHint": read_only, "openWorldHint": matches!(tool, Tool::Verify | Tool::Shot | Tool::Cook | Tool::SchemaRefresh) },
    })
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

#[cfg(feature = "delivery")]
fn bake_lighting(scene: Value) -> Value {
    let defaults = BakeLightingOptions::default();
    object(
        json!({
            "scene": scene,
            "samples": {"type": "integer", "minimum": 1, "default": defaults.samples},
            "bounces": {"type": "integer", "minimum": 0, "default": defaults.bounces},
            "atlas_size": {"type": "integer", "minimum": 0, "default": defaults.atlas_size},
            "output_dir": {"type": "string"},
            "mode": {
                "type": "string",
                "enum": [BakeLightingMode::Indirect, BakeLightingMode::Static, BakeLightingMode::MixedShadowmask],
                "default": defaults.mode,
            },
            "directional_lightmaps": {"type": "boolean", "default": defaults.directional_lightmaps},
            "include_direct": {"type": "boolean", "default": defaults.include_direct},
            "pin_baked": {"type": "boolean", "default": defaults.pin_baked, "description": "Keep the baked snapshot eligible for delivery after its authored inputs change"},
            "dry_run": {"type": "boolean", "default": defaults.dry_run},
        }),
        &[],
    )
}

fn tagged(tag: &str, value: &str, mut properties: Value, required: &[&str]) -> Value {
    properties[tag] = json!({ "const": value });
    let required = std::iter::once(tag)
        .chain(required.iter().copied())
        .collect::<Vec<_>>();
    object(properties, &required)
}

fn vector(dimensions: u8) -> Value {
    json!({ "type": "array", "items": { "type": "number" }, "minItems": dimensions, "maxItems": dimensions })
}

fn uuid() -> Value {
    json!({ "type": "string", "format": "uuid" })
}

fn nonnegative_integer() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn spatial_query() -> Value {
    let distance = json!({ "type": "number", "minimum": 0, "description": "Distance in meters" });
    let variants = [
        tagged(
            "kind",
            "raycast_2d",
            json!({ "origin": vector(2), "direction": vector(2), "max_distance": distance, "exclude_entity": uuid() }),
            &["origin", "direction", "max_distance"],
        ),
        tagged(
            "kind",
            "raycast_3d",
            json!({ "origin": vector(3), "direction": vector(3), "max_distance": distance, "exclude_entity": uuid() }),
            &["origin", "direction", "max_distance"],
        ),
        tagged(
            "kind",
            "overlap_2d",
            json!({ "entity": uuid() }),
            &["entity"],
        ),
        tagged(
            "kind",
            "overlap_3d",
            json!({ "entity": uuid() }),
            &["entity"],
        ),
        tagged(
            "kind",
            "clearance_2d",
            json!({ "entity": uuid(), "max_distance": distance }),
            &["entity", "max_distance"],
        ),
        tagged(
            "kind",
            "clearance_3d",
            json!({ "entity": uuid(), "max_distance": distance }),
            &["entity", "max_distance"],
        ),
        tagged(
            "kind",
            "nav_path",
            nav_properties(&distance),
            &["start", "goal"],
        ),
        tagged(
            "kind",
            "nav_reachability",
            nav_properties(&distance),
            &["start", "goal"],
        ),
        tagged(
            "kind",
            "nav_raycast",
            json!({ "start": vector(3), "end": vector(3), "navmesh": { "type": "string" } }),
            &["start", "end"],
        ),
    ];
    json!({ "oneOf": variants })
}

fn nav_properties(distance: &Value) -> Value {
    json!({ "start": vector(3), "goal": vector(3), "max_snap_distance": distance, "navmesh": { "type": "string", "description": "Navigation asset path or UUID" } })
}

fn verify(scene: Value) -> Value {
    let budgets = object(
        json!({
            "max_entities": nonnegative_integer(), "max_assets": nonnegative_integer(),
            "max_source_bytes": nonnegative_integer(), "max_archive_bytes": nonnegative_integer(),
            "max_cooked_products": nonnegative_integer(), "max_draw_calls": nonnegative_integer(),
            "max_frame_ns": nonnegative_integer(), "baseline_draw_calls": nonnegative_integer(),
        }),
        &[],
    );
    object(
        json!({
            "suite": { "enum": ["static", "gameplay", "perf", "all", "budget"], "default": "static" },
            "scene": scene,
            "replay_log": { "type": "string", "description": "Expected replay log path relative to the project or absolute" },
            "helper": { "type": "string", "description": "Version-matched nara-shot helper path relative to the project or absolute" },
            "budgets": budgets,
            "budget_report": { "type": "string", "description": "Snapshot or trace path relative to the project or absolute" },
            "budget_file": { "type": "string", "description": "JSON or RON runtime budget limits" },
            "trace_out": { "type": "string", "description": "Optional annotated trace destination" },
            "strict": { "type": "boolean", "default": false, "description": "Require evidence that no components or dependencies were skipped" },
            "budget_limits": object(json!({
                "max_vram_mb": { "type": "number", "minimum": 0 },
                "max_steady_gpu_allocs": nonnegative_integer(),
                "max_frame_p95_ms": { "type": "number", "minimum": 0 },
                "max_entities": nonnegative_integer(),
                "max_resident_assets": nonnegative_integer(),
            }), &[]),
        }),
        &[],
    )
}

fn shot(scene: Value) -> Value {
    object(
        json!({
            "out": { "type": "string" }, "scene": scene, "archive": { "type": "string" },
            "cook": { "type": "boolean", "default": false, "description": "Cook into a temporary archive for this capture. Excludes archive." },
            "helper": { "type": "string" },
            "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 120 },
            "width": { "type": "integer", "minimum": 1, "maximum": 4096 },
            "height": { "type": "integer", "minimum": 1, "maximum": 4096 },
            "steps": { "type": "integer", "minimum": 0, "maximum": 10000 },
            "frames": { "type": "integer", "minimum": 1, "maximum": 120 },
            "fixed_dt_ms": { "type": "number", "minimum": 0.1, "maximum": 1000 },
            "cameras": { "type": "array", "items": { "type": "string" }, "maxItems": 16, "description": "Camera UUIDs, names, or overrides: 2d:x,y[:zoom] (2d:0,0:1.25), 3d:px,py,pz:tx,ty,tz[:fov_deg] (3d:5,4,6:0,1,0:55)" },
            "camera_2d": { "type": "string", "description": "2d:x,y[:zoom], e.g. 2d:0,0:1.25 (2d: prefix optional here)" },
            "camera_3d": { "type": "string", "description": "3d:px,py,pz:tx,ty,tz[:fov_deg], e.g. 3d:5,4,6:0,1,0:55 (3d: prefix optional here)" },
            "aovs": { "type": "array", "items": { "enum": ["3d.depth", "3d.normal", "entity_id"] } },
            "probes": { "type": "array", "items": { "enum": ["zfight", "missing_mat", "luma_hist"] } },
            "default_light": { "type": "boolean" },
            "strict": { "type": "boolean", "default": false, "description": "Reject blank or corrupt color PNGs" },
            "require_gi": { "type": "boolean", "default": false, "description": "Fail the capture when any requested 3D GI effect or explicit lightmap binding degrades" },
            "color_conversion": { "enum": ["srgb-straight", "srgb-opaque"] },
            "backend": { "enum": ["auto", "dx12", "vulkan", "metal", "gl"] },
            "compare": { "type": "string" },
            "channel_tolerance": { "type": "integer", "minimum": 0, "maximum": 255 },
            "max_channel_diff": { "type": "integer", "minimum": 0, "maximum": 255 },
            "max_mean_abs_error": { "type": "number", "minimum": 0, "maximum": 255 },
            "max_outlier_ratio": { "type": "number", "minimum": 0, "maximum": 1 },
        }),
        &["out"],
    )
}

fn proposal_id() -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": MAX_PROPOSAL_ID_BYTES })
}

fn proposal() -> Value {
    let revision = json!({ "type": "string", "pattern": "^[0-9a-f]{64}$" });
    let revision_map = json!({ "type": "object", "maxProperties": MAX_PROPOSAL_ENTITY_REVS, "propertyNames": uuid(), "additionalProperties": revision });
    let badges = object(
        json!({
            "verified_scene_rev": { "anyOf": [revision, { "type": "null" }] },
            "navmesh_reachable": { "type": ["boolean", "null"] },
            "floating_count": { "type": ["integer", "null"], "minimum": 0 },
            "penetration_count": { "type": ["integer", "null"], "minimum": 0 },
            "draw_call_delta": { "type": ["integer", "null"] },
        }),
        &[],
    );
    let mut rotation = vector(4);
    rotation["description"] = json!("Unit quaternion in XYZW order");
    let operations = [
        tagged(
            "op",
            "set_field",
            json!({ "entity": uuid(), "component": {"type": "string"}, "field_path": {"type": "string"}, "value_ron": {"type": "string"} }),
            &["entity", "component", "field_path", "value_ron"],
        ),
        tagged(
            "op",
            "set_transform",
            json!({ "entity": uuid(), "translation": vector(3), "rotation": rotation, "scale": vector(3) }),
            &["entity", "translation", "rotation", "scale"],
        ),
        tagged(
            "op",
            "create_entity",
            json!({ "entity": uuid(), "parent": { "anyOf": [uuid(), { "type": "null" }] }, "name": { "type": ["string", "null"] }, "components_ron": {"type": "object", "additionalProperties": {"type": "string"}} }),
            &["entity", "components_ron"],
        ),
        tagged(
            "op",
            "delete_entity",
            json!({ "entity": uuid() }),
            &["entity"],
        ),
        tagged(
            "op",
            "patch_bitmask",
            json!({ "entity": uuid(), "component": {"type": "string"}, "field_path": {"type": "string"}, "set_bits": bit_indices(), "clear_bits": bit_indices() }),
            &[
                "entity",
                "component",
                "field_path",
                "set_bits",
                "clear_bits",
            ],
        ),
        tagged(
            "op",
            "patch_set",
            json!({ "entity": uuid(), "component": {"type": "string"}, "field_path": {"type": "string"}, "add": strings(), "remove": strings() }),
            &["entity", "component", "field_path", "add", "remove"],
        ),
    ];
    object(
        json!({
            "proposal_id": proposal_id(), "document_id": uuid(), "base_scene_rev": revision,
            "expected_entity_revs": revision_map, "spatial_read_revs": revision_map,
            "ops": { "type": "array", "maxItems": MAX_PROPOSAL_OPS, "items": { "oneOf": operations } },
            "verify_badges": { "anyOf": [badges, { "type": "null" }] }, "summary": { "type": ["string", "null"] },
        }),
        &[
            "proposal_id",
            "document_id",
            "base_scene_rev",
            "expected_entity_revs",
            "ops",
        ],
    )
}

fn bit_indices() -> Value {
    json!({ "type": "array", "items": { "type": "integer", "minimum": 0, "maximum": 255 } })
}

fn strings() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}
