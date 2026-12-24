use crate::{ColorGradingLut, ColorGradingSettings, DepthOfFieldSettings, VolumetricGodrays3d};
use nara_core::{Color, Vec3};
use nara_ecs::{Component, Entity, Resource};
use nara_reflect::{ComponentCodecError, Schema};
use nara_render_frame::RenderViewId;
pub use nara_render_settings::{
    DofVolumeSettings, FogVolumeSettings, GodrayVolumeSettings, TiltShiftHook,
};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Component, Schema)]
#[schema(id="nara.AtmosphereSettings",version=1,default,authoring_initial,group="Camera",validate=Self::validate_schema)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct AtmosphereSettings {
    pub lut: Option<ColorGradingLut>,
    pub tint: Option<f32>,
    pub exposure: Option<f32>,
    pub fog: Option<FogVolumeSettings>,
    pub godrays: Option<GodrayVolumeSettings>,
    pub dof: Option<DofVolumeSettings>,
    pub tilt_shift: Option<TiltShiftHook>,
}

impl AtmosphereSettings {
    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        for (name, valid) in [
            ("tint", self.tint.is_none_or(|v| (-1.0..=1.).contains(&v))),
            (
                "exposure",
                self.exposure.is_none_or(|v| (-16.0..=16.).contains(&v)),
            ),
            ("fog", self.fog.is_none_or(FogVolumeSettings::is_valid)),
            (
                "godrays",
                self.godrays.is_none_or(GodrayVolumeSettings::is_valid),
            ),
            ("dof", self.dof.is_none_or(DofVolumeSettings::is_valid)),
            (
                "tilt_shift",
                self.tilt_shift.is_none_or(TiltShiftHook::is_valid),
            ),
            (
                "lut",
                self.lut.as_ref().is_none_or(|v| {
                    v.size() >= 2
                        && v.size().checked_pow(2).is_some()
                        && v.image().product_ref().is_some()
                }),
            ),
        ] {
            if !valid {
                return Err(ComponentCodecError::invalid_field(
                    name,
                    "valid atmosphere parameter",
                ));
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeWeight {
    pub entity: Entity,
    pub priority: i32,
    pub weight: f32,
}
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum VolumeObserver {
    Eye {
        position: Vec3,
        exempt: bool,
    },
    Inherit(RenderViewId),
    #[default]
    Disabled,
}
#[derive(Resource, Default, Clone, Debug)]
pub struct ViewVolumeWeights {
    generation: u64,
    views: HashMap<RenderViewId, (VolumeObserver, Vec<VolumeWeight>)>,
}
impl ViewVolumeWeights {
    pub fn begin(&mut self, generation: u64) {
        self.generation = generation;
        self.views.clear();
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn insert(
        &mut self,
        id: RenderViewId,
        observer: VolumeObserver,
        weights: Vec<VolumeWeight>,
    ) {
        self.views.insert(id, (observer, weights));
    }
    pub fn get(&self, id: RenderViewId) -> &[VolumeWeight] {
        let eye = match self.views.get(&id) {
            Some((VolumeObserver::Inherit(parent), _)) => *parent,
            _ => id,
        };
        match self.views.get(&eye) {
            Some((VolumeObserver::Eye { position, .. }, w)) if position.is_finite() => w,
            _ => &[],
        }
    }
}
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
#[derive(Default, Clone, Debug, PartialEq, Eq, Resource)]
pub struct VolumeDiagnostics {
    pub lut_truncations: u64,
    pub fog_mode_mismatches: u64,
    pub unavailable_luts: u64,
}

/// Inputs must follow the evaluator's priority and stable entity order. A missing channel
/// consumes none of the remaining weight. Keep the entire accumulation in double precision.
pub fn blend_volume_scalar(baseline: f32, inputs: impl IntoIterator<Item = (f32, f32)>) -> f32 {
    let mut remaining = 1.;
    let mut sum = 0.;
    for (weight, v) in inputs {
        if !valid_weight(weight) {
            continue;
        }
        let w = f64::from(weight);
        sum += remaining * w * f64::from(v);
        remaining *= 1. - w;
        if remaining == 0. {
            break;
        }
    }
    if remaining == 1. {
        baseline
    } else {
        (sum + remaining * f64::from(baseline)) as f32
    }
}
fn valid_weight(w: f32) -> bool {
    w > 0. && w <= 1.
}
/// One immutable list can feed both grading and PBR composition.
pub type VolumeInputs<'a> = &'a [(f32, &'a AtmosphereSettings)];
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

pub fn blend_color_grading(
    base: &ColorGradingSettings,
    inputs: VolumeInputs<'_>,
    ready: impl FnMut(&ColorGradingLut) -> bool,
    diagnostics: &mut VolumeDiagnostics,
) -> ColorGradingSettings {
    blend_color_grading_resolved(
        base,
        inputs,
        ready,
        |lut| lut.image().product_ref(),
        diagnostics,
    )
}

pub fn blend_color_grading_resolved(
    base: &ColorGradingSettings,
    inputs: VolumeInputs<'_>,
    mut ready: impl FnMut(&ColorGradingLut) -> bool,
    product: impl Fn(&ColorGradingLut) -> Option<nara_asset::AssetProductRef>,
    diagnostics: &mut VolumeDiagnostics,
) -> ColorGradingSettings {
    let mut out = base.clone();
    if !base.enabled {
        return out;
    }
    out.tint = scalar(base.tint, inputs, |s| {
        s.tint.filter(|v| (-1.0..=1.).contains(v))
    });
    out.exposure = scalar(base.exposure, inputs, |s| {
        s.exposure.filter(|v| (-16.0..=16.).contains(v))
    });
    let same = |a: &ColorGradingLut, b: &ColorGradingLut| {
        a.size() == b.size()
            && a.domain == b.domain
            && match (product(a), product(b)) {
                (Some(left), Some(right)) => left == right,
                (None, None) => a.image() == b.image(),
                _ => false,
            }
    };
    let mut masses: Vec<(Option<&ColorGradingLut>, f64)> = Vec::new();
    let mut add = |lut, mass| {
        if mass > 0. {
            if let Some(pair) = masses.iter_mut().find(|p| match (p.0, lut) {
                (Some(a), Some(b)) => same(a, b),
                (None, None) => true,
                _ => false,
            }) {
                pair.1 += mass;
            } else {
                masses.push((lut, mass));
            }
        }
    };
    let mut r = 1.;
    for &(w, s) in inputs {
        if !valid_weight(w) {
            continue;
        }
        let Some(lut) = &s.lut else { continue };
        if !ready(lut) {
            diagnostics.unavailable_luts += 1;
            continue;
        }
        let w = f64::from(w);
        add(Some(lut), r * w);
        r *= 1. - w;
        if r == 0. {
            break;
        }
    }
    if r == 1. {
        return out;
    }
    let b = f64::from(base.lut_blend_weight());
    match (
        base.lut.as_ref().filter(|v| ready(v)),
        base.secondary_lut.as_ref().filter(|v| ready(v)),
    ) {
        (Some(a), Some(c)) => {
            add(Some(a), r * (1. - b));
            add(Some(c), r * b);
        }
        (Some(a), None) | (None, Some(a)) => add(Some(a), r),
        _ => add(None, r),
    }
    masses.sort_by(|a, b| b.1.total_cmp(&a.1));
    if masses.len() > 2 {
        diagnostics.lut_truncations += 1;
    }
    let (first, x) = masses[0];
    let (second, y) = masses.get(1).copied().unwrap_or((None, 0.));
    out.lut = first.or(second).cloned();
    out.secondary_lut = first.and(second).cloned();
    out.lut_identity_mix = y > 0. && out.secondary_lut.is_none();
    out.lut_blend = (if out.lut_identity_mix && first.is_some() {
        x
    } else {
        y
    } / (x + y)) as f32;
    out
}

/// Resolve only authored channels. The caller supplies the live environment and lens snapshot.
pub fn blend_atmosphere(
    base: &ResolvedAtmosphere,
    inputs: VolumeInputs<'_>,
    lens_active: bool,
    diagnostics: &mut VolumeDiagnostics,
) -> ResolvedAtmosphere {
    let mut out = base.clone();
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
            out.tilt_shift_weight.clamp(0.0, 1.0),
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
mod runtime;
#[cfg(feature = "runtime")]
pub use runtime::*;
