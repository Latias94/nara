//! Versioned, CPU-only impostors. Coordinates are Y-up in model space. Frames
//! and texels are row-major with a top-left origin. Sample each mip clamped
//! to its cell's texel centres (including the final one-texel cell).
mod mip;
mod raster;

use crate::Mesh3d;
use nara_asset::{
    image::{ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFormat},
    model::{AlphaMode, MeshAsset, MeshAssetError, MeshAttributes},
    source::content_digest,
};
use nara_core::{Vec2, Vec3, Vec4};
use nara_reflect::SchemaValue;

pub const IMPOSTOR_BAKER_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum OctahedralImpostorFrameMode {
    #[default]
    #[schema(discriminant = 0)]
    HemiOctahedron,
    #[schema(discriminant = 1)]
    FullOctahedron,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, SchemaValue)]
pub struct OctahedralImpostorBakeConfig {
    pub mode: OctahedralImpostorFrameMode,
    /// Frames per axis, including the two endpoints.
    pub grid_size: u32,
    /// Power-of-two texels per axis, including the inset gutter on both sides.
    pub cell_size: u32,
    pub gutter_px: u32,
}
impl Default for OctahedralImpostorBakeConfig {
    fn default() -> Self {
        Self {
            mode: OctahedralImpostorFrameMode::HemiOctahedron,
            grid_size: 8,
            cell_size: 128,
            gutter_px: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct OctahedralImpostorManifest {
    pub baker_version: u32,
    pub config: OctahedralImpostorBakeConfig,
    pub center: Vec3,
    pub radius: f32,
}

#[derive(Clone, Debug)]
pub struct OctahedralImpostorAtlas {
    pub manifest: OctahedralImpostorManifest,
    /// sRGB straight albedo, linear silhouette coverage (cutoff 0.5).
    pub base_color_alpha: ImageAsset,
    /// Linear octahedral RG, depth B (near 0, far 1), perceptual roughness A.
    pub normal_depth_roughness: ImageAsset,
}

impl OctahedralImpostorAtlas {
    /// Domain-separated BLAKE3 over the little-endian manifest and both complete mip chains.
    pub fn content_digest(&self) -> [u8; 32] {
        let m = self.manifest;
        let c = m.config;
        let mut bytes = b"nara.impostor".to_vec();
        for word in [
            m.baker_version,
            c.mode as u32,
            c.grid_size,
            c.cell_size,
            c.gutter_px,
            m.center.x.to_bits(),
            m.center.y.to_bits(),
            m.center.z.to_bits(),
            m.radius.to_bits(),
        ] {
            bytes.extend(word.to_le_bytes());
        }
        for image in [&self.base_color_alpha, &self.normal_depth_roughness] {
            bytes.extend(image.content_hash().as_bytes());
        }
        content_digest(&bytes)
    }
}

/// Each mesh is already in the same model space. Texture inputs use resident
/// RGBA8 level zero, repeat UV0 and nearest sampling. Colors are linear factors.
#[derive(Clone, Copy, Debug)]
pub struct ImpostorSubMesh<'a> {
    pub mesh: &'a MeshAsset,
    pub base_color: Vec4,
    pub alpha_mode: AlphaMode,
    /// Validated for standard material input. V1 has no metallic output lane.
    pub metallic: f32,
    pub roughness: f32,
    pub base_color_map: Option<&'a ImageAsset>,
    /// Tangent-space RGB. Requires a tangent frame.
    pub normal_map: Option<&'a ImageAsset>,
    /// Green channel, as in a metallic-roughness map.
    pub roughness_map: Option<&'a ImageAsset>,
}
impl<'a> ImpostorSubMesh<'a> {
    pub fn new(mesh: &'a MeshAsset) -> Self {
        Self {
            mesh,
            base_color: Vec4::ONE,
            alpha_mode: AlphaMode::Opaque,
            metallic: 0.0,
            roughness: 1.0,
            base_color_map: None,
            normal_map: None,
            roughness_map: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImpostorBakeError {
    #[error("invalid grid, cell, gutter, bounds or baker version")]
    InvalidLayout,
    #[error(
        "expected non-degenerate triangle mesh bounds and finite opaque or masked material inputs"
    )]
    InvalidSource,
    #[error(
        "expected resident RGBA8 mip zero, UV0, linear data maps and tangent frames for normal maps"
    )]
    InvalidTexture,
    #[error(transparent)]
    Image(#[from] ImageAssetCreateError),
    #[error(transparent)]
    Mesh(#[from] MeshAssetError),
}

#[derive(Clone, Copy, Debug)]
pub struct ImpostorViewBasis {
    /// Unit vector from centre toward the camera.
    pub view: Vec3,
    pub right: Vec3,
    pub up: Vec3,
}

fn signs(p: Vec2) -> Vec2 {
    p.map(|v| if v < 0.0 { -1.0 } else { 1.0 })
}
fn fold(p: Vec2) -> Vec2 {
    (Vec2::ONE - Vec2::new(p.y.abs(), p.x.abs())) * signs(p)
}
fn oct_decode(p: Vec2) -> Vec3 {
    let y = 1.0 - p.x.abs() - p.y.abs();
    let p = if y < 0.0 { fold(p) } else { p };
    Vec3::new(p.x, y, p.y).normalize()
}
fn unorm(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}
/// Y is the pole. Fold negative Y with sign(0) = +1.
pub fn encode_impostor_normal(n: Vec3) -> [u8; 2] {
    let p = Vec2::new(n.x, n.z) / n.abs().element_sum();
    let p = if n.y < 0.0 { fold(p) } else { p };
    (p * 0.5 + 0.5).to_array().map(unorm)
}
pub fn decode_impostor_normal(rg: [u8; 2]) -> Vec3 {
    oct_decode(Vec2::from_array(rg.map(f32::from)) * (2.0 / 255.0) - 1.0)
}

impl OctahedralImpostorBakeConfig {
    pub fn validate(self) -> Result<(), ImpostorBakeError> {
        if !(2..=64).contains(&self.grid_size)
            || !self.cell_size.is_power_of_two()
            || self.cell_size > 1024
            || self.grid_size * self.cell_size > 4096
            || self.gutter_px > (self.cell_size - 1) / 2
        {
            return Err(ImpostorBakeError::InvalidLayout);
        }
        Ok(())
    }
    pub fn mip_count(self) -> u32 {
        u32::BITS - self.cell_size.leading_zeros()
    }
    /// Grid knots p = 2 * (column,row)/(grid_size-1) - 1. Full mode decodes
    /// p as XZ. Hemi mode first rotates to the diamond ((x+y)/2,(y-x)/2).
    /// Right = normalize(Y cross view), +X at both poles. Up = view cross right.
    pub fn frame_basis(self, column: u32, row: u32) -> Option<ImpostorViewBasis> {
        self.validate().ok()?;
        if column >= self.grid_size || row >= self.grid_size {
            return None;
        }
        let p = Vec2::new(column as f32, row as f32) * 2.0 / (self.grid_size - 1) as f32 - 1.0;
        let view = match self.mode {
            OctahedralImpostorFrameMode::FullOctahedron => oct_decode(p),
            OctahedralImpostorFrameMode::HemiOctahedron => {
                let v = Vec3::new(
                    (p.x + p.y) * 0.5,
                    1.0 - p.abs().max_element(),
                    (p.y - p.x) * 0.5,
                );
                v.normalize()
            }
        };
        let right = Vec3::Y.cross(view).try_normalize().unwrap_or(Vec3::X);
        Some(ImpostorViewBasis {
            view,
            right,
            up: view.cross(right),
        })
    }
}

impl OctahedralImpostorManifest {
    pub fn validate(self) -> Result<(), ImpostorBakeError> {
        self.config.validate()?;
        if self.baker_version != IMPOSTOR_BAKER_VERSION
            || !self.center.is_finite()
            || !self.radius.is_finite()
            || self.radius <= 0.0
        {
            return Err(ImpostorBakeError::InvalidLayout);
        }
        Ok(())
    }
}

/// XY quad with +Z normal. UV1 = (padded half extent, sphere radius).
/// Each vertex recovers the centre as position - (2u-1, 1-2v, 0) * UV1.x
/// using its own UV0. UV0 covers the entire cell including its gutter.
pub fn build_impostor_billboard_mesh(
    m: &OctahedralImpostorManifest,
) -> Result<Mesh3d, ImpostorBakeError> {
    let c = m.config;
    m.validate()?;
    let half = m.radius * c.cell_size as f32 / (c.cell_size - 2 * c.gutter_px) as f32;
    let uv = vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO];
    let positions = uv
        .iter()
        .map(|v| m.center + Vec3::new(v.x * 2.0 - 1.0, 1.0 - v.y * 2.0, 0.0) * half)
        .collect();
    Ok(MeshAsset::new(
        positions,
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tex_coords_0: Some(uv),
            tex_coords_1: Some(vec![Vec2::new(half, m.radius); 4]),
            ..Default::default()
        },
    )?
    .into())
}

pub fn bake_octahedral_impostor(
    config: OctahedralImpostorBakeConfig,
    meshes: &[ImpostorSubMesh<'_>],
) -> Result<OctahedralImpostorAtlas, ImpostorBakeError> {
    config.validate()?;
    let (center, radius) = raster::validate(meshes)?;
    let manifest = OctahedralImpostorManifest {
        baker_version: IMPOSTOR_BAKER_VERSION,
        config,
        center,
        radius,
    };
    let side = config.grid_size * config.cell_size;
    let len = (0..config.mip_count())
        .map(|l| ((side >> l) as usize).pow(2) * 4)
        .sum::<usize>();
    let mut color = vec![0; len];
    let mut data = vec![0; len];
    for row in 0..config.grid_size {
        for column in 0..config.grid_size {
            let basis = config
                .frame_basis(column, row)
                .ok_or(ImpostorBakeError::InvalidLayout)?;
            let pixels = raster::draw(&manifest, basis, meshes);
            mip::write_frame(config, column, row, pixels, &mut color, &mut data);
        }
    }
    let image = |space, pixels| {
        ImageAsset::with_mips(
            ImageExtent::new(side, side),
            ImageFormat::Rgba8,
            space,
            config.mip_count(),
            pixels,
        )
    };
    Ok(OctahedralImpostorAtlas {
        manifest,
        base_color_alpha: image(ImageColorSpace::Srgb, color)?,
        normal_depth_roughness: image(ImageColorSpace::Linear, data)?,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/impostor.rs"]
mod tests;
