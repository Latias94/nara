use nara::{
    ecs::{Component, World},
    render_core::{ExtractedView, ViewDimension, ViewPipelineId},
    render_data::LightCookie3d,
    render_wgpu::Renderer,
    render3d::{
        Camera3d, CameraShading3d, DdgiVolume3d, Gi3dIssue, Gi3dViewStatus, Gpu3dPass,
        LightAtlasFallback, Lightmap3d, Lightmap3dSource, SscsSettings,
    },
};
use serde_json::{Value, json};

use crate::{
    args::Options,
    diagnostic,
    scene_meshes::MaterialProbePass,
    wire::{CaptureDiagnostic, CaptureSeverity, VisualProbe},
};

fn stock_pass<'a>(renderer: &'a mut Renderer, options: &Options) -> Option<&'a Gpu3dPass> {
    let passes = renderer.passes_mut();
    if options.probes.contains(&VisualProbe::MissingMat) {
        passes
            .view_pass_mut::<MaterialProbePass>(ViewPipelineId::RENDER_3D)
            .map(|pass| pass.stock_pass())
    } else {
        passes
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .map(|pass| &*pass)
    }
}

pub(super) fn view_status(
    renderer: &mut Renderer,
    options: &Options,
    world: &World,
    view: &ExtractedView,
    index: usize,
    diagnostics: &mut Vec<CaptureDiagnostic>,
) -> Option<Value> {
    if view.dimension() != ViewDimension::ThreeD {
        return None;
    }
    let camera = view.camera_entity;
    let lit = world
        .get::<Camera3d>(camera)
        .is_none_or(|camera| camera.shading == CameraShading3d::Lit);
    let requested = [
        lit && world
            .get::<SscsSettings>(camera)
            .is_some_and(|settings| settings.is_active()),
        lit && world
            .get::<DdgiVolume3d>(camera)
            .is_some_and(|settings| settings.sanitized().intensity > 0.0 && settings.enabled),
    ];
    let status = stock_pass(renderer, options).and_then(|pass| pass.gi_status(view.id));
    let severity = gi_severity(options.require_gi);
    if let Some(status) = status {
        Some(encode_status(
            status,
            requested,
            index,
            severity,
            diagnostics,
        ))
    } else {
        if requested.contains(&true) {
            diagnostics.push(diagnostic(
                "nara.shot.gi_status_unavailable",
                severity,
                &format!("View {index} requested GI but has no submitted GI status."),
            ));
        }
        None
    }
}

fn encode_status(
    status: &Gi3dViewStatus,
    [sscs_requested, ddgi_requested]: [bool; 2],
    index: usize,
    severity: CaptureSeverity,
    diagnostics: &mut Vec<CaptureDiagnostic>,
) -> Value {
    let issues: Vec<_> = status
        .issues
        .iter()
        .map(|&issue| {
            let (code, message) = match issue {
                Gi3dIssue::MissingContactShadowsFeature => {
                    ("missing_sscs", "SSCS requires Gi3dPlugin or install_gi_3d.")
                }
                Gi3dIssue::MissingDiffuseProbesFeature => {
                    ("missing_ddgi", "DDGI requires Gi3dPlugin or install_gi_3d.")
                }
                Gi3dIssue::InvalidAmbientCubeGrid => (
                    "invalid_ambient_grid",
                    "An ambient cube grid has invalid bounds, resolution, or voxel data.",
                ),
                Gi3dIssue::AmbientCubeBudget => (
                    "ambient_grid_budget",
                    "Ambient cube grids exceeded the per-view count or shared buffer budget.",
                ),
                Gi3dIssue::DdgiHistoryBudget => (
                    "ddgi_history_budget",
                    "DDGI could not reserve all probe or opaque radiance history textures.",
                ),
                _ => (
                    "unknown",
                    "The renderer reported an unrecognized GI degradation.",
                ),
            };
            diagnostics.push(diagnostic(
                &format!("render3d.gi.{code}"),
                severity,
                &format!("View {index}. {message}"),
            ));
            code
        })
        .collect();
    if sscs_requested
        && !status.contact_shadows_active
        && !status
            .issues
            .contains(&Gi3dIssue::MissingContactShadowsFeature)
    {
        diagnostics.push(diagnostic(
            "nara.shot.inactive_sscs",
            severity,
            &format!("View {index} requested SSCS but the submitted frame did not use it. SSCS needs a directional cascade caster."),
        ));
    }
    if ddgi_requested
        && !status.diffuse_probes_active
        && !status
            .issues
            .contains(&Gi3dIssue::MissingDiffuseProbesFeature)
        && !status.issues.contains(&Gi3dIssue::DdgiHistoryBudget)
    {
        diagnostics.push(diagnostic(
            "nara.shot.inactive_ddgi",
            severity,
            &format!("View {index} requested DDGI but the submitted frame did not use it."),
        ));
    }
    json!({
        "ssil": status.ssil_active,
        "sscs": status.contact_shadows_active,
        "ddgi": status.diffuse_probes_active,
        "ambient_cubes": status.ambient_cube_grids,
        "issues": issues,
    })
}

pub(super) fn light_atlas(
    renderer: &mut Renderer,
    options: &Options,
    world: &World,
    diagnostics: &mut Vec<CaptureDiagnostic>,
) -> Option<Value> {
    let atlas = stock_pass(renderer, options)?.light_atlas_admission()?;
    let (mut missing_baked, mut omitted_baked, mut unmodulated) = (0, 0, 0);
    for drop in &atlas.dropped {
        match drop.fallback {
            LightAtlasFallback::MissingBakedIrradiance => missing_baked += 1,
            LightAtlasFallback::OmitBakedContribution => omitted_baked += 1,
            LightAtlasFallback::UnmodulatedLight => unmodulated += 1,
        }
    }
    if missing_baked + omitted_baked > 0 {
        diagnostics.push(diagnostic(
            "nara.shot.lightmap_budget",
            gi_severity(options.require_gi),
            &format!("The shared light atlas dropped {missing_baked} IBL-replacing and {omitted_baked} additive lightmap bindings."),
        ));
    }

    // Admission is shared by all camera and probe views. The renderer counts baked pages and
    // cookies together. Report null if the admitted sources could all be cookies.
    let lightmap = if atlas.admitted_sources == 0
        || component_count::<Lightmap3d>(world) + component_count::<Lightmap3dSource>(world) == 0
    {
        Some(false)
    } else if atlas.admitted_sources > component_count::<LightCookie3d>(world) {
        Some(true)
    } else {
        None
    };
    Some(json!({
        "lightmap": lightmap,
        "admitted_sources": atlas.admitted_sources,
        "resident_bytes": atlas.resident_bytes,
        "dropped": {
            "missing_baked_irradiance": missing_baked,
            "omit_baked_contribution": omitted_baked,
            "unmodulated_light": unmodulated,
        },
    }))
}

fn component_count<T: Component>(world: &World) -> usize {
    world.component_id::<T>().map_or(0, |id| {
        world
            .archetypes()
            .iter()
            .filter(|archetype| archetype.contains(id))
            .map(|archetype| archetype.len() as usize)
            .sum()
    })
}

fn gi_severity(require_gi: bool) -> CaptureSeverity {
    if require_gi {
        CaptureSeverity::Error
    } else {
        CaptureSeverity::Warning
    }
}

#[cfg(test)]
#[test]
fn gi_status_records_effects_and_degradations_with_the_selected_severity() {
    let status = Gi3dViewStatus {
        ssil_active: true,
        ambient_cube_grids: 2,
        issues: vec![
            Gi3dIssue::MissingContactShadowsFeature,
            Gi3dIssue::MissingDiffuseProbesFeature,
            Gi3dIssue::InvalidAmbientCubeGrid,
            Gi3dIssue::AmbientCubeBudget,
            Gi3dIssue::DdgiHistoryBudget,
        ],
        ..Default::default()
    };
    for require_gi in [false, true] {
        let mut diagnostics = Vec::new();
        let json = encode_status(
            &status,
            [true; 2],
            1,
            gi_severity(require_gi),
            &mut diagnostics,
        );
        assert_eq!(
            json,
            json!({
                "ssil": true,
                "sscs": false,
                "ddgi": false,
                "ambient_cubes": 2,
                "issues": ["missing_sscs", "missing_ddgi", "invalid_ambient_grid", "ambient_grid_budget", "ddgi_history_budget"],
            })
        );
        assert_eq!(diagnostics.len(), status.issues.len());
        for (diagnostic, issue) in diagnostics.iter().zip(json["issues"].as_array().unwrap()) {
            assert_eq!(
                diagnostic.code,
                format!("render3d.gi.{}", issue.as_str().unwrap())
            );
            assert_eq!(diagnostic.severity, gi_severity(require_gi));
        }
    }
}
