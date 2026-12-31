use nara_core::Color;
use nara_render_data::{
    AtmosphereSettings, FogVolumeSettings, GodrayVolumeSettings, TiltShiftHook, VolumeDiagnostics,
    VolumeInputs, blend_volume_scalar,
};

use crate::{DepthOfFieldSettings, VolumetricGodrays3d};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedAtmosphere {
    pub fog: Option<ResolvedFog>,
    pub godrays: Option<VolumetricGodrays3d>,
    pub dof: Option<DepthOfFieldSettings>,
    pub tilt_shift: Option<TiltShiftHook>,
    /// Accumulated volume contribution weight (`0.0..=1.0`) for [`Self::tilt_shift`].
    pub tilt_shift_weight: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedFog {
    pub settings: FogVolumeSettings,
    pub mode: ResolvedFogMode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ResolvedFogMode {
    Linear { start: f32, end: f32 },
    Exponential,
    ExponentialSquared,
}

fn valid_weight(w: f32) -> bool {
    w > 0. && w <= 1.
}

fn scalar(
    base: f32,
    inputs: VolumeInputs<'_>,
    field: impl Fn(&AtmosphereSettings) -> Option<f32>,
) -> f32 {
    blend_volume_scalar(
        base,
        inputs.iter().filter_map(|&(w, s)| Some((w, field(s)?))),
    )
}

fn color(
    base: Color,
    inputs: VolumeInputs<'_>,
    field: impl Fn(&AtmosphereSettings) -> Option<Color>,
) -> Color {
    let channel = |b, get: fn(Color) -> f32| scalar(b, inputs, |s| field(s).map(get));
    Color::rgba(
        channel(base.r, |v| v.r),
        channel(base.g, |v| v.g),
        channel(base.b, |v| v.b),
        channel(base.a, |v| v.a),
    )
}

/// Resolve only authored channels. The caller supplies the live environment and lens snapshot.
pub fn blend_atmosphere(
    base: &ResolvedAtmosphere,
    inputs: VolumeInputs<'_>,
    lens_active: bool,
    diagnostics: &mut VolumeDiagnostics,
) -> ResolvedAtmosphere {
    let mut out = base.clone();
    out.tilt_shift_weight = crate::sanitize::clamp_finite(out.tilt_shift_weight, 0.0, 1.0);
    let active = || {
        inputs
            .iter()
            .filter(|(w, _)| valid_weight(*w))
            .map(|(_, s)| *s)
    };
    macro_rules! mix {
        ($value:ident, $group:ident, $($key:ident),+) => {
            $($value.$key = scalar($value.$key, inputs, |s| Some(s.$group.filter(|v| v.is_valid())?.$key));)+
        };
    }
    if let Some(target) = active().find_map(|v| v.fog.filter(|v| v.is_valid())) {
        let fog = out.fog.get_or_insert(ResolvedFog {
            mode: ResolvedFogMode::Exponential,
            settings: FogVolumeSettings {
                density: 0.,
                ..target
            },
        });
        let v = &mut fog.settings;
        if fog.mode == ResolvedFogMode::Exponential {
            mix!(v, fog, density);
        } else {
            diagnostics.fog_mode_mismatches += 1;
        }
        mix!(v, fog, base_height, height_falloff);
        v.color = color(v.color, inputs, |s| {
            Some(s.fog.filter(|v| v.is_valid())?.color)
        });
        v.sun_scattering = color(v.sun_scattering, inputs, |s| {
            Some(s.fog.filter(|v| v.is_valid())?.sun_scattering)
        });
    }
    if active().any(|s| s.godrays.is_some_and(GodrayVolumeSettings::is_valid))
        && out.godrays.is_none_or(|g| g.enabled)
    {
        let v = out.godrays.get_or_insert(VolumetricGodrays3d {
            intensity: 0.,
            ..Default::default()
        });
        mix!(v, godrays, intensity, density, anisotropy);
        v.tint = color(v.tint, inputs, |s| {
            Some(s.godrays.filter(|v| v.is_valid())?.tint)
        });
        *v = v.sanitized();
    }
    if let Some(target) = active().find_map(|v| v.dof.filter(|v| v.is_valid()))
        && out.dof.is_none_or(|d| d.enabled)
    {
        let v = out.dof.get_or_insert(DepthOfFieldSettings {
            enabled: true,
            focus_distance: target.focus_distance,
            aperture_f_stop: target.aperture_f_stop,
            focal_length_mm: target.focal_length_mm,
            max_blur_px: 0.,
            ..Default::default()
        });
        if !lens_active {
            mix!(v, dof, focus_distance, aperture_f_stop, focal_length_mm);
        }
        mix!(v, dof, max_blur_px);
    }
    if let Some(first_hook) = active().find_map(|v| v.tilt_shift.filter(|h| h.is_valid())) {
        let v = out.tilt_shift.get_or_insert(first_hook);
        mix!(v, tilt_shift, center_y, half_width, feather);
        out.tilt_shift_weight = blend_volume_scalar(
            out.tilt_shift_weight,
            inputs
                .iter()
                .filter(|(_, s)| s.tilt_shift.is_some_and(TiltShiftHook::is_valid))
                .map(|(w, _)| (*w, 1.0)),
        )
        .clamp(0.0, 1.0);
    }
    out
}

#[cfg(feature = "runtime")]
mod runtime {
    use super::ResolvedAtmosphere;
    use nara_app::{App, CoreStage, PluginError};
    use nara_ecs::{DetectChanges, IntoScheduleConfigs, Res, ResMut, Resource};
    use nara_render_data::{AtmosphereFreezeSet, AtmosphereSet, install_atmosphere};
    use nara_render_frame::view_values::{MergedCameraViews, OverrideSnapshot, ViewOverrides};

    #[derive(Resource, Default)]
    struct Installed3d;

    /// Installs the 3D resolved-atmosphere override table and its extract/freeze systems.
    pub fn install_atmosphere_3d(app: &mut App) -> Result<(), PluginError> {
        if app.world().contains_resource::<Installed3d>() {
            return Ok(());
        }
        install_atmosphere(app)?;
        app.init_resource::<ViewOverrides<ResolvedAtmosphere>>()?
            .add_systems(
                CoreStage::Extract,
                (
                    begin_pbr_atmosphere.in_set(AtmosphereSet::Grading),
                    freeze_pbr_atmosphere.in_set(AtmosphereFreezeSet::Capture),
                ),
            )?
            .init_resource::<Installed3d>()?;
        Ok(())
    }

    fn begin_pbr_atmosphere(
        merged: Option<Res<MergedCameraViews>>,
        mut pbr: ResMut<ViewOverrides<ResolvedAtmosphere>>,
    ) {
        let Some(frame) = merged else { return };
        if !frame.is_changed()
            || pbr.pending_generation() == Some(frame.generation)
            || pbr.generation() == frame.generation
        {
            return;
        }
        pbr.begin(frame.generation);
    }

    fn freeze_pbr_atmosphere(
        mut pbr: ResMut<ViewOverrides<ResolvedAtmosphere>>,
        mut snapshot: ResMut<OverrideSnapshot>,
    ) {
        let Some(generation) = pbr.pending_generation() else {
            return;
        };
        snapshot.capture(&pbr);
        pbr.discard(generation);
    }
}

#[cfg(feature = "runtime")]
pub use runtime::install_atmosphere_3d;
