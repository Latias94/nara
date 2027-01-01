//! World-anchored jittered candidates with bounded, non-cascading priority thinning.
use crate::{
    HydrologyField3d, MultiMesh3d, MultiMesh3dInstances, MultiMeshLod3d, WorldRectXz3d, validation,
};
use nara_asset::{AssetProductRef, Heightfield3dAsset, source::content_digest};
use nara_core::{Vec3, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct ScalarRange3d {
    pub min: f32,
    pub max: f32,
}
impl ScalarRange3d {
    fn contains(self, value: f64) -> bool {
        (f64::from(self.min)..=f64::from(self.max)).contains(&value)
    }
    fn valid(self) -> bool {
        self.min.is_finite() && self.max.is_finite() && self.min <= self.max
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct SplatRule3d {
    pub channel: u8,
    pub min_weight: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct SpeciesWind3d {
    pub sway: f32,
    pub flutter: f32,
    pub unscaled_height: f32,
}
impl Default for SpeciesWind3d {
    fn default() -> Self {
        Self {
            sway: 0.0,
            flutter: 0.0,
            unscaled_height: 1.0,
        }
    }
}

// Reflection provides a fixed three-float codec for Vec3. Keep a single field list for
// the native record and the derived wire record so defaults and asset links cannot drift.
macro_rules! species_rule {
    ($($(#[doc = $doc:literal])* pub $field:ident: $ty:ty $(=> $schema:meta)?,)*) => {
        #[derive(Clone, Debug, PartialEq)]
        pub struct BiomeSpeciesRule3d {
            $($(#[doc = $doc])* pub $field: $ty,)*
            /// World metres for LOD1, LOD2 and the impostor, including absent levels.
            pub lod_distances: Option<[f32; 3]>,
            /// Dither band in metres. Zero disables fading. Defaults to four metres with LODs.
            pub lod_transition_width: Option<f32>,
        }

        #[derive(SchemaValue)]
        struct SpeciesRecord {
            $($(#[$schema])? $field: $ty,)*
            #[schema(default)]
            lod_distances: Option<Vec3>,
            #[schema(default)]
            lod_transition_width: Option<f32>,
        }

        impl From<BiomeSpeciesRule3d> for SpeciesRecord {
            fn from(value: BiomeSpeciesRule3d) -> Self {
                Self { $($field: value.$field,)* lod_distances: value.lod_distances.map(Vec3::from_array),
                    lod_transition_width: value.lod_transition_width }
            }
        }
        impl From<SpeciesRecord> for BiomeSpeciesRule3d {
            fn from(value: SpeciesRecord) -> Self {
                Self { $($field: value.$field,)* lod_distances: value.lod_distances.map(|v| v.to_array()),
                    lod_transition_width: value.lod_transition_width }
            }
        }
    };
}

species_rule! {
    pub species_id: String,
    pub mesh: Option<AssetProductRef> => schema(default),
    pub lod1: Option<AssetProductRef> => schema(default),
    pub lod2: Option<AssetProductRef> => schema(default),
    pub material: Option<AssetProductRef> => schema(default),
    /// Billboard mesh and its two-texture material.
    pub impostor: Option<AssetProductRef> => schema(default),
    pub impostor_manifest: Option<crate::OctahedralImpostorManifest> => schema(default),
    pub impostor_material: Option<AssetProductRef> => schema(default),
    pub priority: i32 => schema(default),
    /// Side of the world-space jitter grid in metres.
    pub cell_size: f32 => schema(default = 1.0),
    pub min_spacing: f32 => schema(default = 1.0),
    pub cross_species_exclusion: f32 => schema(default),
    /// Probability of admitting a cell before ecological filtering.
    pub density: f32 => schema(default = 1.0),
    pub scale: ScalarRange3d,
    pub elevation: Option<ScalarRange3d> => schema(default),
    /// Geometric slope in 1 - normal.y.
    pub slope: Option<ScalarRange3d> => schema(default),
    pub splat: Option<SplatRule3d> => schema(default),
    pub bank_distance: Option<ScalarRange3d> => schema(default),
    pub submersion: Option<ScalarRange3d> => schema(default),
    pub inside_water: Option<bool> => schema(default),
    pub wind: SpeciesWind3d => schema(default),
}

impl SchemaValue for BiomeSpeciesRule3d {
    const HAS_ASSET_REFERENCES: bool = SpeciesRecord::HAS_ASSET_REFERENCES;

    fn value_shape() -> Result<nara_reflect::ComponentValueShape, ComponentCodecError> {
        SpeciesRecord::value_shape()
    }
    fn encode(&self) -> Result<nara_reflect::ComponentValue, ComponentCodecError> {
        SpeciesRecord::from(self.clone()).encode()
    }
    fn decode(
        value: nara_reflect::ComponentValueRef<'_>,
        field: &str,
    ) -> Result<Self, ComponentCodecError> {
        SpeciesRecord::decode(value, field).map(Into::into)
    }
}

nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for BiomeSpeciesRule3d {
        const HAS_REFERENCES: bool = SpeciesRecord::HAS_REFERENCES;
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(
            &self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<S::Ok, S::Error> {
            SpeciesRecord::from(self.clone()).write(serializer, depth, budget)
        }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(
            deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<Self, D::Error> {
            SpeciesRecord::read(deserializer, depth, budget).map(Into::into)
        }
        fn visit_references(&self, visit: &mut dyn FnMut(nara_reflect::PostcardReference)) -> Result<(), ComponentCodecError> {
            SpeciesRecord::from(self.clone()).visit_references(visit)
        }
    }
}

impl Default for BiomeSpeciesRule3d {
    fn default() -> Self {
        Self {
            species_id: "default".into(),
            mesh: None,
            lod1: None,
            lod2: None,
            material: None,
            impostor: None,
            impostor_manifest: None,
            impostor_material: None,
            priority: 0,
            cell_size: 1.0,
            min_spacing: 1.0,
            cross_species_exclusion: 0.0,
            density: 1.0,
            scale: ScalarRange3d { min: 1.0, max: 1.0 },
            elevation: None,
            slope: None,
            splat: None,
            bank_distance: None,
            submersion: None,
            inside_water: None,
            wind: SpeciesWind3d::default(),
            lod_distances: None,
            lod_transition_width: None,
        }
    }
}
impl BiomeSpeciesRule3d {
    /// Default world-meter LOD cutoffs used when `lod_distances` is omitted.
    pub const DEFAULT_LOD_DISTANCES: [f32; 3] = [32.0, 64.0, 128.0];
    /// Default LOD cross-fade band upper bound in world meters when `lod_transition_width` is omitted.
    pub const DEFAULT_LOD_TRANSITION_WIDTH: f32 = 4.0;

    /// Lowers this species rule and its solved instances into a configured `MultiMesh3d` batch.
    ///
    /// Returns `None` when `mesh` is unset. Shared by both offline Cook and runtime streaming so
    /// LOD cutoffs, clamped transition widths, and wind culling margins cannot drift.
    #[must_use]
    pub fn build_multi_mesh(&self, instances: MultiMesh3dInstances) -> Option<MultiMesh3d> {
        let mut batch = MultiMesh3d::new(self.mesh?, instances);
        batch.material = self.material.map(Into::into);
        batch.displacement_margin = (self.wind.sway + self.wind.flutter).max(0.0);
        let [middle, far, terminal] = self.lod_distances.unwrap_or(Self::DEFAULT_LOD_DISTANCES);
        for (mesh, material, min_distance) in [
            (self.lod1, None, middle),
            (self.lod2, None, far),
            (self.impostor, self.impostor_material, terminal),
        ] {
            if let Some(mesh) = mesh {
                batch.lods.push(MultiMeshLod3d {
                    mesh: mesh.into(),
                    material: material.map(Into::into),
                    min_distance,
                    max_screen_fraction: None,
                });
            }
        }
        if !batch.lods.is_empty() {
            batch.lod_transition_width = self.lod_transition_width.unwrap_or_else(|| {
                // Include the base band at zero and skip thresholds without a mesh.
                let mut start = 0.0;
                let mut width = Self::DEFAULT_LOD_TRANSITION_WIDTH;
                for level in &batch.lods {
                    width = width.min((level.min_distance - start) * 0.5);
                    start = level.min_distance;
                }
                width
            });
        }
        Some(batch)
    }

    pub fn stable_hash(&self) -> u64 {
        let hash = content_digest(self.species_id.as_bytes());
        u64::from_le_bytes(hash[..8].try_into().expect("BLAKE3 prefix"))
    }
    /// Same-species spacing or the larger of two species' exclusion radii.
    pub fn exclusion_radius(&self, other: &Self) -> f64 {
        f64::from(if self.species_id == other.species_id {
            self.min_spacing
        } else {
            self.cross_species_exclusion
                .max(other.cross_species_exclusion)
        })
    }
    fn validate(&self) -> Result<(), ComponentCodecError> {
        validation::require(
            "impostor_manifest",
            self.impostor_manifest.is_none_or(|m| m.validate().is_ok()),
            "a supported impostor layout and finite positive sphere",
        )?;
        if let Some([a, b, c]) = self.lod_distances {
            validation::require(
                "lod_distances",
                a > 0. && b > a && c > b && c.is_finite(),
                "three finite, positive, strictly increasing LOD distances",
            )?;
        }
        if let Some(width) = self.lod_transition_width {
            validation::nonnegative_field("lod_transition_width", width)?;
        }
        validation::positive("cell_size", self.cell_size)?;
        validation::nonnegative_field("min_spacing", self.min_spacing)?;
        validation::nonnegative_field("cross_species_exclusion", self.cross_species_exclusion)?;
        validation::unit("density", self.density)?;
        validation::positive("unscaled_height", self.wind.unscaled_height)?;
        validation::nonnegative_field("sway", self.wind.sway)?;
        validation::nonnegative_field("flutter", self.wind.flutter)?;
        if let Some(s) = self.splat {
            validation::require("channel", s.channel < 4, "a splat channel from 0 through 3")?;
            validation::unit("min_weight", s.min_weight)?;
        }
        validation::require(
            "species",
            self.scale.min > 0.0
                && [
                    Some(self.scale),
                    self.elevation,
                    self.slope,
                    self.bank_distance,
                    self.submersion,
                ]
                .into_iter()
                .flatten()
                .all(ScalarRange3d::valid),
            "finite ordered ranges and positive scale",
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Component, Schema)]
#[schema(id="nara.BiomeScatter3d",version=1,group="World",default,authoring_initial,validate=Self::validate)]
pub struct BiomeScatter3d {
    pub seed: u64,
    pub species: Vec<BiomeSpeciesRule3d>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiomeTerrainSample3d {
    pub ground_y: f64,
    pub normal: Vec3,
    pub splat: Vec4,
}

/// Sample absolute coordinates, including the halo outside the requested chunk.
/// Return the geometric triangle normal. A vista never participates in this query.
pub trait BiomeTerrainSampler3d {
    fn sample_terrain(&self, point_xz: [f64; 2]) -> Option<BiomeTerrainSample3d>;
}

/// Identity transform. Translated or tiled worlds can rebase in f64 before delegating.
impl BiomeTerrainSampler3d for Heightfield3dAsset {
    fn sample_terrain(&self, [x, z]: [f64; 2]) -> Option<BiomeTerrainSample3d> {
        let (x, z) = (x as f32, z as f32);
        Some(BiomeTerrainSample3d {
            ground_y: f64::from(self.sample_height(x, z)?),
            normal: self.sample_normal(x, z)?,
            splat: Vec4::from_array(self.sample_splat(x, z)),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiomePlacement3d {
    pub species_hash: u64,
    pub cell_ix: i64,
    pub cell_iz: i64,
    pub position: [f64; 3],
    pub normal: Vec3,
    pub scale: f32,
    pub yaw_radians: f32,
    /// Seasonal tree hook lanes are phase, sway, flutter and unscaled model height.
    pub custom: Vec4,
}

#[derive(Clone, Copy)]
struct Candidate {
    placement: BiomePlacement3d,
    score: u64,
}
impl Candidate {
    fn rank(self, priority: i32) -> (i32, u64, u64, i64, i64) {
        let p = self.placement;
        (priority, self.score, p.species_hash, p.cell_ix, p.cell_iz)
    }
}

// SplitMix64 finalizer with domain-separated streams per cell.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

struct Grid<'a> {
    rule: &'a BiomeSpeciesRule3d,
    hash: u64,
    size: f64,
    min: [i64; 2],
    width: usize,
    height: usize,
    cells: Vec<Option<Candidate>>,
}
impl Grid<'_> {
    fn candidate(
        &self,
        seed: u64,
        ix: i64,
        iz: i64,
        terrain: &dyn BiomeTerrainSampler3d,
        water: &HydrologyField3d,
    ) -> Option<Candidate> {
        let r = self.rule;
        let key = mix(mix(seed ^ self.hash) ^ ix as u64);
        let score = mix(key ^ iz as u64);
        let unit = |stream: u64| {
            (mix(score.wrapping_add(stream.wrapping_mul(0x9e3779b97f4a7c15))) >> 32) as f64
                / 4294967296.0
        };
        if unit(0) >= f64::from(r.density) {
            return None;
        }
        let cell_coord = |cell: i64, jitter: f64| {
            let lo = cell as f64 * self.size;
            let hi = ((cell + 1) as f64 * self.size).next_down();
            ((cell as f64 + jitter) * self.size).clamp(lo, hi.max(lo))
        };
        let x = cell_coord(ix, unit(1));
        let z = cell_coord(iz, unit(2));
        let s = terrain.sample_terrain([x, z])?;
        if !s.ground_y.is_finite()
            || !s.normal.is_finite()
            || !s.splat.is_finite()
            || r.elevation.is_some_and(|e| !e.contains(s.ground_y))
            || r.slope
                .is_some_and(|e| !e.contains(f64::from(1.0 - s.normal.y)))
            || r.splat
                .is_some_and(|e| s.splat[e.channel as usize] < e.min_weight)
        {
            return None;
        }
        if r.bank_distance.is_some() || r.inside_water.is_some() || r.submersion.is_some() {
            let w = water.distance_to_water_xz([x, z]);
            if r.inside_water
                .is_some_and(|inside| inside != w.is_some_and(|w| w.inside_water))
                || r.bank_distance
                    .is_some_and(|range| !range.contains(w.map_or(f64::INFINITY, |w| w.distance)))
                || r.submersion.is_some_and(|range| {
                    !range.contains(
                        w.filter(|w| w.inside_water)
                            .map_or(0.0, |w| w.submersion(s.ground_y)),
                    )
                })
            {
                return None;
            }
        }
        let angle = |i| (unit(i) * std::f64::consts::TAU) as f32;
        Some(Candidate {
            score,
            placement: BiomePlacement3d {
                species_hash: self.hash,
                cell_ix: ix,
                cell_iz: iz,
                position: [x, s.ground_y, z],
                normal: s.normal,
                scale: r.scale.min + (r.scale.max - r.scale.min) * unit(3) as f32,
                yaw_radians: angle(4),
                custom: Vec4::new(
                    angle(5),
                    r.wind.sway,
                    r.wind.flutter,
                    r.wind.unscaled_height,
                ),
            },
        })
    }

    fn blocks(&self, candidate: Candidate, rule: &BiomeSpeciesRule3d) -> bool {
        if self.rule.priority < rule.priority {
            return false;
        }
        let radius = rule.exclusion_radius(self.rule);
        if radius == 0.0 {
            return false;
        }
        let [x, _, z] = candidate.placement.position;
        let [cx, cz] = [x, z].map(|v| (v / self.size).floor() as i64);
        let h = (radius / self.size).ceil() as i64 + 1;
        let x_lo = (cx - h).max(self.min[0]);
        let x_hi = (cx + h).min(self.min[0] + self.width as i64 - 1);
        let z_lo = (cz - h).max(self.min[1]);
        let z_hi = (cz + h).min(self.min[1] + self.height as i64 - 1);
        for iz in z_lo..=z_hi {
            for ix in x_lo..=x_hi {
                let i = (iz - self.min[1]) as usize * self.width + (ix - self.min[0]) as usize;
                if let Some(other) = self.cells[i]
                    && other.rank(self.rule.priority) > candidate.rank(rule.priority)
                {
                    let [ox, _, oz] = other.placement.position;
                    if (x - ox) * (x - ox) + (z - oz) * (z - oz) < radius * radius {
                        return true;
                    }
                }
            }
        }
        false
    }
}

impl BiomeScatter3d {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        let mut ids = std::collections::BTreeSet::new();
        for rule in &self.species {
            validation::require(
                "species_id",
                !rule.species_id.trim().is_empty() && ids.insert(rule.stable_hash()),
                "unique nonempty species IDs and hashes",
            )?;
            rule.validate()?;
        }
        Ok(())
    }

    /// Higher lexicographic rank wins. Every eligible candidate can block its
    /// neighbours even when blocked itself. This non-cascading rule bounds the
    /// required halo independently of evaluation order and chunk boundaries.
    pub fn solve(
        &self,
        rect: WorldRectXz3d,
        terrain: &dyn BiomeTerrainSampler3d,
        water: &HydrologyField3d,
    ) -> Result<Vec<BiomePlacement3d>, ComponentCodecError> {
        self.validate()?;
        validation::require("rect", rect.is_valid(), "a finite nonempty world rectangle")?;
        let mut grids = Vec::new();
        let mut budget = 2_000_000usize;
        for rule in &self.species {
            let size = f64::from(rule.cell_size);
            let radius = self
                .species
                .iter()
                .filter(|r| r.priority <= rule.priority)
                .map(|r| r.exclusion_radius(rule))
                .fold(0.0, f64::max);
            let halo = (radius / size).ceil() + 2.0;
            let coords =
                [rect.min_x, rect.min_z, rect.max_x, rect.max_z].map(|v| (v / size).floor());
            validation::require(
                "rect",
                coords.iter().all(|v| v.abs() + halo < (1u64 << 50) as f64),
                "representable world grid coordinates",
            )?;
            let [x0, z0, x1, z1] = coords.map(|v| v as i64);
            let h = halo as i64;
            let width = x1 - x0 + 1 + 2 * h;
            let height = z1 - z0 + 1 + 2 * h;
            let count = width
                .checked_mul(height)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n <= budget)
                .ok_or_else(|| {
                    ComponentCodecError::invalid_field(
                        "rect",
                        "at most two million cells including halos",
                    )
                })?;
            budget -= count;
            let mut grid = Grid {
                rule,
                hash: rule.stable_hash(),
                size,
                min: [x0 - h, z0 - h],
                width: width as usize,
                height: height as usize,
                cells: Vec::with_capacity(count),
            };
            for iz in z0 - h..=z1 + h {
                for ix in x0 - h..=x1 + h {
                    grid.cells
                        .push(grid.candidate(self.seed, ix, iz, terrain, water));
                }
            }
            grids.push(grid);
        }
        grids.sort_unstable_by_key(|g| g.hash);
        let mut out = Vec::new();
        for grid in &grids {
            for &c in grid.cells.iter().flatten() {
                let [x, _, z] = c.placement.position;
                if rect.contains([x, z]) && !grids.iter().any(|g| g.blocks(c, grid.rule)) {
                    out.push(c.placement);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/biome_scatter.rs"]
mod tests;
