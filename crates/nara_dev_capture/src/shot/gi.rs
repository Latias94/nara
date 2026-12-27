use crate::shot::{
    Options, diagnostic,
    scene_meshes::MaterialProbePass,
    wire::{
        CaptureDiagnostic, CaptureGiStatus, CaptureLightAtlasDrops, CaptureLightAtlasEvidence,
        CaptureSeverity, VisualProbe,
    },
};
use nara_ecs::{Component, World};
use nara_gi_3d::{DdgiVolume3d, SscsSettings};
use nara_render_3d::{
    CameraShading3d, Gi3dIssue, Gi3dViewStatus, Gpu3dPass, LightAtlasFallback, Lightmap3d,
    Lightmap3dSource,
};
use nara_render_core::gpu::Renderer;
use nara_render_core::{ExtractedView, ViewDimension, ViewPipelineId};
use nara_render_data_3d::LightCookie3d;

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
    shot: Option<&crate::shot::camera::PbrShot>,
    index: usize,
    diagnostics: &mut Vec<CaptureDiagnostic>,
) -> Option<CaptureGiStatus> {
    if view.dimension() != ViewDimension::ThreeD {
        return None;
    }
    let camera = view.camera_entity;
    let lit = shot?.config.shading == CameraShading3d::Lit;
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
    } else if requested.contains(&true) {
        diagnostics.push(diagnostic(
            "nara.shot.gi_status_unavailable",
            severity,
            &format!("View {index} requested GI but has no submitted GI status."),
        ));
        Some(CaptureGiStatus {
            ssil: false,
            sscs: false,
            ddgi: false,
            ambient_cubes: 0,
            issues: vec!["status_unavailable".into()],
        })
    } else {
        None
    }
}

fn encode_status(
    status: &Gi3dViewStatus,
    [sscs_requested, ddgi_requested]: [bool; 2],
    index: usize,
    severity: CaptureSeverity,
    diagnostics: &mut Vec<CaptureDiagnostic>,
) -> CaptureGiStatus {
    let mut issues: Vec<_> = status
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
                Gi3dIssue::SsilHistoryExhausted => (
                    "ssil_history_exhausted",
                    "SSIL could not reserve its opaque radiance, depth, and indirect history textures.",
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
            code.to_owned()
        })
        .collect();
    if sscs_requested
        && !status.contact_shadows_active
        && !status
            .issues
            .contains(&Gi3dIssue::MissingContactShadowsFeature)
    {
        issues.push("inactive_sscs".into());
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
        issues.push("inactive_ddgi".into());
        diagnostics.push(diagnostic(
            "nara.shot.inactive_ddgi",
            severity,
            &format!("View {index} requested DDGI but the submitted frame did not use it."),
        ));
    }
    CaptureGiStatus {
        ssil: status.ssil_active,
        sscs: status.contact_shadows_active,
        ddgi: status.diffuse_probes_active,
        ambient_cubes: status.ambient_cube_grids,
        issues,
    }
}

pub(super) fn light_atlas(
    renderer: &mut Renderer,
    options: &Options,
    world: &World,
    diagnostics: &mut Vec<CaptureDiagnostic>,
) -> Option<CaptureLightAtlasEvidence> {
    let atlas = stock_pass(renderer, options)?.light_atlas_admission()?;
    let mut dropped = CaptureLightAtlasDrops::default();
    for drop in &atlas.dropped {
        match drop.fallback {
            LightAtlasFallback::MissingBakedIrradiance => dropped.missing_baked_irradiance += 1,
            LightAtlasFallback::OmitBakedContribution => dropped.omit_baked_contribution += 1,
            LightAtlasFallback::UnmodulatedLight => dropped.unmodulated_light += 1,
            LightAtlasFallback::OmitDecalTexture => dropped.omit_decal_texture += 1,
        }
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
    let evidence = CaptureLightAtlasEvidence {
        lightmap,
        admitted_sources: atlas.admitted_sources,
        resident_bytes: atlas.resident_bytes,
        dropped,
        unresolved_lightmaps: Some(atlas.unresolved_lightmaps),
    };
    let severity = gi_severity(options.require_gi);
    let missing_baked = evidence.dropped.missing_baked_irradiance;
    let omitted_baked = evidence.dropped.omit_baked_contribution;
    if missing_baked > 0 || omitted_baked > 0 {
        diagnostics.push(diagnostic(
            "nara.shot.lightmap_budget",
            severity,
            &format!("The shared light atlas dropped {missing_baked} IBL-replacing and {omitted_baked} additive lightmap bindings."),
        ));
    }
    if let Some(unresolved) = evidence.unresolved_lightmaps.filter(|&count| count > 0) {
        diagnostics.push(diagnostic(
            "nara.shot.unresolved_lightmaps",
            severity,
            &format!("{unresolved} visible meshes reference an unresolved lightmap atlas."),
        ));
    }
    Some(evidence)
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
    use serde_json::json;

    let status = Gi3dViewStatus {
        ambient_cube_grids: 2,
        issues: vec![
            Gi3dIssue::MissingContactShadowsFeature,
            Gi3dIssue::MissingDiffuseProbesFeature,
            Gi3dIssue::InvalidAmbientCubeGrid,
            Gi3dIssue::AmbientCubeBudget,
            Gi3dIssue::DdgiHistoryBudget,
            Gi3dIssue::SsilHistoryExhausted,
        ],
        ..Default::default()
    };
    for require_gi in [false, true] {
        let mut diagnostics = Vec::new();
        let evidence = encode_status(
            &status,
            [true; 2],
            1,
            gi_severity(require_gi),
            &mut diagnostics,
        );
        assert_eq!(
            serde_json::to_value(&evidence).unwrap(),
            json!({
                "ssil": false,
                "sscs": false,
                "ddgi": false,
                "ambient_cubes": 2,
                "issues": ["missing_sscs", "missing_ddgi", "invalid_ambient_grid", "ambient_grid_budget", "ddgi_history_budget", "ssil_history_exhausted"],
            })
        );
        assert_eq!(diagnostics.len(), status.issues.len());
        for (diagnostic, issue) in diagnostics.iter().zip(&evidence.issues) {
            assert_eq!(diagnostic.code, format!("render3d.gi.{issue}"));
            assert_eq!(diagnostic.severity, gi_severity(require_gi));
        }
    }
}
