//! Seeded tree geometry in meters, rooted at the local origin with Y up.

mod geometry;

use std::sync::{Arc, OnceLock};

use nara_asset::{
    AssetError, AssetProductRef, AssetServer, Assets,
    image::{AddressMode, ImageAsset, ImageAssetCreateError, ImageFormat, SamplerDescriptor},
    model::{
        GlbExportError, GlbExportMaterial, GlbExportMesh, GlbExportTexture, Material3dAsset,
        Material3dAssetError, Material3dDescriptor, MaterialAlphaMode, MaterialTexture, MeshAsset,
        MeshAssetError, TextureUvSet, export_scene_to_glb,
    },
};
use nara_core::{AssetId, Color, Vec4};
use nara_render_3d::{LodGroup3d, LodLevel3d, Material3d, Material3dOptions, StandardMaterial};
use nara_render_core::{
    gpu::encode_rgba8_png,
    material::{Material3dShaderAsset, Material3dShaderError, compile_material_3d},
};
use nara_render_data::MaterialInstanceData3d;

const CANOPY_ALPHA_CUTOFF: f32 = 0.42;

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
        let source = tree_product_source(&format!(
            "meshes/v2/{:?}/{:016x}/{}/{}/{shape:x?}",
            self.preset, self.seed, self.branch_levels, self.branch_count,
        ));
        ["bark", "canopy"].map(|part| {
            std::array::from_fn(|level| {
                AssetProductRef::named(source, &format!("{part}/{level}"))
                    .expect("nonempty LOD name")
            })
        })
    }

    fn image_products(&self) -> [AssetProductRef; 3] {
        let rgb_bits = |color: Color| [color.r, color.g, color.b].map(f32::to_bits);
        let bark = tree_product_source(&format!(
            "bark/v1/{:?}/{:016x}/{:x?}",
            self.preset,
            self.seed,
            rgb_bits(self.bark_color),
        ));
        let canopy = tree_product_source(&format!(
            "canopy/v1/{:?}/{:016x}/{:x?}/{:x?}",
            self.preset,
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
    #[error("invalid generated tree material: {0}")]
    Material(#[from] Material3dAssetError),
    #[error("invalid generated tree texture: {0}")]
    Image(#[from] ImageAssetCreateError),
}

/// Separate bark and canopy meshes, ordered from the highest to the lowest detail.
#[derive(Debug, Clone)]
pub struct GeneratedTreeLods {
    pub bark: [Arc<MeshAsset>; 3],
    pub canopy: [Arc<MeshAsset>; 3],
    pub bark_material: StandardMaterial,
    pub canopy_material: StandardMaterial,
    pub bark_albedo: Arc<ImageAsset>,
    pub bark_normal: Arc<ImageAsset>,
    pub canopy_albedo: Arc<ImageAsset>,
    mesh_products: [[AssetProductRef; 3]; 2],
    image_products: [AssetProductRef; 3],
    radius: f32,
    height: f32,
}

impl GeneratedTreeLods {
    /// Exports the highest-detail meshes and their PBR materials with embedded PNGs.
    pub fn export_glb(&self) -> Result<Vec<u8>, GlbExportError> {
        let glb = export_scene_to_glb(&[
            tree_glb_mesh(
                "Bark",
                &self.bark[0],
                &self.bark_material,
                &self.bark_albedo,
            )?,
            tree_glb_mesh(
                "Canopy",
                &self.canopy[0],
                &self.canopy_material,
                &self.canopy_albedo,
            )?,
        ])?;
        let normal = &self.bark_normal;
        let extent = normal.extent();
        if normal.format() != ImageFormat::Rgba8 {
            return Err(GlbExportError::InvalidImage);
        }
        let png = encode_rgba8_png(extent.width, extent.height, normal.pixels())
            .map_err(|_| GlbExportError::InvalidImage)?;
        embed_bark_normal(glb, &png, self.bark_material.0.descriptor().normal_scale)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn export_glb_to_path(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), GlbExportError> {
        nara_asset::model::write_glb_file(path, &self.export_glb()?)
    }

    /// Prepares only the six mesh products for use with custom materials that supply their own
    /// textures. When using `bark_material` or `canopy_material`, call [`Self::register_lod_assets`]
    /// instead so both the mesh LODs and procedural bark/canopy textures are registered.
    pub fn register_lod_meshes(
        &self,
        server: &mut AssetServer,
        meshes: &mut Assets<MeshAsset>,
    ) -> Result<(), AssetError> {
        let products = self.mesh_products.into_iter().flatten();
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

    /// Registers the mesh LODs and the textures referenced by both stock materials.
    pub fn register_lod_assets(
        &self,
        server: &mut AssetServer,
        meshes: &mut Assets<MeshAsset>,
        images: &mut Assets<ImageAsset>,
    ) -> Result<(), AssetError> {
        for product in self.image_products {
            server.validate_product_type::<ImageAsset>(product)?;
        }
        self.register_lod_meshes(server, meshes)?;
        for (product, image) in self.image_products.into_iter().zip([
            &self.bark_albedo,
            &self.bark_normal,
            &self.canopy_albedo,
        ]) {
            let handle = server.reserve_product(product)?;
            if images.get(handle).is_none() {
                images.insert(handle, image.as_ref().clone());
            }
        }
        Ok(())
    }

    /// Returns shared vertex hooks to attach alongside the bark and canopy `StandardMaterial`s.
    pub fn wind_sway_materials(&self) -> Result<(Material3d, Material3d), Material3dShaderError> {
        static MATERIAL: OnceLock<Material3d> = OnceLock::new();
        let material = if let Some(material) = MATERIAL.get() {
            material
        } else {
            let shader = ProceduralTree3d::wind_sway_shader()?;
            MATERIAL.get_or_init(|| Material3d::from_cooked(&shader))
        };
        Ok((material.clone(), material.clone()))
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
        let [bark, canopy] = self.mesh_products.map(|products| LodGroup3d {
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

    /// Compiles the stock tree sway hook using the shipping WGSL material path.
    pub fn wind_sway_shader() -> Result<Arc<Material3dShaderAsset>, Material3dShaderError> {
        static SHADER: OnceLock<Arc<Material3dShaderAsset>> = OnceLock::new();
        if let Some(shader) = SHADER.get() {
            return Ok(Arc::clone(shader));
        }
        let compiled = compile_material_3d(
            TREE_SWAY_WGSL,
            None,
            Material3dOptions {
                vertex_bounds_padding: 1.75,
                ..Default::default()
            },
        )?;
        Ok(Arc::clone(SHADER.get_or_init(|| {
            Arc::new(Material3dShaderAsset::from_compiled(compiled))
        })))
    }

    pub fn generate(params: &TreeParams) -> Result<GeneratedTreeLods, TreeGenerationError> {
        params.validate()?;
        let [near, middle, far] = geometry::Detail::LEVELS;
        let (bark0, canopy0) = geometry::build(params, near)?;
        let (bark1, canopy1) = geometry::build(params, middle)?;
        let (bark2, canopy2) = geometry::build(params, far)?;
        let radius = (bark0.bounds().max().max(canopy0.bounds().max())
            - bark0.bounds().min().min(canopy0.bounds().min()))
        .length()
            * 0.5;
        let image_products @ [bark_color, normal, canopy_color] = params.image_products();
        let [bark_albedo, bark_normal, canopy_albedo] = geometry::textures(params)?.map(Arc::new);
        Ok(GeneratedTreeLods {
            bark: [bark0, bark1, bark2].map(Arc::new),
            canopy: [canopy0, canopy1, canopy2].map(Arc::new),
            bark_material: tree_material(Material3dDescriptor {
                roughness: 0.93,
                base_color_texture: Some(tree_texture(bark_color, AddressMode::Repeat)),
                normal_texture: Some(tree_texture(normal, AddressMode::Repeat)),
                ..Default::default()
            })?,
            canopy_material: tree_material(Material3dDescriptor {
                roughness: 0.72,
                alpha_mode: MaterialAlphaMode::Mask {
                    cutoff: CANOPY_ALPHA_CUTOFF,
                },
                double_sided: true,
                base_color_texture: Some(tree_texture(canopy_color, AddressMode::ClampToEdge)),
                ..Default::default()
            })?,
            bark_albedo,
            bark_normal,
            canopy_albedo,
            mesh_products: params.mesh_products(),
            image_products,
            radius,
            height: params.height,
        })
    }
}

fn color_vec(color: Color) -> Vec4 {
    Vec4::new(color.r, color.g, color.b, color.a)
}

fn tree_texture(image: AssetProductRef, address: AddressMode) -> MaterialTexture {
    MaterialTexture {
        image,
        uv_set: TextureUvSet::Uv0,
        uv_transform: Default::default(),
        sampler: SamplerDescriptor {
            address_mode_u: address,
            address_mode_v: address,
            ..Default::default()
        },
    }
}

fn tree_material(
    descriptor: Material3dDescriptor,
) -> Result<StandardMaterial, Material3dAssetError> {
    Ok(StandardMaterial(Arc::new(Material3dAsset::new(
        descriptor,
    )?)))
}

fn tree_glb_mesh<'a>(
    name: &'a str,
    mesh: &'a MeshAsset,
    material: &StandardMaterial,
    albedo: &'a ImageAsset,
) -> Result<GlbExportMesh<'a>, GlbExportError> {
    let descriptor = material.0.descriptor();
    if albedo.format() != ImageFormat::Rgba8 {
        return Err(GlbExportError::InvalidImage);
    }
    let extent = albedo.extent();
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
        },
    })
}

/// Adds a normal map to the two-mesh document produced by the base-color exporter.
fn embed_bark_normal(mut glb: Vec<u8>, png: &[u8], scale: f32) -> Result<Vec<u8>, GlbExportError> {
    let json_len = u32::from_le_bytes(glb[12..16].try_into().expect("GLB JSON length")) as usize;
    let (json_chunk, bin_chunk) = glb[20..].split_at(json_len);
    let bin_offset = 28 + json_len;
    let old_bin_len = bin_chunk.len() - 8;
    let mut json = std::str::from_utf8(json_chunk)
        .map_err(|_| GlbExportError::InvalidImage)?
        .trim_end()
        .to_owned();
    let bin_len = old_bin_len as u64 + png.len() as u64;
    let view = append_glb_object(
        &mut json,
        "bufferViews",
        &format!(
            r#"{{"buffer":0,"byteOffset":{old_bin_len},"byteLength":{}}}"#,
            png.len(),
        ),
    )?;
    let image = append_glb_object(
        &mut json,
        "images",
        &format!(r#"{{"bufferView":{view},"mimeType":"image/png"}}"#,),
    )?;
    let texture = append_glb_object(
        &mut json,
        "textures",
        &format!(r#"{{"source":{image},"sampler":0}}"#),
    )?;
    // glTF uses repeat addressing by default. Use explicit samplers so both tree
    // materials keep their runtime wrap and trilinear filtering on import.
    json.pop();
    json.push_str(r#", "samplers":[{"magFilter":9729,"minFilter":9987,"wrapS":10497,"wrapT":10497},{"magFilter":9729,"minFilter":9987,"wrapS":33071,"wrapT":33071}]}"#);
    let textures = r#""textures":[{"source":0},{"source":1},"#;
    let start = json.find(textures).ok_or(GlbExportError::InvalidImage)?;
    json.replace_range(
        start..start + textures.len(),
        r#""textures":[{"source":0,"sampler":0},{"source":1,"sampler":1},"#,
    );
    let material = r#""materials":[{"name":"Bark","#;
    let start = json.find(material).ok_or(GlbExportError::InvalidImage)? + material.len();
    json.insert_str(
        start,
        &format!(r#""normalTexture":{{"index":{texture},"scale":{scale}}},"#),
    );
    let buffer = r#""buffers":[{"byteLength":"#;
    let start = json.find(buffer).ok_or(GlbExportError::InvalidImage)? + buffer.len();
    let end = start
        + json[start..]
            .find('}')
            .ok_or(GlbExportError::InvalidImage)?;
    json.replace_range(start..end, &bin_len.to_string());

    let json_padded = (json.len() as u64).next_multiple_of(4);
    let bin_padded = bin_len.next_multiple_of(4);
    let len = u32::try_from(28 + json_padded + bin_padded).map_err(|_| GlbExportError::TooLarge)?;
    let new_bin = 28 + json_padded as usize;
    glb.resize(len as usize, 0);
    glb.copy_within(bin_offset..bin_offset + old_bin_len, new_bin);
    glb[8..12].copy_from_slice(&len.to_le_bytes());
    glb[12..16].copy_from_slice(&(json_padded as u32).to_le_bytes());
    glb[20..20 + json.len()].copy_from_slice(json.as_bytes());
    glb[20 + json.len()..new_bin - 8].fill(b' ');
    glb[new_bin - 8..new_bin - 4].copy_from_slice(&(bin_padded as u32).to_le_bytes());
    glb[new_bin - 4..new_bin].copy_from_slice(b"BIN\0");
    let end = new_bin + bin_len as usize;
    glb[end - png.len()..end].copy_from_slice(png);
    Ok(glb)
}

/// Appends to a nonempty array of flat objects written by the asset exporter.
fn append_glb_object(
    json: &mut String,
    array: &str,
    object: &str,
) -> Result<usize, GlbExportError> {
    let key = format!(r#""{array}":["#);
    let start = json.find(&key).ok_or(GlbExportError::InvalidImage)? + key.len();
    let end = start
        + json[start..]
            .find(']')
            .ok_or(GlbExportError::InvalidImage)?;
    let index = json[start..end].matches("},{").count() + 1;
    json.insert_str(end, &format!(",{object}"));
    Ok(index)
}

const TREE_SWAY_WGSL: &str = r"
fn tree_direction(v: vec3f) -> vec3f {
    return v * inverseSqrt(max(dot(v, v), 1.0e-8));
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplaceOutput {
    let wind = input.wind_direction_speed;
    let custom = input.instance_custom;
    let valid_custom = custom.x == custom.x && custom.y == custom.y
        && custom.z == custom.z && custom.w == custom.w;
    if wind.z <= 1.0e-5 || !valid_custom {
        return VertexDisplaceOutput(input.world_position, input.world_normal, input.world_tangent);
    }
    let height = max(custom.w, 0.5);
    let y = input.local_position.y;
    let h = clamp(y / height, 0.0, 1.0);
    let response = min(wind.z * 0.25, 1.0);
    let base_phase = fract(clamp(custom.x, -1.0e6, 1.0e6) * 0.15915494) * 6.283185307;
    let cycles = fract(input.time_seconds * input.wind_motion.x);
    let phase = cycles * 6.283185307 + base_phase;
    let sway = clamp(custom.y, 0.0, 1.5) * response
        * (0.25 + (0.5 + 0.25 * wind.w) * sin(phase));
    let along = vec3f(wind.x, 0.0, wind.y);

    let turbulence = input.wind_motion.w;
    let flutter_phase = input.time_seconds * (10.0 + 12.0 * turbulence) + base_phase * 1.73
        + dot(input.local_position, vec3f(2.4, 1.6, -1.9));
    let flutter = clamp(custom.z, 0.0, 0.25) * response
        * (0.4 + 0.6 * turbulence) * input.uv1.x;
    let lateral = vec3f(-wind.y * 0.96, 0.28, wind.x * 0.96);
    let ripple = flutter * sin(flutter_phase);
    let offset = along * (sway * h * h) + lateral * (ripple * h);

    let dh = select(0.0, 1.0 / height, y > 0.0 && y < height);
    let slope = along * (2.0 * sway * h * dh)
        + lateral * (ripple * dh + 1.6 * h * flutter * cos(flutter_phase));
    let normal = tree_direction(input.world_normal
        - vec3f(0.0, dot(slope, input.world_normal) / (1.0 + slope.y), 0.0));
    let tangent = tree_direction(input.world_tangent.xyz + slope * input.world_tangent.y);
    return VertexDisplaceOutput(input.world_position + offset, normal,
        vec4f(tangent, input.world_tangent.w));
}
";
