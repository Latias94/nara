use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::image::{ImageAsset, SamplerDescriptor};
use nara_core::{Affine3A, EntityUuid, Vec2, Vec3};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{AreaLight3d, LightCookie3d};

use super::texture::{rgb, sample};

const MAX_RADIANCE: f32 = nara_core::MAX_HALF_FLOAT;

pub(super) struct Light {
    rgb: Vec3,
    kind: LightKind,
    cookie: Option<Cookie>,
    pub(super) layers: RenderLayers,
    pub(super) shadows_enabled: bool,
    pub(super) uuid: Option<EntityUuid>,
}

enum LightKind {
    Directional(Vec3),
    Local {
        position: Vec3,
        range: f32,
        cone: Option<Cone>,
    },
    Area {
        center: Vec3,
        offsets: [Vec3; 4],
        normal: Vec3,
        root_area: f32,
        range: f32,
        two_sided: bool,
    },
}

struct Cone {
    forward: Vec3,
    inner_cos: f32,
    outer_cos: f32,
    uv_scale: f32,
}

pub(super) struct LightSample {
    pub(super) direction: Vec3,
    pub(super) distance: f32,
    pub(super) radiance: Vec3,
}

#[derive(Clone)]
pub(super) struct Cookie {
    image: Arc<ImageAsset>,
    position: Vec3,
    axes: [Vec3; 3],
    tile_inverse: Vec2,
    uv_scale: Vec2,
    uv_offset: Vec2,
    intensity: f32,
}

impl Cookie {
    pub(super) fn new(
        image: Arc<ImageAsset>,
        component: &LightCookie3d,
        world: Affine3A,
    ) -> Option<Self> {
        // Match the rolled projector frame from LightCookie3d while retaining affine shear.
        let forward = world.transform_vector3(Vec3::NEG_Z).try_normalize()?;
        let right = world.transform_vector3(Vec3::X).try_normalize()?;
        let up = right.cross(forward).try_normalize()?;
        Some(Self {
            image,
            position: world.translation.into(),
            axes: [forward.cross(up), up, forward],
            tile_inverse: component.directional_tile_inverse()?,
            uv_scale: component.uv_scale,
            uv_offset: component.uv_offset,
            intensity: component.intensity,
        })
    }

    fn filter(&self, kind: &LightKind, point: Vec3, direction_to_light: Vec3) -> Vec3 {
        let [right, up, forward] = self.axes;
        let projected = match kind {
            LightKind::Directional(_) => {
                // Wrap in tile space before narrowing, as with the GPU camera-origin offset.
                let delta = point.as_dvec3() - self.position.as_dvec3();
                let x = delta.dot(right.as_dvec3()) * f64::from(self.tile_inverse.x) + 0.5;
                let y = -delta.dot(up.as_dvec3()) * f64::from(self.tile_inverse.y) + 0.5;
                Vec2::new((x - x.floor()) as f32, (y - y.floor()) as f32)
            }
            LightKind::Local { cone, .. } => {
                let ray = -direction_to_light;
                let (x, y, z) = (ray.dot(right), ray.dot(up), ray.dot(forward));
                if let Some(cone) = cone {
                    Vec2::new(x, -y) * (cone.uv_scale / z.max(1.0e-6)) + Vec2::splat(0.5)
                } else {
                    let longitude = if x.abs().max(z.abs()) > 1.0e-6 {
                        x.atan2(z)
                    } else {
                        0.0
                    };
                    Vec2::new(longitude / TAU + 0.5, y.clamp(-1.0, 1.0).acos() / PI)
                }
            }
            LightKind::Area { .. } => return Vec3::ONE,
        };
        let mut uv = projected * self.uv_scale + self.uv_offset;
        if !uv.is_finite() {
            return Vec3::ONE;
        }
        match kind {
            LightKind::Directional(_) => uv -= uv.floor(),
            LightKind::Local { cone: Some(_), .. } => {
                if !uv.cmpge(Vec2::ZERO).all() || !uv.cmple(Vec2::ONE).all() {
                    return Vec3::splat(1.0 - self.intensity);
                }
            }
            LightKind::Local { cone: None, .. } => uv.x -= uv.x.floor(),
            LightKind::Area { .. } => {}
        }
        let color = sample(&self.image, uv, SamplerDescriptor::LINEAR_CLAMP).truncate();
        Vec3::ONE.lerp(color, self.intensity)
    }
}

impl Light {
    pub(super) fn directional(
        forward: Vec3,
        rgb: Vec3,
        layers: RenderLayers,
        shadows_enabled: bool,
    ) -> Self {
        Self {
            rgb: finite_non_neg_clamped(rgb),
            kind: LightKind::Directional(-forward),
            layers,
            shadows_enabled,
            cookie: None,
            uuid: None,
        }
    }

    pub(super) fn local(
        position: Vec3,
        range: f32,
        rgb: Vec3,
        cone: Option<(Vec3, f32, f32)>,
        layers: RenderLayers,
        shadows_enabled: bool,
    ) -> Option<Self> {
        if !range.is_finite() || range <= 0.0 {
            return None;
        }
        let cone = match cone {
            Some((forward, inner, outer)) => {
                if !forward.is_finite() || !inner.is_finite() || !outer.is_finite() {
                    return None;
                }
                let (sin, cos) = outer.sin_cos();
                Some(Cone {
                    forward,
                    inner_cos: inner.cos(),
                    outer_cos: cos,
                    uv_scale: 0.5 * cos.max(0.0) / sin.max(1.0e-6),
                })
            }
            None => None,
        };
        Some(Self {
            rgb: finite_non_neg_clamped(rgb),
            kind: LightKind::Local {
                position,
                range,
                cone,
            },
            layers,
            shadows_enabled,
            cookie: None,
            uuid: None,
        })
    }

    pub(super) fn area(light: AreaLight3d, world: Affine3A, layers: RenderLayers) -> Option<Self> {
        if !light.range.is_finite() || light.range <= 0.0 {
            return None;
        }
        // Use the full affine to construct the same parallelogram and normal as world_rect.
        let right = world.transform_vector3(Vec3::X) * (light.width * 0.5);
        let up = world.transform_vector3(Vec3::Y) * (light.height * 0.5);
        let area = up.as_dvec3().cross(right.as_dvec3());
        let quarter_area = area.length() as f32;
        if !quarter_area.is_normal() {
            return None;
        }
        let mut normal = area.try_normalize()?;
        if normal.dot(world.transform_vector3(Vec3::NEG_Z).as_dvec3()) < 0.0 {
            normal = -normal;
        }
        // area_light.wesl uses two equal-weight Gauss–Legendre nodes on each axis.
        const NODE: f32 = 0.577_350_26;
        let offsets = std::array::from_fn(|index| {
            let x = if index & 1 == 0 { -NODE } else { NODE };
            let y = if index & 2 == 0 { -NODE } else { NODE };
            right * x + up * y
        });
        Some(Self {
            rgb: scaled_radiance(rgb(light.color), light.intensity),
            kind: LightKind::Area {
                center: world.translation.into(),
                offsets,
                normal: normal.as_vec3(),
                root_area: quarter_area.sqrt(),
                range: light.range,
                two_sided: light.two_sided,
            },
            layers,
            shadows_enabled: false,
            cookie: None,
            uuid: None,
        })
    }

    pub(super) fn with_cookie(mut self, cookie: Option<Cookie>) -> Self {
        self.cookie = cookie;
        self
    }

    pub(super) fn extent(&self) -> Option<(Vec3, Vec3)> {
        let (center, offsets, range) = match self.kind {
            LightKind::Directional(_) => return None,
            LightKind::Local {
                position, range, ..
            } => (position, [Vec3::ZERO; 4], range),
            LightKind::Area {
                center,
                offsets,
                range,
                ..
            } => (center, offsets, range),
        };
        // Unbounded glTF lights still use local attenuation, but need global lookup.
        if range >= f32::MAX * 0.5 {
            return None;
        }
        // Invert the two rounded operations in (center - origin) + offset.
        // Enclose the intermediate difference before adding the center in f64.
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = -min;
        for offset in offsets {
            for i in 0..3 {
                let r = f64::from(range.next_up());
                let x = f64::from(center[i]);
                let d = f64::from(offset[i]);
                let lo = ((d - r) as f32).next_down();
                let hi = ((d + r) as f32).next_up();
                min[i] = min[i].min(((x + f64::from(lo)) as f32).next_down());
                max[i] = max[i].max(((x + f64::from(hi)) as f32).next_up());
            }
        }
        (min.is_finite() && max.is_finite()).then_some((min, max))
    }
    pub(super) fn samples_at(&self, origin: Vec3) -> impl Iterator<Item = LightSample> + '_ {
        let count = if matches!(self.kind, LightKind::Area { .. }) {
            4
        } else {
            1
        };
        (0..count).filter_map(move |index| self.sample_at(origin, index))
    }

    fn sample_at(&self, origin: Vec3, index: usize) -> Option<LightSample> {
        let (direction, distance, attenuation) = match self.kind {
            LightKind::Directional(direction) => (direction, f32::INFINITY, 1.0),
            LightKind::Local {
                position,
                range,
                ref cone,
            } => {
                let delta = position - origin;
                let direction = delta.try_normalize()?;
                let distance = delta.length();
                let window = range_window(distance / range)?;
                let cone = cone.as_ref().map_or(1.0, |cone| {
                    let cosine = -direction.dot(cone.forward);
                    ((cosine - cone.outer_cos) / (cone.inner_cos - cone.outer_cos).max(0.00001))
                        .clamp(0.0, 1.0)
                        .powi(2)
                });
                (
                    direction,
                    distance,
                    window * cone / delta.length_squared().max(0.01),
                )
            }
            LightKind::Area {
                center,
                offsets,
                normal,
                root_area,
                range,
                two_sided,
            } => {
                let delta = center - origin + offsets[index];
                let delta_d = delta.as_dvec3();
                let distance_d = delta_d.length();
                if !distance_d.is_finite() || distance_d <= 0.0 {
                    return None;
                }
                let ratio = (distance_d / f64::from(range)) as f32;
                let window = range_window(ratio)?;
                let direction = (delta_d / distance_d).as_vec3();
                let distance = distance_d as f32;
                let cosine = -direction.dot(normal);
                let facing = if two_sided {
                    cosine.abs()
                } else {
                    cosine.max(0.0)
                };
                let root_solid_angle = root_area / distance.max(0.1).max(root_area * 0.797_884_6);
                (
                    direction,
                    distance,
                    root_solid_angle.powi(2) * facing * window,
                )
            }
        };
        if !attenuation.is_finite() || attenuation <= 0.0 {
            return None;
        }
        let filter = self.cookie.as_ref().map_or(Vec3::ONE, |cookie| {
            cookie.filter(&self.kind, origin, direction)
        });
        Some(LightSample {
            direction,
            distance,
            radiance: finite_non_neg_clamped(self.rgb * filter * attenuation),
        })
    }
}

/// The first four unique eligible emitters per layer suffice for any layer union.
#[derive(Default)]
pub(super) struct ShadowIndex(std::collections::BTreeMap<u32, Vec<EntityUuid>>);
impl ShadowIndex {
    pub(super) fn build(
        lights: &[Light],
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, super::BakeError> {
        let mut identities = std::collections::BTreeMap::new();
        for (i, light) in lights.iter().enumerate() {
            if i % 128 == 0 && stop() {
                return Err(super::BakeError::Interrupted);
            }
            if let Some(id) = light.uuid {
                identities.entry(id).and_modify(|mask| *mask = 0).or_insert(
                    if light.shadows_enabled {
                        light.layers.bits()
                    } else {
                        0
                    },
                );
            }
        }
        let mut index = Self::default();
        for (i, (id, mut mask)) in identities.into_iter().enumerate() {
            if i % 128 == 0 && stop() {
                return Err(super::BakeError::Interrupted);
            }
            while mask != 0 {
                let bucket = index.0.entry(mask.trailing_zeros()).or_default();
                if bucket.len() < 4 {
                    bucket.push(id);
                }
                mask &= mask - 1;
            }
        }
        Ok(index)
    }
    pub(super) fn select(&self, layers: RenderLayers) -> Vec<EntityUuid> {
        let mut ids = std::collections::BTreeSet::new();
        let mut bits = layers.bits();
        while bits != 0 {
            if let Some(bucket) = self.0.get(&bits.trailing_zeros()) {
                ids.extend(bucket.iter().copied());
            }
            bits &= bits - 1;
        }
        ids.into_iter().take(4).collect()
    }
}

fn range_window(ratio: f32) -> Option<f32> {
    (0.0..1.0)
        .contains(&ratio)
        .then(|| (1.0 - ratio.powi(4)).powi(2))
}

pub(super) fn scaled_radiance(color: Vec3, intensity: f32) -> Vec3 {
    if intensity.is_finite() && intensity > 0.0 {
        let scale = f64::from(intensity);
        let max = f64::from(MAX_RADIANCE);
        Vec3::from_array(color.to_array().map(|c| {
            if c.is_finite() && c > 0.0 {
                (f64::from(c) * scale).min(max) as f32
            } else {
                0.0
            }
        }))
    } else {
        Vec3::ZERO
    }
}

// Repair each lane before clamping so NaN never becomes a negative SH extremum,
// and canonicalize signed zeros for deterministic bit-level output.
pub(super) fn finite_signed_clamped(value: Vec3) -> Vec3 {
    value.map(|v| {
        if v.is_finite() {
            let clamped = v.clamp(-MAX_RADIANCE, MAX_RADIANCE);
            if clamped == 0.0 { 0.0 } else { clamped }
        } else {
            0.0
        }
    })
}

pub(super) fn finite_non_neg_clamped(value: Vec3) -> Vec3 {
    finite_signed_clamped(value).map(|v| if v <= 0.0 { 0.0 } else { v })
}

#[test]
fn invalid_ranges_cannot_create_light_samples() {
    let layers = RenderLayers::DEFAULT;
    assert_eq!(range_window(-0.25), None);
    for range in [-1., 0., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for cone in [None, Some((Vec3::Z, 0.2, 0.4))] {
            assert!(Light::local(Vec3::ZERO, range, Vec3::ONE, cone, layers, true).is_none());
        }
        assert!(
            Light::area(
                AreaLight3d {
                    range,
                    ..Default::default()
                },
                Affine3A::IDENTITY,
                layers
            )
            .is_none()
        );
    }
}

#[test]
fn invalid_light_lanes_do_not_erase_valid_channels() {
    let layers = RenderLayers::DEFAULT;
    let color = Vec3::new(f32::NAN, f32::INFINITY, 2.);
    let directional = Light::directional(Vec3::Z, color, layers, false);
    let local = Light::local(Vec3::ZERO, 3., color, None, layers, false).unwrap();
    for light in [directional, local] {
        assert_eq!(light.rgb, Vec3::Z * 2.);
        let sample = light.samples_at(Vec3::X).next().unwrap();
        assert!(sample.radiance.is_finite() && sample.radiance.z > 0.);
    }
    for intensity in [f32::NAN, f32::INFINITY, -1.] {
        assert_eq!(scaled_radiance(Vec3::X, intensity), Vec3::ZERO);
        let light = Light::area(
            AreaLight3d {
                intensity,
                ..Default::default()
            },
            Affine3A::IDENTITY,
            layers,
        )
        .unwrap();
        assert_eq!(light.rgb, Vec3::ZERO);
    }
}
