use crate::{ColorGradingLut, ColorGradingSettings};
use nara_core::Vec3;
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
    pass: u64,
    views: HashMap<RenderViewId, ViewWeights>,
}

#[derive(Default, Clone, Debug)]
struct ViewWeights {
    pass: u64,
    observer: VolumeObserver,
    weights: Vec<VolumeWeight>,
}

impl ViewVolumeWeights {
    pub fn begin(&mut self, generation: u64) {
        self.generation = generation;
        // The producer may resample the same generation more than once.
        self.pass = self.pass.checked_add(1).unwrap_or_else(|| {
            self.views.clear();
            1
        });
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
        self.views.insert(
            id,
            ViewWeights {
                pass: self.pass,
                observer,
                weights,
            },
        );
    }
    /// Start writing one view, retaining its previous allocation.
    pub fn buffer(&mut self, id: RenderViewId, observer: VolumeObserver) -> &mut Vec<VolumeWeight> {
        let view = self.views.entry(id).or_default();
        view.pass = self.pass;
        view.observer = observer;
        view.weights.clear();
        &mut view.weights
    }
    /// Release buffers of views absent from this pass.
    pub fn finish(&mut self) {
        self.views.retain(|_, view| view.pass == self.pass);
    }
    pub fn get(&self, id: RenderViewId) -> &[VolumeWeight] {
        let current = |id| self.views.get(&id).filter(|view| view.pass == self.pass);
        let eye = match current(id) {
            Some(ViewWeights {
                observer: VolumeObserver::Inherit(parent),
                ..
            }) => current(*parent),
            view => view,
        };
        match eye {
            Some(ViewWeights {
                observer: VolumeObserver::Eye { position, .. },
                weights,
                ..
            }) if position.is_finite() => weights,
            _ => &[],
        }
    }
}

#[test]
fn volume_buffers_survive_resampling_and_prune_vanished_views() {
    let id = RenderViewId::try_acquire().unwrap();
    let observer = VolumeObserver::Eye {
        position: Vec3::ZERO,
        exempt: false,
    };
    let hit = VolumeWeight {
        entity: Entity::PLACEHOLDER,
        priority: 1,
        weight: 1.,
    };
    let mut out = ViewVolumeWeights::default();
    out.begin(1);
    let buf = out.buffer(id, observer);
    buf.push(hit);
    let allocation = (buf.as_ptr(), buf.capacity());
    out.finish();
    for generation in [2, 2] {
        out.begin(generation);
        assert!(out.get(id).is_empty());
        let buf = out.buffer(id, observer);
        assert!(buf.is_empty());
        assert_eq!((buf.as_ptr(), buf.capacity()), allocation);
        buf.push(hit);
        out.finish();
        assert_eq!(out.get(id), &[hit]);
    }
    out.begin(3);
    out.finish();
    assert!(out.views.is_empty());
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
    let mut contributed = false;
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
        contributed = true;
        r *= 1. - w;
        if r == 0. {
            break;
        }
    }
    if !contributed {
        return out;
    }
    let primary = base.lut.as_ref().filter(|v| ready(v));
    let secondary = base.secondary_lut.as_ref().filter(|v| ready(v));
    let weights = base.lut_weights(primary.is_some(), secondary.is_some());
    for (lut, weight) in [None, primary, secondary].into_iter().zip(weights) {
        add(lut, r * weight);
    }
    if masses.len() > 2 {
        diagnostics.lut_truncations += 1;
    }
    // Only the two largest masses are sampled. Strict comparisons preserve
    // the input priority of equal weights, including the identity transform.
    let (mut first, mut x) = (None, 0.);
    let (mut second, mut y) = (None, 0.);
    for (lut, weight) in masses {
        if weight > x {
            (second, y) = (first, x);
            (first, x) = (lut, weight);
        } else if weight > y {
            (second, y) = (lut, weight);
        }
    }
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

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
pub use runtime::*;
