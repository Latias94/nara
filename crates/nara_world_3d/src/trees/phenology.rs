use nara_core::Vec3;
#[cfg(feature = "render")]
use nara_core::Vec4;
use nara_scene::EnvironmentFrame3d;

use super::TreeSpecies3d;

impl TreeSpecies3d {
    /// Suggested seasonal keys for this species.
    pub fn phenology(self) -> PhenologyCurve {
        use TreeSpecies3d::*;
        let (density, colors, snow) = match self {
            Yamazakura => (
                [0.13, 1.0, 0.79, 0.0],
                [
                    [0.22, 0.43, 0.035],
                    [0.10, 0.35, 0.035],
                    [0.66, 0.22, 0.048],
                    [0.32, 0.11, 0.02],
                ],
                0.79,
            ),
            Momiji => (
                [0.84, 1.0, 0.94, 0.0],
                [
                    [0.47, 0.74, 0.045],
                    [0.036, 0.40, 0.095],
                    [0.86, 0.034, 0.015],
                    [0.48, 0.033, 0.009],
                ],
                0.82,
            ),
            Pine | Sugi => (
                [1.0; 4],
                [
                    [0.065, 0.25, 0.084],
                    [0.037, 0.16, 0.062],
                    [0.06, 0.19, 0.057],
                    [0.038, 0.12, 0.052],
                ],
                if self == Sugi { 1.0 } else { 0.77 },
            ),
            Oak | Aspen | Birch | Ash | Willow => (
                [0.76, 1.0, 0.82, 0.0],
                [
                    [0.22, 0.52, 0.055],
                    [0.085, 0.33, 0.045],
                    [0.67, 0.31, 0.046],
                    [0.41, 0.13, 0.024],
                ],
                0.71,
            ),
        };
        PhenologyCurve {
            seasons: std::array::from_fn(|i| PhenologyState3d {
                blossom_density: f32::from(self == Yamazakura && i == 0),
                leaf_density: density[i],
                blossom_tint: Vec3::new(0.98, 0.27, 0.49),
                leaf_tint: Vec3::from_array(colors[i]),
                snow_cap_weight: if i == 3 { snow } else { 0.0 },
            }),
        }
    }
}

/// Linear RGB colors and unit-interval densities at one climate state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhenologyState3d {
    pub blossom_density: f32,
    pub leaf_density: f32,
    pub blossom_tint: Vec3,
    pub leaf_tint: Vec3,
    pub snow_cap_weight: f32,
}

/// Four climate keys in spring, summer, autumn, winter order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhenologyCurve {
    pub seasons: [PhenologyState3d; 4],
}

impl PhenologyCurve {
    /// Uses the same normalized weights that are published to GPU view globals.
    pub fn sample(&self, environment: &EnvironmentFrame3d) -> PhenologyState3d {
        let weights = environment.sanitized().climate_weights;
        let scalar = |field: fn(PhenologyState3d) -> f32| {
            self.seasons
                .into_iter()
                .zip(weights)
                .map(|(s, w)| field(s) * w)
                .sum()
        };
        let color = |field: fn(PhenologyState3d) -> Vec3| {
            self.seasons
                .into_iter()
                .zip(weights)
                .map(|(s, w)| field(s) * w)
                .sum()
        };
        PhenologyState3d {
            blossom_density: scalar(|s| s.blossom_density),
            leaf_density: scalar(|s| s.leaf_density),
            blossom_tint: color(|s| s.blossom_tint),
            leaf_tint: color(|s| s.leaf_tint),
            snow_cap_weight: scalar(|s| s.snow_cap_weight),
        }
    }
}

impl Default for PhenologyCurve {
    fn default() -> Self {
        Self {
            seasons: [PhenologyState3d {
                blossom_density: 0.0,
                leaf_density: 1.0,
                blossom_tint: Vec3::ONE,
                leaf_tint: Vec3::ONE,
                snow_cap_weight: 0.0,
            }; 4],
        }
    }
}

#[cfg(feature = "render")]
#[derive(nara_render_3d::material::MaterialParameters)]
pub(super) struct TreePhenologyParameters {
    #[material(id = "tree.spring.leaf")]
    leaf_spring: Vec4,
    #[material(id = "tree.summer.leaf")]
    leaf_summer: Vec4,
    #[material(id = "tree.autumn.leaf")]
    leaf_autumn: Vec4,
    #[material(id = "tree.winter.leaf")]
    leaf_winter: Vec4,
    #[material(id = "tree.spring.blossom")]
    blossom_spring: Vec4,
    #[material(id = "tree.summer.blossom")]
    blossom_summer: Vec4,
    #[material(id = "tree.autumn.blossom")]
    blossom_autumn: Vec4,
    #[material(id = "tree.winter.blossom")]
    blossom_winter: Vec4,
    #[material(id = "tree.snow")]
    snow: Vec4,
}

#[cfg(feature = "render")]
impl From<PhenologyCurve> for TreePhenologyParameters {
    fn from(curve: PhenologyCurve) -> Self {
        let [leaf_spring, leaf_summer, leaf_autumn, leaf_winter] =
            curve.seasons.map(|s| s.leaf_tint.extend(s.leaf_density));
        let [
            blossom_spring,
            blossom_summer,
            blossom_autumn,
            blossom_winter,
        ] = curve
            .seasons
            .map(|s| s.blossom_tint.extend(s.blossom_density));
        Self {
            leaf_spring,
            leaf_summer,
            leaf_autumn,
            leaf_winter,
            blossom_spring,
            blossom_summer,
            blossom_autumn,
            blossom_winter,
            snow: Vec4::from_array(curve.seasons.map(|s| s.snow_cap_weight)),
        }
    }
}
