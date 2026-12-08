//! Seeded tree geometry in meters, rooted at the local origin with Y up.

mod geometry;

use std::sync::Arc;

use nara_asset::{
    AssetError, AssetProductRef, AssetServer, Assets,
    model::{
        GlbExportError, GlbExportMaterial, GlbExportMesh, Material3dAsset, Material3dAssetError,
        Material3dDescriptor, MeshAsset, MeshAssetError, export_scene_to_glb,
    },
};
use nara_core::{AssetId, Color, Vec4};
use nara_render_3d::{LodGroup3d, LodLevel3d, StandardMaterial};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TreePreset {
    Oak,
    Pine,
    Ash,
    Aspen,
    Sakura,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TreeParams {
    pub preset: TreePreset,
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
}

impl TreeParams {
    pub fn from_preset(preset: TreePreset, seed: u64) -> Self {
        let oak = Self {
            preset,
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
        };
        match preset {
            TreePreset::Oak => oak,
            TreePreset::Pine => Self {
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
            },
            TreePreset::Ash => Self {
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
            TreePreset::Aspen => Self {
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
            TreePreset::Sakura => Self {
                height: 6.6,
                trunk_radius: 0.38,
                branch_count: 10,
                branch_angle_deg: 73.0,
                gnarliness: 0.72,
                canopy_density: 0.94,
                leaf_cluster_size: 0.80,
                bark_color: Color::rgb(0.24, 0.103, 0.079),
                leaf_color: Color::rgb(0.56, 0.10, 0.22),
                leaf_tip_color: Color::rgb(0.98, 0.59, 0.72),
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
        let namespace: AssetId = "23bfaaac-fc86-47ce-8ffe-cfd86145544b"
            .parse()
            .expect("tree namespace UUID");
        let shape = [
            self.height,
            self.trunk_radius,
            self.trunk_taper,
            self.branch_angle_deg,
            self.gnarliness,
            self.canopy_density,
            self.leaf_cluster_size,
        ]
        .map(f32::to_bits);
        let leaf = color_vec(self.leaf_color).to_array().map(f32::to_bits);
        let tip = color_vec(self.leaf_tip_color).to_array().map(f32::to_bits);
        let name = format!(
            "v1/{:?}/{:016x}/{}/{}/{shape:x?}/{leaf:x?}/{tip:x?}",
            self.preset, self.seed, self.branch_levels, self.branch_count,
        );
        let source = AssetProductRef::named(namespace, &name)
            .and_then(|key| key.product().as_subproduct())
            .and_then(|id| AssetId::try_from_uuid(id).ok())
            .expect("a named v5 product supplies a non-nil tree identity");
        ["bark", "canopy"].map(|part| {
            std::array::from_fn(|level| {
                AssetProductRef::named(source, &format!("{part}/{level}"))
                    .expect("nonempty LOD name")
            })
        })
    }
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
    #[error("invalid generated tree material: {0}")]
    Material(#[from] Material3dAssetError),
}

/// Separate bark and canopy meshes, ordered from the highest to the lowest detail.
#[derive(Debug, Clone)]
pub struct GeneratedTreeLods {
    pub bark: [Arc<MeshAsset>; 3],
    pub canopy: [Arc<MeshAsset>; 3],
    pub bark_material: StandardMaterial,
    pub canopy_material: StandardMaterial,
    products: [[AssetProductRef; 3]; 2],
    radius: f32,
}

impl GeneratedTreeLods {
    /// Exports the highest-detail bark and canopy with their runtime PBR factors.
    pub fn export_glb(&self) -> Result<Vec<u8>, GlbExportError> {
        export_scene_to_glb(&[
            tree_glb_mesh("Bark", &self.bark[0], &self.bark_material),
            tree_glb_mesh("Canopy", &self.canopy[0], &self.canopy_material),
        ])
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn export_glb_to_path(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), GlbExportError> {
        nara_asset::model::write_glb_file(path, &self.export_glb()?)
    }

    /// Prepares the six mesh products for use with the stock renderer's authored LOD groups.
    /// Call this with the game's `AssetServer` and `Assets<MeshAsset>` before spawning the groups.
    pub fn register_lod_meshes(
        &self,
        server: &mut AssetServer,
        meshes: &mut Assets<MeshAsset>,
    ) -> Result<(), AssetError> {
        let products = self.products.into_iter().flatten();
        for product in products.clone() {
            server.validate_product_type::<MeshAsset>(product)?;
        }
        let handles = products
            .map(|product| server.reserve_product(product))
            .collect::<Result<Vec<_>, _>>()?;
        for (handle, mesh) in handles
            .into_iter()
            .zip(self.bark.iter().chain(&self.canopy))
        {
            if meshes.get(handle).is_none() {
                meshes.insert(handle, mesh.as_ref().clone());
            }
        }
        Ok(())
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
        let [bark, canopy] = self.products.map(|products| LodGroup3d {
            levels: products
                .into_iter()
                .zip(cutoffs)
                .map(|(mesh, max_distance)| LodLevel3d {
                    max_distance,
                    mesh,
                    material: None,
                })
                .collect(),
            hysteresis: 0.0,
        });
        Ok((bark, canopy))
    }
}

pub struct ProceduralTree3d {
    lods: GeneratedTreeLods,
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

    pub fn generate(params: &TreeParams) -> Result<GeneratedTreeLods, TreeGenerationError> {
        params.validate()?;
        let leaf = color_vec(params.leaf_color);
        let tip = color_vec(params.leaf_tip_color);
        // Keep the material factor and all vertex color components in the PBR unit interval.
        let canopy_color = leaf.max(tip);
        let color_scale = canopy_color.max(Vec4::splat(f32::MIN_POSITIVE));
        let [near, middle, far] = geometry::Detail::LEVELS;
        let (bark0, canopy0) =
            geometry::build(params, near, leaf / color_scale, tip / color_scale)?;
        let (bark1, canopy1) =
            geometry::build(params, middle, leaf / color_scale, tip / color_scale)?;
        let (bark2, canopy2) = geometry::build(params, far, leaf / color_scale, tip / color_scale)?;
        let radius = (bark0.bounds().max().max(canopy0.bounds().max())
            - bark0.bounds().min().min(canopy0.bounds().min()))
        .length()
            * 0.5;
        Ok(GeneratedTreeLods {
            bark: [bark0, bark1, bark2].map(Arc::new),
            canopy: [canopy0, canopy1, canopy2].map(Arc::new),
            bark_material: tree_material(params.bark_color, 0.93)?,
            canopy_material: tree_material(
                Color::rgba(
                    canopy_color.x,
                    canopy_color.y,
                    canopy_color.z,
                    canopy_color.w,
                ),
                0.76,
            )?,
            products: params.mesh_products(),
            radius,
        })
    }
}

fn color_vec(color: Color) -> Vec4 {
    Vec4::new(color.r, color.g, color.b, color.a)
}

fn tree_material(color: Color, roughness: f32) -> Result<StandardMaterial, Material3dAssetError> {
    Ok(StandardMaterial(Arc::new(Material3dAsset::new(
        Material3dDescriptor {
            base_color: color,
            roughness,
            ..Default::default()
        },
    )?)))
}

fn tree_glb_mesh<'a>(
    name: &'a str,
    mesh: &'a MeshAsset,
    material: &StandardMaterial,
) -> GlbExportMesh<'a> {
    let descriptor = material.0.descriptor();
    GlbExportMesh {
        name,
        mesh,
        material: GlbExportMaterial {
            name,
            base_color: descriptor.base_color,
            roughness: descriptor.roughness,
            metallic: descriptor.metallic,
            double_sided: descriptor.double_sided,
            alpha_mode: descriptor.alpha_mode,
            base_color_texture: None,
        },
    }
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn tree_glb_round_trips_through_baozi() {
    use nara_asset::{AssetMeta, AssetSourcePath, ImportContext, model::ModelAsset};

    let tree = ProceduralTree3d::new(&TreeParams::from_preset(TreePreset::Sakura, 23)).unwrap();
    let bytes = tree.export_glb().unwrap();
    let path = AssetSourcePath::new("assets/tree.glb").unwrap();
    let meta = AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
    let bundle = nara_import_baozi::import_with_report(&bytes, &ctx)
        .unwrap()
        .bundle;
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let lods = tree.lods();
    assert_eq!(
        model
            .nodes()
            .iter()
            .map(|node| node.primitives.len())
            .sum::<usize>(),
        2
    );
    for (name, mesh, material) in [
        ("Bark", &lods.bark[0], &lods.bark_material),
        ("Canopy", &lods.canopy[0], &lods.canopy_material),
    ] {
        let node = model.nodes().iter().find(|node| node.name == name).unwrap();
        let primitive = &node.primitives[0];
        let imported = MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
        assert_eq!(imported.positions(), mesh.positions(), "{name}");
        assert!(
            imported.indices().iter().eq(mesh.indices().iter()),
            "{name}"
        );
        assert_eq!(
            imported.attributes().tex_coords_0,
            mesh.attributes().tex_coords_0,
            "{name}"
        );
        assert_eq!(
            imported.attributes().colors,
            mesh.attributes().colors,
            "{name}"
        );
        let actual = imported.attributes().normals.as_ref().unwrap();
        let expected = mesh.attributes().normals.as_ref().unwrap();
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff_eq(*b, 1e-6)),
            "{name}"
        );
        let decoded =
            Material3dAsset::from_cooked(&bundle.get(primitive.material.unwrap()).unwrap().bytes)
                .unwrap();
        assert_eq!(decoded.descriptor(), material.0.descriptor(), "{name}");
    }
}
