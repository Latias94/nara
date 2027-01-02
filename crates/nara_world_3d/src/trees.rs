//! Seeded tree geometry in meters, rooted at the local origin with Y up.

mod geometry;
mod impostor;
mod phenology;
#[cfg(all(test, feature = "render"))]
#[path = "../tests/unit/tree_wind.rs"]
mod wind_shader_tests;

pub use geometry::{BranchSkeleton, CanopyCluster, PART_BARK, PART_BLOSSOM, PART_LEAF, TreeBranch};
pub use phenology::{PhenologyCurve, PhenologyState3d};

use std::sync::Arc;
#[cfg(feature = "render")]
use std::sync::OnceLock;

use nara_asset::{
    AddAssetError, Asset, AssetBatch, AssetEvents, AssetProductRef, AssetServer, AssetStates,
    Assets,
    image::{AddressMode, ImageAsset, ImageAssetCreateError, ImageFormat, SamplerDescriptor},
    model::{
        AlphaMode, GlbExportError, GlbExportMaterial, GlbExportMesh, GlbExportSampler,
        GlbExportTexture, Material3dAsset, Material3dAssetError, Material3dDescriptor, MeshAsset,
        MeshAssetError, TextureBinding3d, TextureUvSet, export_scene_to_glb,
    },
};
use nara_core::{AssetId, Color, Vec4};
use nara_ecs::World;
#[cfg(feature = "render")]
use nara_ecs::{ChildOf, Entity, bevy_ecs::world::WorldId};
#[cfg(feature = "render")]
use nara_pbr_shader::{Shader3dAsset, ShaderCompileError};
#[cfg(feature = "render")]
use nara_render_3d::{
    Mesh3d, ShaderMaterial3d, StandardMaterial,
    material::{MaterialBindingError, MaterialBuildError, MaterialParameters},
};
use nara_render_data_3d::{LodGroup3d, LodLevel3d, MaterialInstanceData3d};
#[cfg(feature = "render")]
use nara_render_data_3d::{LodSettings3d, MultiMesh3d, MultiMesh3dInstances, MultiMeshLod3d};
#[cfg(feature = "render")]
use nara_scene::spatial::Transform;
#[cfg(feature = "render")]
use phenology::{TreePhenologyParameters, WIND_BOUNDS_PADDING};

const CANOPY_ALPHA_CUTOFF: f32 = 0.42;

/// Shape and foliage profiles with optional seasonal curves for seeded trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TreeSpecies3d {
    Oak,
    Pine,
    Birch,
    Willow,
    Ash,
    Aspen,
    Yamazakura,
    Momiji,
    Sugi,
}

impl TreeSpecies3d {
    fn is_needle(self) -> bool {
        matches!(self, Self::Pine | Self::Sugi)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TreeParams {
    pub species: TreeSpecies3d,
    pub seed: u64,
    /// Leader height in meters, in `0.5..=128.0`.
    pub height: f32,
    /// Radius at the base in meters, in `0.01..=height / 4`.
    pub trunk_radius: f32,
    /// Fraction of the trunk radius lost from base to tip, in `0.05..=0.98`.
    pub trunk_taper: f32,
    /// Generations of limbs past the trunk, in `1..=3`.
    pub branch_levels: u32,
    /// Number of primary limbs, in `1..=32`.
    pub branch_count: u32,
    /// Angle away from the vertical for primary limbs, in `5..=85` degrees.
    pub branch_angle_deg: f32,
    /// Strength of trunk and limb curvature, in `0.0..=1.0`.
    pub gnarliness: f32,
    /// Relative number of leaf clusters, in `0.01..=1.0`.
    pub canopy_density: f32,
    /// Characteristic cluster radius in meters, in `0.05..=16.0`.
    pub leaf_cluster_size: f32,
    pub bark_color: Color,
    pub leaf_color: Color,
    pub leaf_tip_color: Color,
    /// Optional seasonal coverage and tint. Seasonal leaf tint multiplies the colors baked
    /// into the canopy atlas. With `None`, leaves retain their baked colors in every season.
    pub phenology: Option<PhenologyCurve>,
}

impl TreeParams {
    /// Creates the species' geometry and color defaults. Set `phenology` to enable seasonal keys.
    pub fn from_species(species: TreeSpecies3d, seed: u64) -> Self {
        use TreeSpecies3d::*;
        let oak = Self {
            species,
            seed,
            height: 8.5,
            trunk_radius: 0.48,
            trunk_taper: 0.96,
            branch_levels: 3,
            branch_count: 11,
            branch_angle_deg: 64.0,
            gnarliness: 0.55,
            canopy_density: 0.88,
            leaf_cluster_size: 0.86,
            bark_color: Color::rgb(0.26, 0.112, 0.045),
            leaf_color: Color::rgb(0.048, 0.22, 0.029),
            leaf_tip_color: Color::rgb(0.22, 0.47, 0.059),
            phenology: None,
        };
        match species {
            Oak => oak,
            Pine | Sugi => {
                let pine = Self {
                    height: 12.0,
                    trunk_radius: 0.32,
                    branch_levels: 2,
                    branch_count: 24,
                    branch_angle_deg: 78.0,
                    gnarliness: 0.15,
                    canopy_density: 0.93,
                    leaf_cluster_size: 0.72,
                    bark_color: Color::rgb(0.20, 0.075, 0.033),
                    leaf_color: Color::rgb(0.022, 0.098, 0.041),
                    leaf_tip_color: Color::rgb(0.083, 0.28, 0.12),
                    ..oak
                };
                if species == Sugi {
                    Self {
                        height: 15.2,
                        trunk_radius: 0.39,
                        branch_count: 28,
                        branch_angle_deg: 71.0,
                        leaf_cluster_size: 0.94,
                        ..pine
                    }
                } else {
                    pine
                }
            }
            Ash => Self {
                height: 11.5,
                trunk_radius: 0.37,
                branch_count: 10,
                branch_angle_deg: 43.0,
                gnarliness: 0.28,
                canopy_density: 0.76,
                leaf_cluster_size: 0.92,
                bark_color: Color::rgb(0.20, 0.149, 0.096),
                leaf_color: Color::rgb(0.055, 0.28, 0.03),
                leaf_tip_color: Color::rgb(0.25, 0.50, 0.077),
                ..oak
            },
            Aspen | Birch => Self {
                height: 12.5,
                trunk_radius: 0.21,
                branch_levels: 2,
                branch_count: 13,
                branch_angle_deg: 34.0,
                gnarliness: 0.22,
                canopy_density: 0.70,
                leaf_cluster_size: 0.69,
                bark_color: Color::rgb(0.72, 0.65, 0.49),
                leaf_color: Color::rgb(0.13, 0.32, 0.041),
                leaf_tip_color: Color::rgb(0.44, 0.59, 0.095),
                ..oak
            },
            Yamazakura => Self {
                height: 7.2,
                trunk_radius: 0.38,
                branch_count: 10,
                branch_angle_deg: 68.0,
                gnarliness: 0.72,
                canopy_density: 0.94,
                leaf_cluster_size: 0.80,
                bark_color: Color::rgb(0.24, 0.103, 0.079),
                leaf_color: Color::rgb(0.56, 0.10, 0.22),
                leaf_tip_color: Color::rgb(0.98, 0.59, 0.72),
                ..oak
            },
            Momiji => Self {
                height: 5.9,
                trunk_radius: 0.29,
                branch_angle_deg: 78.0,
                gnarliness: 0.78,
                leaf_cluster_size: 0.76,
                ..oak
            },
            Willow => Self {
                height: 7.8,
                branch_count: 9,
                branch_angle_deg: 75.0,
                leaf_cluster_size: 1.1,
                ..oak
            },
        }
    }

    fn validate(&self) -> Result<(), TreeGenerationError> {
        for (name, value, min, max) in [
            ("height", self.height, 0.5, 128.0),
            ("trunk_radius", self.trunk_radius, 0.01, self.height * 0.25),
            ("trunk_taper", self.trunk_taper, 0.05, 0.98),
            ("branch_levels", self.branch_levels as f32, 1.0, 3.0),
            ("branch_count", self.branch_count as f32, 1.0, 32.0),
            ("branch_angle_deg", self.branch_angle_deg, 5.0, 85.0),
            ("gnarliness", self.gnarliness, 0.0, 1.0),
            ("canopy_density", self.canopy_density, 0.01, 1.0),
            ("leaf_cluster_size", self.leaf_cluster_size, 0.05, 16.0),
        ] {
            if !(min..=max).contains(&value) {
                return Err(TreeGenerationError::InvalidParameter { name, min, max });
            }
        }
        for (name, color) in [
            ("bark_color", self.bark_color),
            ("leaf_color", self.leaf_color),
            ("leaf_tip_color", self.leaf_tip_color),
        ] {
            if !color_vec(color)
                .to_array()
                .iter()
                .all(|v| (0.0..=1.0).contains(v))
            {
                return Err(TreeGenerationError::InvalidParameter {
                    name,
                    min: 0.0,
                    max: 1.0,
                });
            }
        }
        Ok(())
    }

    fn mesh_products(&self) -> [[AssetProductRef; 3]; 2] {
        let shape = [
            self.height,
            self.trunk_radius,
            self.trunk_taper,
            self.branch_angle_deg,
            self.gnarliness,
            self.canopy_density,
            self.leaf_cluster_size,
        ]
        .map(tree_product_bits);
        let source = tree_product_source(&format!(
            "meshes/v1/{:?}/{:016x}/{}/{}/{shape:x?}",
            self.species, self.seed, self.branch_levels, self.branch_count,
        ));
        ["bark", "canopy"].map(|part| {
            std::array::from_fn(|level| {
                AssetProductRef::named(source, &format!("{part}/{level}"))
                    .expect("nonempty LOD name")
            })
        })
    }

    fn image_products(&self) -> [AssetProductRef; 3] {
        let rgb_bits = |color: Color| [color.r, color.g, color.b].map(tree_product_bits);
        let bark = tree_product_source(&format!(
            "bark/v1/{:?}/{:016x}/{:x?}",
            self.species,
            self.seed,
            rgb_bits(self.bark_color),
        ));
        let canopy = tree_product_source(&format!(
            "canopy/v1/{:?}/{:016x}/{:x?}/{:x?}",
            self.species,
            self.seed,
            rgb_bits(self.leaf_color),
            rgb_bits(self.leaf_tip_color),
        ));
        [
            AssetProductRef::primary(bark),
            AssetProductRef::named(bark, "normal").expect("nonempty normal map name"),
            AssetProductRef::primary(canopy),
        ]
    }
}

fn tree_product_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn tree_product_source(name: &str) -> AssetId {
    let namespace = "23bfaaac-fc86-47ce-8ffe-cfd86145544b"
        .parse()
        .expect("tree namespace UUID");
    AssetProductRef::named(namespace, name)
        .and_then(|key| key.product().as_subproduct())
        .and_then(|id| AssetId::try_from_uuid(id).ok())
        .expect("a named v5 product supplies a non-nil tree identity")
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TreeGenerationError {
    #[error("{name} must be finite and in {min}..={max}")]
    InvalidParameter {
        name: &'static str,
        min: f32,
        max: f32,
    },
    #[error("screen coverage must strictly decrease in 0..=1 and produce distinct LOD distances")]
    InvalidScreenCoverage,
    #[error("invalid generated tree mesh: {0}")]
    Mesh(#[from] MeshAssetError),
    #[error(transparent)]
    MeshBuilder(#[from] nara_geometry_gen::GeometryGenError),
    #[error("invalid generated tree material: {0}")]
    Material(#[from] Material3dAssetError),
    #[error("invalid generated tree texture: {0}")]
    Image(#[from] ImageAssetCreateError),
}

/// Separate bark and canopy meshes, ordered from the highest to the lowest detail.
#[derive(Debug, Clone)]
pub struct GeneratedTreeLods {
    pub skeleton: BranchSkeleton,
    /// Combined trunk and seasonal cards for distant shadow casters.
    pub shadow_proxy: Option<Arc<MeshAsset>>,
    bark_shadow_proxy: Arc<MeshAsset>,
    canopy_shadow_proxy: Arc<MeshAsset>,
    phenology: PhenologyCurve,
    #[cfg(feature = "render")]
    seasonal_material: OnceLock<ShaderMaterial3d>,
    bark: [Arc<MeshAsset>; 3],
    canopy: [Arc<MeshAsset>; 3],
    bark_material: Arc<Material3dAsset>,
    canopy_material: Arc<Material3dAsset>,
    pub bark_albedo: Arc<ImageAsset>,
    pub bark_normal: Arc<ImageAsset>,
    pub canopy_albedo: Arc<ImageAsset>,
    mesh_products: [[AssetProductRef; 3]; 2],
    image_products: [AssetProductRef; 3],
    radius: f32,
    height: f32,
    #[cfg(all(feature = "physics", feature = "render"))]
    trunk_radius: f32,
}

impl GeneratedTreeLods {
    /// Returns the curve used by the stock tree material, including the default year-round curve.
    pub fn phenology(&self) -> &PhenologyCurve {
        &self.phenology
    }

    /// Returns the bark meshes from highest to lowest detail.
    pub fn bark(&self) -> &[Arc<MeshAsset>; 3] {
        &self.bark
    }

    /// Returns the canopy meshes from highest to lowest detail.
    pub fn canopy(&self) -> &[Arc<MeshAsset>; 3] {
        &self.canopy
    }

    /// Returns the opaque trunk proxy mesh used for distant directional shadows.
    pub fn bark_shadow_proxy(&self) -> &Arc<MeshAsset> {
        &self.bark_shadow_proxy
    }

    /// Returns the masked crown proxy mesh used for distant directional shadows.
    pub fn canopy_shadow_proxy(&self) -> &Arc<MeshAsset> {
        &self.canopy_shadow_proxy
    }

    pub fn bark_material_asset(&self) -> &Material3dAsset {
        &self.bark_material
    }

    pub fn canopy_material_asset(&self) -> &Material3dAsset {
        &self.canopy_material
    }

    /// Shares the generated bark material with a render entity.
    #[cfg(feature = "render")]
    pub fn bark_material(&self) -> StandardMaterial {
        StandardMaterial::from_asset(Arc::clone(&self.bark_material))
    }

    /// Shares the generated canopy material with a render entity.
    #[cfg(feature = "render")]
    pub fn canopy_material(&self) -> StandardMaterial {
        StandardMaterial::from_asset(Arc::clone(&self.canopy_material))
    }

    /// Exports the highest-detail meshes and their PBR materials with embedded PNGs.
    pub fn export_glb(&self) -> Result<Vec<u8>, GlbExportError> {
        export_scene_to_glb(&[
            tree_glb_mesh(
                "Bark",
                &self.bark[0],
                self.bark_material_asset(),
                &self.bark_albedo,
                GlbExportSampler::REPEAT_TRILINEAR,
                Some((&self.bark_normal, GlbExportSampler::REPEAT_TRILINEAR)),
            )?,
            tree_glb_mesh(
                "Canopy",
                &self.canopy[0],
                self.canopy_material_asset(),
                &self.canopy_albedo,
                GlbExportSampler::CLAMP_TRILINEAR,
                None,
            )?,
        ])
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn export_glb_to_path(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), GlbExportError> {
        nara_asset::model::write_glb_file(path, &self.export_glb()?)
    }

    /// Prepares only the six mesh products for use with custom materials that supply their own
    /// textures. For the generated stock materials, call [`Self::register_lod_assets`]
    /// instead so both the mesh LODs and procedural bark/canopy textures are registered.
    pub fn register_lod_meshes(&self, world: &mut World) -> Result<(), AddAssetError> {
        let mut batch = TreeProductBatch::new(world)?;
        for (product, mesh) in self
            .mesh_products
            .into_iter()
            .flatten()
            .zip(self.bark.iter().chain(&self.canopy))
        {
            batch.stage_missing(world, product, || mesh.as_ref().clone())?;
        }
        batch.commit(world)
    }

    /// Registers the mesh LODs and the textures referenced by both stock materials.
    pub fn register_lod_assets(&self, world: &mut World) -> Result<(), AddAssetError> {
        let mut batch = TreeProductBatch::new(world)?;
        for (product, mesh) in self
            .mesh_products
            .into_iter()
            .flatten()
            .zip(self.bark.iter().chain(&self.canopy))
        {
            batch.stage_missing(world, product, || mesh.as_ref().clone())?;
        }
        for (product, image) in self.image_products.into_iter().zip([
            &self.bark_albedo,
            &self.bark_normal,
            &self.canopy_albedo,
        ]) {
            batch.stage_missing(world, product, || image.as_ref().clone())?;
        }
        batch.commit(world)
    }

    /// Returns the shared wind and seasonal material hook for both bark and canopy.
    #[cfg(feature = "render")]
    pub fn wind_sway_material(&self) -> Result<ShaderMaterial3d, MaterialBuildError> {
        let material = if let Some(material) = self.seasonal_material.get() {
            material
        } else {
            let shader = ProceduralTree3d::wind_sway_shader()?;
            let parameters = TreePhenologyParameters::from(self.phenology);
            let material = ShaderMaterial3d::from_cooked_parameters(&shader, &parameters)?;
            self.seasonal_material.get_or_init(|| material)
        };
        Ok(material.clone())
    }

    /// Uses phase in radians and sway/flutter amplitudes in world meters. Apply the same data
    /// to both parts of a tree. Non-finite inputs fall back to zero, phase wraps to `[0, 2π)`, and
    /// amplitudes are limited to 1.5 m of sway and 0.25 m of flutter.
    pub fn wind_sway_instance(
        &self,
        phase_offset: f32,
        sway_amplitude: f32,
        flutter_amplitude: f32,
    ) -> MaterialInstanceData3d {
        let phase = if phase_offset.is_finite() {
            f64::from(phase_offset).rem_euclid(std::f64::consts::TAU) as f32
        } else {
            0.0
        };
        let sway = if sway_amplitude.is_finite() {
            sway_amplitude.clamp(0.0, 1.5)
        } else {
            0.0
        };
        let flutter = if flutter_amplitude.is_finite() {
            flutter_amplitude.clamp(0.0, 0.25)
        } else {
            0.0
        };
        MaterialInstanceData3d(Vec4::new(phase, sway, flutter, self.height))
    }

    /// Converts strictly descending fractions in `0..=1` to the stock LOD distance bands.
    /// The conversion estimates coverage using the tree's bounding radius and a 90° vertical FOV.
    /// A zero final fraction keeps the far mesh visible at any distance. Use the returned groups
    /// on the bark and canopy entities with their respective materials and LOD 0 meshes.
    pub fn to_lod_groups(
        &self,
        screen_coverage: [f32; 3],
    ) -> Result<(LodGroup3d, LodGroup3d), TreeGenerationError> {
        let [near, middle, far] = screen_coverage;
        if !(near <= 1.0 && near > middle && middle > far && far >= 0.0) {
            return Err(TreeGenerationError::InvalidScreenCoverage);
        }
        let cutoffs =
            screen_coverage.map(|fraction| (fraction > 0.0).then(|| self.radius / fraction));
        let [near, middle, far] = cutoffs.map(|distance| distance.unwrap_or(f32::INFINITY));
        if !cutoffs.into_iter().flatten().all(f32::is_finite) || near >= middle || middle >= far {
            return Err(TreeGenerationError::InvalidScreenCoverage);
        }
        let default_hysteresis = (near * 0.05).min((middle - near) * 0.25).max(0.0);
        let [bark, canopy] = self.mesh_products.map(|products| LodGroup3d {
            levels: products
                .into_iter()
                .zip(cutoffs)
                .map(|(mesh, max_distance)| LodLevel3d {
                    max_distance,
                    mesh: mesh.into(),
                    material: None,
                })
                .collect(),
            hysteresis: default_hysteresis,
        });
        Ok((bark, canopy))
    }
}

pub struct ProceduralTree3d {
    lods: GeneratedTreeLods,
}

/// The shared tree or grove transform and its separately rendered bark and canopy.
#[cfg(feature = "render")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProceduralTreeInstance3d {
    pub root: Entity,
    pub bark: Entity,
    pub canopy: Entity,
}

/// Per-instance overrides for the stock three-LOD tree.
#[cfg(feature = "render")]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TreeSpawnOptions {
    /// Wind phase in radians. Defaults to zero.
    pub wind_phase: Option<f32>,
    /// Sway amplitude in meters. Defaults to 0.18.
    pub wind_amplitude: Option<f32>,
    /// Leaf flutter amplitude in meters. Defaults to 0.065.
    pub wind_flutter: Option<f32>,
    /// Descending coverage fractions. Defaults to `[0.13, 0.041, 0.0]`.
    pub lod_coverages: Option<[f32; 3]>,
    /// World-space LOD hysteresis deadband in meters. Defaults to ~5% of the near cutoff; set `Some(0.0)` to opt out.
    pub lod_hysteresis: Option<f32>,
    /// World-space screen-door LOD cross-fade width in meters. Defaults to ~10% of the near cutoff; set `Some(0.0)` to opt out.
    pub lod_transition_width: Option<f32>,
    /// Adds a static cylinder around the lower trunk. Requires the `physics` feature.
    pub trunk_collider: bool,
}

/// Tree assets registered in one world. Reuse this to spawn individual trees or an instanced grove.
#[cfg(feature = "render")]
pub struct PreparedTreeAssets<'a> {
    world: WorldId,
    lods: &'a GeneratedTreeLods,
    default_lods: (LodGroup3d, LodGroup3d),
    wind_hook: ShaderMaterial3d,
    impostor: OnceLock<nara_render_data_3d::OctahedralImpostorAtlas>,
}

#[cfg(feature = "render")]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TreeSpawnError {
    #[error("spawning a procedural tree requires the AssetPlugin")]
    MissingAssetServer,
    #[error(transparent)]
    Impostor(#[from] nara_render_data_3d::ImpostorBakeError),
    #[error(transparent)]
    ImpostorShader(#[from] nara_pbr_shader::Shader3dAssetError),
    #[error("tree draw entity {0} no longer exists")]
    MissingDrawEntity(Entity),
    #[error("tree draw entity {0} is missing ShaderMaterial3d")]
    MissingDrawMaterial(Entity),
    #[error(transparent)]
    MaterialBinding(#[from] MaterialBindingError),
    #[error("tree assets are registered in a different world")]
    WrongWorld,
    #[error("grove LOD distances must be finite, positive and strictly increasing")]
    InvalidGroveLodDistances,
    #[cfg(not(feature = "physics"))]
    #[error("trunk colliders require the nara_world_3d physics feature")]
    MissingPhysicsFeature,
    #[cfg(feature = "physics")]
    #[error("a trunk collider requires positive finite dimensions after scaling")]
    InvalidTrunkCollider,
    #[error(transparent)]
    Generation(#[from] TreeGenerationError),
    #[error(transparent)]
    Publish(#[from] AddAssetError),
    #[error(transparent)]
    WindShader(#[from] MaterialBuildError),
}

/// Generates and spawns a tree with stock materials, wind sway, and three LODs.
#[cfg(feature = "render")]
pub fn spawn_procedural_tree(
    world: &mut World,
    params: &TreeParams,
    transform: Transform,
) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
    ProceduralTree3d::new(params)?.spawn(world, transform)
}

impl ProceduralTree3d {
    pub fn new(params: &TreeParams) -> Result<Self, TreeGenerationError> {
        Ok(Self {
            lods: Self::generate(params)?,
        })
    }

    pub fn lods(&self) -> &GeneratedTreeLods {
        &self.lods
    }

    /// Spawns another tree from the same generated meshes and material assets.
    #[cfg(feature = "render")]
    pub fn spawn(
        &self,
        world: &mut World,
        transform: Transform,
    ) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
        self.spawn_with_options(world, transform, TreeSpawnOptions::default())
    }

    /// Spawns a tree with per-instance wind, LOD, and collision settings.
    #[cfg(feature = "render")]
    pub fn spawn_with_options(
        &self,
        world: &mut World,
        transform: Transform,
        options: TreeSpawnOptions,
    ) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
        self.prepare(world)?.spawn(world, transform, options)
    }

    /// Registers the bark, canopy, and their LOD products once in the destination world.
    #[cfg(feature = "render")]
    pub fn prepare(&self, world: &mut World) -> Result<PreparedTreeAssets<'_>, TreeSpawnError> {
        if !world.contains_resource::<AssetServer>() {
            return Err(TreeSpawnError::MissingAssetServer);
        }
        let lods = &self.lods;
        let default_lods = lods.to_lod_groups([0.13, 0.041, 0.0])?;
        let wind_hook = lods.wind_sway_material()?;
        lods.register_lod_assets(world)?;
        Ok(PreparedTreeAssets {
            world: world.id(),
            lods,
            default_lods,
            wind_hook,
            impostor: OnceLock::new(),
        })
    }

    /// Updates climate keys on the existing draw entities. World climate weights are read on the GPU.
    #[cfg(feature = "render")]
    pub fn set_phenology(
        instance: ProceduralTreeInstance3d,
        world: &mut World,
        curve: PhenologyCurve,
    ) -> Result<(), TreeSpawnError> {
        let material = |entity| {
            let draw = world
                .get_entity(entity)
                .map_err(|_| TreeSpawnError::MissingDrawEntity(entity))?;
            draw.get::<ShaderMaterial3d>()
                .cloned()
                .ok_or(TreeSpawnError::MissingDrawMaterial(entity))
        };
        let mut bark = material(instance.bark)?;
        let mut canopy = material(instance.canopy)?;
        let parameters = TreePhenologyParameters::from(curve);
        bark.set_parameters(&parameters)?;
        canopy.set_parameters(&parameters)?;
        impostor::runtime::set_phenology(world, instance.canopy, curve)?;
        world.entity_mut(instance.bark).insert(bark);
        world.entity_mut(instance.canopy).insert(canopy);
        Ok(())
    }

    pub fn export_glb(&self) -> Result<Vec<u8>, GlbExportError> {
        self.lods.export_glb()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn export_glb_to_path(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), GlbExportError> {
        self.lods.export_glb_to_path(path)
    }

    /// Returns the build-time validated tree wind and seasonal hooks.
    #[cfg(feature = "render")]
    pub fn wind_sway_shader() -> Result<Arc<Shader3dAsset>, ShaderCompileError> {
        use nara_pbr_shader::{
            BuiltinMaterial3d, Material3dBinding, Material3dBindingKind::*, Material3dHooks,
            Material3dOptions, Material3dViewResources, MaterialLayoutTier::*,
        };

        const WIND: BuiltinMaterial3d = include!(concat!(env!("OUT_DIR"), "/tree_wind.rs"));
        static SHADER: OnceLock<Arc<Shader3dAsset>> = OnceLock::new();
        Ok(Arc::clone(SHADER.get_or_init(|| {
            let layout = TreePhenologyParameters::parameter_layout().expect("tree uniform layout");
            Arc::new(Shader3dAsset::from_compiled(WIND.into_compiled(layout)))
        })))
    }

    pub fn generate(params: &TreeParams) -> Result<GeneratedTreeLods, TreeGenerationError> {
        params.validate()?;
        let [near, middle, far] = geometry::Detail::LEVELS;
        let skeleton = geometry::grow(params);
        let build_lod = |detail| -> Result<_, TreeGenerationError> {
            let (bark, canopy) = geometry::build(params, &skeleton, detail)?;
            Ok((bark, canopy.build()?))
        };
        let (bark0, canopy0) = build_lod(near)?;
        let (bark1, canopy1) = build_lod(middle)?;
        let (bark2, canopy2) = build_lod(far)?;
        let (trunk, crown) = geometry::build(params, &skeleton, geometry::Detail::SHADOW)?;
        let crown_built = crown.build_with_material_groups()?;
        let mut proxy = nara_geometry_gen::MeshBuilder3d::new();
        proxy.add_mesh(&trunk, nara_core::Affine3A::IDENTITY, PART_BARK)?;
        proxy.add_mesh_groups(&crown_built.mesh, nara_core::Affine3A::IDENTITY, |slot| {
            crown_built.material_groups[slot]
        })?;
        let bark_shadow_proxy = Arc::new(trunk);
        let canopy_shadow_proxy = Arc::new(crown_built.mesh);
        let radius = (bark0.bounds().max().max(canopy0.bounds().max())
            - bark0.bounds().min().min(canopy0.bounds().min()))
        .length()
            * 0.5;
        let image_products @ [bark_color, normal, canopy_color] = params.image_products();
        let [bark_albedo, bark_normal, canopy_albedo] = geometry::textures(params)?.map(Arc::new);
        let bark_material = Material3dAsset::new(Material3dDescriptor {
            roughness: 0.93,
            use_vertex_colors: true,
            base_color_texture: Some(tree_texture(bark_color, AddressMode::Repeat)),
            normal_texture: Some(tree_texture(normal, AddressMode::Repeat)),
            ..Default::default()
        })?;
        let canopy_material = Material3dAsset::new(Material3dDescriptor {
            roughness: 0.72,
            use_vertex_colors: true,
            alpha_mode: AlphaMode::Mask {
                cutoff: CANOPY_ALPHA_CUTOFF,
            },
            double_sided: true,
            base_color_texture: Some(tree_texture(canopy_color, AddressMode::ClampToEdge)),
            ..Default::default()
        })?;
        Ok(GeneratedTreeLods {
            skeleton,
            shadow_proxy: Some(Arc::new(proxy.build()?)),
            bark_shadow_proxy,
            canopy_shadow_proxy,
            phenology: params.phenology.unwrap_or_default(),
            #[cfg(feature = "render")]
            seasonal_material: OnceLock::new(),
            bark: [bark0, bark1, bark2].map(Arc::new),
            canopy: [canopy0, canopy1, canopy2].map(Arc::new),
            bark_material: Arc::new(bark_material),
            canopy_material: Arc::new(canopy_material),
            bark_albedo,
            bark_normal,
            canopy_albedo,
            mesh_products: params.mesh_products(),
            image_products,
            radius,
            height: params.height,
            #[cfg(all(feature = "physics", feature = "render"))]
            trunk_radius: params.trunk_radius,
        })
    }
}

#[cfg(feature = "render")]
impl PreparedTreeAssets<'_> {
    /// Spawns an instance sharing the registered products and material hooks.
    pub fn spawn(
        &self,
        world: &mut World,
        transform: Transform,
        options: TreeSpawnOptions,
    ) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
        if world.id() != self.world {
            return Err(TreeSpawnError::WrongWorld);
        }
        let lods = self.lods;
        let (mut bark_lods, mut canopy_lods) = match options.lod_coverages {
            Some(coverages) => lods.to_lod_groups(coverages)?,
            None => self.default_lods.clone(),
        };
        if let Some(hysteresis) = options.lod_hysteresis {
            let hysteresis = if hysteresis.is_finite() {
                hysteresis.max(0.0)
            } else {
                0.0
            };
            bark_lods.hysteresis = hysteresis;
            canopy_lods.hysteresis = hysteresis;
        }
        let near_cutoff = bark_lods
            .levels
            .first()
            .and_then(|level| level.max_distance)
            .unwrap_or(0.0);
        let mid_cutoff = bark_lods
            .levels
            .get(1)
            .and_then(|level| level.max_distance)
            .unwrap_or(f32::INFINITY);
        let default_transition_width = (near_cutoff * 0.10)
            .min((mid_cutoff - near_cutoff) * 0.5)
            .max(0.0);
        let transition_width = match options.lod_transition_width {
            Some(width) if width.is_finite() => width.max(0.0),
            Some(_) => 0.0,
            None => default_transition_width,
        };
        let lod_settings = LodSettings3d {
            transition_width,
            ..Default::default()
        };
        let wind = lods.wind_sway_instance(
            options.wind_phase.unwrap_or(0.0),
            options.wind_amplitude.unwrap_or(0.18),
            options.wind_flutter.unwrap_or(0.065),
        );
        #[cfg(not(feature = "physics"))]
        if options.trunk_collider {
            return Err(TreeSpawnError::MissingPhysicsFeature);
        }
        #[cfg(feature = "physics")]
        let collider = options
            .trunk_collider
            .then(|| self.trunk_collider(transform))
            .transpose()?;

        let root = world.spawn(transform).id();
        #[cfg(feature = "physics")]
        if let Some(collider) = collider {
            world.entity_mut(root).insert(collider);
        }
        let bark = world
            .spawn((
                ChildOf(root),
                Mesh3d::from(Arc::clone(&lods.bark[0])),
                lods.bark_material(),
                bark_lods,
                lod_settings,
                self.wind_hook.clone(),
                wind,
            ))
            .id();
        let canopy = world
            .spawn((
                ChildOf(root),
                Mesh3d::from(Arc::clone(&lods.canopy[0])),
                lods.canopy_material(),
                canopy_lods,
                lod_settings,
                self.wind_hook.clone(),
                wind,
            ))
            .id();
        Ok(ProceduralTreeInstance3d { root, bark, canopy })
    }

    /// Spawns one instanced bark batch and one canopy batch under a shared local transform.
    /// The two distances start the middle and far LOD bands, in world meters. To animate a
    /// record, set its `custom` data with [`GeneratedTreeLods::wind_sway_instance`].
    pub fn spawn_grove(
        &self,
        world: &mut World,
        instances: MultiMesh3dInstances,
        lod_distances: [f32; 2],
    ) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
        if world.id() != self.world {
            return Err(TreeSpawnError::WrongWorld);
        }
        let [middle, far] = lod_distances;
        if !(middle > 0.0 && far > middle && far.is_finite()) {
            return Err(TreeSpawnError::InvalidGroveLodDistances);
        }
        let default_hysteresis = (middle * 0.05).min((far - middle) * 0.25).max(0.0);
        let default_transition_width = (middle * 0.12).min((far - middle) * 0.5).max(0.0);
        let batch = |meshes: &[Arc<MeshAsset>; 3], shadow_proxy: &Arc<MeshAsset>, instances| {
            let [near, middle, far] = meshes;
            let mut batch = MultiMesh3d::from_mesh(Arc::clone(near), instances);
            batch.lods = [middle, far]
                .into_iter()
                .zip(lod_distances)
                .map(|(mesh, min_distance)| MultiMeshLod3d {
                    material: None,
                    mesh: Arc::clone(mesh).into(),
                    min_distance,
                    max_screen_fraction: None,
                })
                .collect();
            batch.lod_hysteresis = default_hysteresis;
            batch.lod_transition_width = default_transition_width;
            batch.shadow_proxy = Some(Arc::clone(shadow_proxy).into());
            batch.displacement_margin = WIND_BOUNDS_PADDING;
            batch
        };
        let root = world.spawn(Transform::IDENTITY).id();
        let bark = world
            .spawn((
                ChildOf(root),
                nara_render_data_3d::ShadowMobility3d::anchored_displacement(WIND_BOUNDS_PADDING),
                batch(
                    self.lods.bark(),
                    self.lods.bark_shadow_proxy(),
                    instances.clone(),
                ),
                self.lods.bark_material(),
                self.wind_hook.clone(),
            ))
            .id();
        let canopy = world
            .spawn((
                ChildOf(root),
                nara_render_data_3d::ShadowMobility3d::anchored_displacement(WIND_BOUNDS_PADDING),
                batch(
                    self.lods.canopy(),
                    self.lods.canopy_shadow_proxy(),
                    instances,
                ),
                self.lods.canopy_material(),
                self.wind_hook.clone(),
            ))
            .id();
        Ok(ProceduralTreeInstance3d { root, bark, canopy })
    }

    #[cfg(feature = "physics")]
    fn trunk_collider(
        &self,
        transform: Transform,
    ) -> Result<(nara_physics3d::Collider3d, nara_physics3d::ColliderOffset3d), TreeSpawnError>
    {
        use nara_core::{Quat, Vec3};
        use nara_physics3d::{Collider3d, ColliderOffset3d, PhysicsPose3d};

        let center = self.lods.height * 0.225 * transform.scale.y;
        let radius = self.lods.trunk_radius * transform.scale.x.abs().max(transform.scale.z.abs());
        if !transform.scale.is_finite()
            || !center.is_finite()
            || center == 0.0
            || !radius.is_finite()
            || radius <= 0.0
        {
            return Err(TreeSpawnError::InvalidTrunkCollider);
        }
        Ok((
            Collider3d::CylinderY {
                half_height: center.abs(),
                radius,
            },
            ColliderOffset3d(PhysicsPose3d::new(Vec3::Y * center, Quat::IDENTITY)),
        ))
    }
}

fn color_vec(color: Color) -> Vec4 {
    Vec4::new(color.r, color.g, color.b, color.a)
}

type BareProductInsert = Box<dyn FnOnce(&mut World) -> Result<(), AddAssetError>>;

/// Atomically publishes procedural tree products through [`AssetBatch`] when [`AssetStates`]
/// is installed (all `AssetPlugin` apps), and falls back to direct store insertion in bare
/// `AssetServer`-only unit-test worlds without replacing `world`'s [`AssetServer`].
pub(super) struct TreeProductBatch {
    managed_server: Option<AssetServer>,
    seen: std::collections::HashSet<AssetProductRef>,
    batch: AssetBatch,
    staged: usize,
    bare_inserts: Vec<BareProductInsert>,
}

impl TreeProductBatch {
    pub(super) fn new(world: &World) -> Result<Self, AddAssetError> {
        let Some(server) = world.get_resource::<AssetServer>() else {
            return Err(AddAssetError::MissingAssetPlugin);
        };
        let managed = world.contains_resource::<AssetStates>();
        Ok(Self {
            managed_server: managed.then(|| server.clone()),
            seen: std::collections::HashSet::new(),
            batch: AssetBatch::default(),
            staged: 0,
            bare_inserts: Vec::new(),
        })
    }

    pub(super) fn stage_missing<T: Asset>(
        &mut self,
        world: &World,
        product: AssetProductRef,
        make: impl FnOnce() -> T,
    ) -> Result<(), AddAssetError> {
        if let Some(server) = self.managed_server.as_mut() {
            server.validate_product_type::<T>(product)?;
            if !self.seen.insert(product) {
                return Ok(());
            }
            let handle = server.reserve_product::<T>(product)?;
            let already_published = world
                .get_resource::<Assets<T>>()
                .filter(|assets| assets.get(handle).is_some())
                .and_then(|assets| {
                    let slot = assets.slot_revision_by_id(handle.id());
                    world
                        .resource::<AssetStates>()
                        .state(handle.id())?
                        .published_value_for::<T>(slot)
                })
                .is_some();
            if !already_published {
                self.batch.stage(handle, Some(make()));
                self.staged += 1;
            }
        } else {
            let server = world.resource::<AssetServer>();
            server.validate_product_type::<T>(product)?;
            if !self.seen.insert(product) {
                return Ok(());
            }
            let present = server
                .get_product_handle::<T>(product)
                .is_some_and(|handle| {
                    world
                        .get_resource::<Assets<T>>()
                        .is_some_and(|assets| assets.get(handle).is_some())
                });
            if !present {
                let value = make();
                self.bare_inserts.push(Box::new(move |world| {
                    let handle = world
                        .resource_mut::<AssetServer>()
                        .reserve_product::<T>(product)?;
                    world.init_resource::<Assets<T>>();
                    let mut assets = world.resource_mut::<Assets<T>>();
                    if assets.get(handle).is_none() {
                        assets.insert(handle, value);
                    }
                    Ok(())
                }));
            }
        }
        Ok(())
    }

    pub(super) fn commit(self, world: &mut World) -> Result<(), AddAssetError> {
        if self.managed_server.is_some() {
            if self.staged > 0 {
                world.init_resource::<AssetEvents>();
                self.batch.commit(world)?;
            }
        } else {
            for apply in self.bare_inserts {
                apply(world)?;
            }
        }
        Ok(())
    }
}

fn tree_texture(image: AssetProductRef, address: AddressMode) -> TextureBinding3d {
    TextureBinding3d {
        texture: image.into(),
        uv_set: TextureUvSet::Uv0,
        uv_transform: Default::default(),
        sampler: SamplerDescriptor {
            address_mode_u: address,
            address_mode_v: address,
            ..Default::default()
        },
    }
}

fn tree_glb_mesh<'a>(
    name: &'a str,
    mesh: &'a MeshAsset,
    material: &Material3dAsset,
    albedo: &'a ImageAsset,
    albedo_sampler: GlbExportSampler,
    normal: Option<(&'a ImageAsset, GlbExportSampler)>,
) -> Result<GlbExportMesh<'a>, GlbExportError> {
    let descriptor = material.descriptor();
    if albedo.format() != ImageFormat::Rgba8 {
        return Err(GlbExportError::InvalidImage);
    }
    let extent = albedo.extent();
    let (normal_texture, normal_sampler) = match normal {
        Some((image, sampler)) => {
            if image.format() != ImageFormat::Rgba8 {
                return Err(GlbExportError::InvalidImage);
            }
            let normal_extent = image.extent();
            (
                Some(GlbExportTexture::Rgba8 {
                    width: normal_extent.width,
                    height: normal_extent.height,
                    pixels: image.pixels(),
                }),
                Some(sampler),
            )
        }
        None => (None, None),
    };
    Ok(GlbExportMesh {
        name,
        mesh,
        material: GlbExportMaterial {
            name,
            base_color: descriptor.base_color,
            roughness: descriptor.roughness,
            metallic: descriptor.metallic,
            double_sided: descriptor.double_sided,
            alpha_mode: descriptor.alpha_mode,
            base_color_texture: Some(GlbExportTexture::Rgba8 {
                width: extent.width,
                height: extent.height,
                pixels: albedo.pixels(),
            }),
            base_color_sampler: Some(albedo_sampler),
            normal_texture,
            normal_scale: descriptor.normal_scale,
            normal_sampler,
        },
    })
}

#[cfg(all(test, feature = "render"))]
#[test]
fn missing_canopy_keeps_phenology_update_atomic() {
    let mut world = World::new();
    let tree = ProceduralTree3d::new(&TreeParams::from_species(TreeSpecies3d::Oak, 12)).unwrap();
    let bark_material = tree.lods.wind_sway_material().unwrap();
    let generation = bark_material.material_gen();
    let root = world.spawn_empty().id();
    let bark = world.spawn(bark_material).id();
    let canopy = world.spawn_empty().id();
    let instance = ProceduralTreeInstance3d { root, bark, canopy };
    let update = |world: &mut World| {
        ProceduralTree3d::set_phenology(instance, world, TreeSpecies3d::Pine.phenology())
    };
    assert!(
        matches!(update(&mut world), Err(TreeSpawnError::MissingDrawMaterial(entity)) if entity == canopy)
    );
    world.despawn(canopy);
    assert!(
        matches!(update(&mut world), Err(TreeSpawnError::MissingDrawEntity(entity)) if entity == canopy)
    );
    assert_eq!(
        world.get::<ShaderMaterial3d>(bark).unwrap().material_gen(),
        generation
    );
}
