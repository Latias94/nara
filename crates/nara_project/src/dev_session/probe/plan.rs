use super::*;

/// Project a read-only plan from the bounded report without reopening any files.
pub fn build_asset_plan(probe: &ProbeReport, target_height: Option<f32>) -> Value {
    let mut warnings = Vec::new();
    let mut actions = vec!["Review import settings before cooking."];
    let mut settings = json!({"importer": probe.detected_kind});
    let mut placement = None;
    if let Some(model) = &probe.model {
        let height = target_height.or_else(|| gltf::default_height(model));
        settings = json!({
            "importer": probe.detected_kind,
            "import_skins": model.skin_count > 0,
            "import_animations": !model.clips.is_empty(),
            "scale_policy": if height.is_some() { "FitHeight" } else { "Preserve" },
            "target_height": height,
            "ground_policy": "AlignMinYToZero",
        });
        if probe.status == ProbeStatus::Ok {
            placement = model.rest_bounds.and_then(|b| gltf::placement(b, height));
        }
        if placement.is_none() {
            warnings.push("No valid placement for the requested height and rest bounds".into());
        }
        for (n, issue, action) in [
            (
                model.missing_base_color_textures,
                "primitives without base color textures",
                "Check whether solid material colors are intentional.",
            ),
            (
                model.missing_texcoord_primitives,
                "primitives missing texture coordinates",
                "Unwrap the missing UV sets.",
            ),
            (
                model.degenerate_uv_triangles,
                "degenerate UV triangles",
                "Repair collapsed UV triangles before baking.",
            ),
            (
                model.duplicate_geometry_groups,
                "duplicate geometry groups",
                "Reuse shared geometry for repeated primitives.",
            ),
            (
                model.unchecked_primitives,
                "primitives with incomplete buffer inspection",
                "Check referenced buffers and accessor formats.",
            ),
        ] {
            if n > 0 {
                warnings.push(format!("{n} {issue}"));
                actions.push(action);
            }
        }
        for rig in &model.skeletons {
            if rig.rig_convention.is_some() && !rig.missing_core_humanoid_bones.is_empty() {
                warnings.push(format!(
                    "Missing humanoid bones: {}",
                    rig.missing_core_humanoid_bones.join(", ")
                ));
            }
        }
    } else if let Some(image) = &probe.image {
        settings["dimensions"] = json!([image.width, image.height]);
        actions.push("Review color space and sprite slicing.");
    }
    warnings.extend(probe.diagnostics.iter().map(|d| d.message.clone()));
    if probe.status != ProbeStatus::Ok {
        actions = vec!["Resolve probe diagnostics and repeat the probe."];
    }
    json!({
        "status": "plan",
        "applied": false,
        "detected_kind": probe.detected_kind,
        "placement": placement,
        "recommended_import_settings": settings,
        "hygiene_warnings": warnings,
        "next_actions": actions,
    })
}
