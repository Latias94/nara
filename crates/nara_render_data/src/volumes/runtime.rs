use super::*;
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{AssetResolver, AssetServer, AssetStates, Assets, image::ImageAsset};
use nara_ecs::{DetectChanges, IntoScheduleConfigs, Local, Query, Res, ResMut, SystemSet};
use nara_render_frame::view_values::{
    CameraCanvasSet, MergedCameraViews, OverrideSnapshot, ViewOverrides,
};
use nara_scene::spatial::SpatialExtractSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum AtmosphereSet {
    Weights,
    Grading,
    Pbr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum AtmosphereFreezeSet {
    Reset,
    Capture,
}

#[derive(Resource, Default)]
struct Installed;

pub fn install_atmosphere(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<Installed>() {
        return Ok(());
    }
    app.init_resource::<ViewVolumeWeights>()?
        .init_resource::<VolumeDiagnostics>()?
        .init_resource::<OverrideSnapshot>()?
        // PublishViews readers must finish before the frame host mutates ExtractedViews.
        .configure_sets(
            CoreStage::Extract,
            CameraCanvasSet::Freeze.after(SpatialExtractSet::PublishViews),
        )?
        .configure_sets(
            CoreStage::Extract,
            (AtmosphereFreezeSet::Reset, AtmosphereFreezeSet::Capture)
                .chain()
                .in_set(CameraCanvasSet::Freeze),
        )?
        .add_systems(
            CoreStage::Extract,
            freeze.in_set(AtmosphereFreezeSet::Reset),
        )?
        .init_resource::<ViewOverrides<ColorGradingSettings>>()?
        .configure_sets(
            CoreStage::Extract,
            (
                AtmosphereSet::Weights,
                AtmosphereSet::Grading,
                AtmosphereSet::Pbr,
            )
                .chain()
                .after(nara_render_frame::view_values::CameraCanvasSet::Merge)
                .in_set(SpatialExtractSet::PublishViews),
        )?
        .add_systems(
            CoreStage::Extract,
            request_luts.in_set(SpatialExtractSet::PrepareCamera),
        )?
        .add_systems(CoreStage::Extract, compose.in_set(AtmosphereSet::Grading))?
        .init_resource::<Installed>()?;
    Ok(())
}

fn request_luts(
    settings: Query<&AtmosphereSettings>,
    server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
) {
    let Some(mut server) = server else { return };
    for lut in settings.iter().filter_map(|v| v.lut.as_ref()) {
        let _ = AssetResolver::request_from(
            lut.image(),
            &mut server,
            states.as_deref(),
            images.as_deref(),
            false,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn compose(
    merged: Option<Res<MergedCameraViews>>,
    weights: Res<ViewVolumeWeights>,
    settings: Query<&AtmosphereSettings>,
    grading: Query<&ColorGradingSettings>,
    server: Option<Res<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
    mut out: ResMut<ViewOverrides<ColorGradingSettings>>,
    mut diagnostics: ResMut<VolumeDiagnostics>,
    mut pending: Local<std::collections::HashSet<nara_asset::AssetProductRef>>,
) {
    let Some(frame) = merged else { return };
    if !frame.is_changed()
        || out.pending_generation() == Some(frame.generation)
        || out.generation() == frame.generation
    {
        return;
    }
    out.begin(frame.generation);
    if weights.generation() != frame.generation {
        return;
    }
    let mut missing = std::collections::HashSet::new();
    let mut inputs = Vec::new();
    for &(id, camera) in &frame.cameras {
        inputs.clear();
        inputs.extend(weights.get(id).iter().filter_map(|w| {
            let s = settings.get(w.entity).ok()?;
            // Resolve each channel independently so missing LUTs cannot suppress tint or EV.
            Some((w.weight, s))
        }));
        if inputs.is_empty() {
            continue;
        }
        let base = grading.get(camera).cloned().unwrap_or_default();
        let mut stats = VolumeDiagnostics::default();
        let product = |lut: &ColorGradingLut| {
            server
                .as_deref()
                .and_then(|s| AssetResolver::product_reference(lut.image(), s))
                .or_else(|| lut.image().product_ref())
        };
        let result = blend_color_grading_resolved(
            &base,
            &inputs,
            |lut| {
                let ok = AssetResolver::resolve_from(
                    Some(lut.image()),
                    server.as_deref(),
                    states.as_deref(),
                    images.as_deref(),
                )
                .value
                .is_some_and(|image| lut.accepts(image));
                if !ok && let Some(product) = product(lut) {
                    missing.insert(product);
                }
                ok
            },
            product,
            &mut stats,
        );
        diagnostics.lut_truncations += stats.lut_truncations;
        if result != base {
            out.insert(id, result);
        }
    }
    diagnostics.unavailable_luts += missing.difference(&pending).count() as u64;
    *pending = missing;
}

fn freeze(
    mut grading: ResMut<ViewOverrides<ColorGradingSettings>>,
    mut snapshot: ResMut<OverrideSnapshot>,
) {
    let Some(generation) = grading.pending_generation() else {
        return;
    };
    if snapshot.generation() != generation {
        *snapshot = OverrideSnapshot::new(generation);
    }
    snapshot.capture(&grading);
    // Packet ownership begins here. A failed or abandoned extraction leaves no live candidate.
    grading.discard(generation);
}
