//! Binary glTF 2.0 export of static mesh geometry and metallic-roughness materials.

use nara_core::Color;
use std::fmt::Write;

use super::{Indices, MaterialAlphaMode, MeshAsset, MeshTopology, SubMeshRange, in_unit_interval};

/// Base color image, in sRGB with linear alpha.
#[derive(Clone, Copy, Debug)]
pub enum GlbExportTexture<'a> {
    /// A complete PNG file.
    Png(&'a [u8]),
    /// Top-to-bottom, tightly packed RGBA8 pixels. Encoded as PNG in the GLB.
    Rgba8 {
        width: u32,
        height: u32,
        pixels: &'a [u8],
    },
}

/// glTF 2.0 texture sampler configuration (WebGL/glTF filter and wrap constants).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlbExportSampler {
    pub mag_filter: u32,
    pub min_filter: u32,
    pub wrap_s: u32,
    pub wrap_t: u32,
}

impl GlbExportSampler {
    /// Linear magnification, trilinear mipmap minification, repeat UV wrap.
    pub const REPEAT_TRILINEAR: Self = Self {
        mag_filter: 9729,
        min_filter: 9987,
        wrap_s: 10497,
        wrap_t: 10497,
    };

    /// Linear magnification, trilinear mipmap minification, clamp-to-edge UV wrap.
    pub const CLAMP_TRILINEAR: Self = Self {
        mag_filter: 9729,
        min_filter: 9987,
        wrap_s: 33071,
        wrap_t: 33071,
    };
}

#[derive(Clone, Copy, Debug)]
pub struct GlbExportMaterial<'a> {
    pub name: &'a str,
    pub base_color: Color,
    pub metallic: f32,
    pub roughness: f32,
    pub double_sided: bool,
    pub alpha_mode: MaterialAlphaMode,
    pub base_color_texture: Option<GlbExportTexture<'a>>,
    pub base_color_sampler: Option<GlbExportSampler>,
    pub normal_texture: Option<GlbExportTexture<'a>>,
    pub normal_scale: f32,
    pub normal_sampler: Option<GlbExportSampler>,
}

impl Default for GlbExportMaterial<'_> {
    fn default() -> Self {
        Self {
            name: "Material",
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 1.0,
            double_sided: false,
            alpha_mode: MaterialAlphaMode::Opaque,
            base_color_texture: None,
            base_color_sampler: None,
            normal_texture: None,
            normal_scale: 1.0,
            normal_sampler: None,
        }
    }
}

/// Named mesh and material. Each authored submesh becomes a glTF primitive.
#[derive(Clone, Copy, Debug)]
pub struct GlbExportMesh<'a> {
    pub name: &'a str,
    pub mesh: &'a MeshAsset,
    pub material: GlbExportMaterial<'a>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GlbExportError {
    #[error("a GLB scene requires at least one mesh")]
    EmptyScene,
    #[error("mesh '{0}' contains skinning or morph targets; this exporter accepts static meshes")]
    AnimatedMesh(String),
    #[error("material '{0}' contains a factor outside 0..=1")]
    InvalidMaterial(String),
    #[error("mesh '{0}' needs TEXCOORD_0 for its base color texture")]
    MissingTextureCoordinates(String),
    #[error(
        "mesh '{0}' defines TEXCOORD_1 without TEXCOORD_0; glTF 2.0 requires consecutive texture coordinates starting at 0"
    )]
    NonConsecutiveTextureCoordinates(String),
    #[error("invalid PNG signature, chunk CRC, structure, or RGBA8 dimensions and data length")]
    InvalidImage,
    #[error("GLB exceeds its 32-bit length limit")]
    TooLarge,
    #[error("could not write GLB: {0}")]
    Io(#[from] std::io::Error),
}

pub fn export_mesh_to_glb(
    mesh: &MeshAsset,
    material: &GlbExportMaterial<'_>,
) -> Result<Vec<u8>, GlbExportError> {
    export_scene_to_glb(&[GlbExportMesh {
        name: "Mesh",
        mesh,
        material: *material,
    }])
}

pub fn export_scene_to_glb(meshes: &[GlbExportMesh<'_>]) -> Result<Vec<u8>, GlbExportError> {
    if meshes.is_empty() {
        return Err(GlbExportError::EmptyScene);
    }
    let mut bin = Binary::default();
    let mut geometry = Vec::with_capacity(meshes.len());
    let mut nodes = Vec::with_capacity(meshes.len());
    let mut materials = Vec::with_capacity(meshes.len());
    let mut images = Vec::new();
    let mut textures = Vec::new();
    let mut samplers: Vec<GlbExportSampler> = Vec::new();
    let mut push_texture = |bin: &mut Binary,
                            name: &str,
                            has_uv0: bool,
                            image: Option<GlbExportTexture<'_>>,
                            sampler: Option<GlbExportSampler>|
     -> Result<Option<usize>, GlbExportError> {
        let Some(image) = image else {
            return Ok(None);
        };
        if !has_uv0 {
            return Err(GlbExportError::MissingTextureCoordinates(name.into()));
        }
        let view = match image {
            GlbExportTexture::Png(bytes) => {
                validate_png(bytes)?;
                bin.view(bytes, None)?
            }
            GlbExportTexture::Rgba8 {
                width,
                height,
                pixels,
            } => bin.view(&encode_png(width, height, pixels)?, None)?,
        };
        let source = images.len();
        images.push(object([
            ("bufferView", view.to_string()),
            ("mimeType", string("image/png")),
        ]));
        let mut entry = vec![("source", source.to_string())];
        if let Some(sampler) = sampler {
            let sampler_index = samplers
                .iter()
                .position(|existing| *existing == sampler)
                .unwrap_or_else(|| {
                    let index = samplers.len();
                    samplers.push(sampler);
                    index
                });
            entry.push(("sampler", sampler_index.to_string()));
        }
        let index = textures.len();
        textures.push(object(entry));
        Ok(Some(index))
    };
    for entry in meshes {
        let mesh = entry.mesh;
        let attrs = mesh.attributes();
        if attrs.skin.is_some() || !mesh.morph_targets().is_empty() {
            return Err(GlbExportError::AnimatedMesh(entry.name.into()));
        }
        if attrs.tex_coords_1.is_some() && attrs.tex_coords_0.is_none() {
            return Err(GlbExportError::NonConsecutiveTextureCoordinates(
                entry.name.into(),
            ));
        }
        let has_uv0 = attrs.tex_coords_0.is_some();
        let base_color_texture = push_texture(
            &mut bin,
            entry.name,
            has_uv0,
            entry.material.base_color_texture,
            entry.material.base_color_sampler,
        )?;
        let normal_texture = push_texture(
            &mut bin,
            entry.name,
            has_uv0,
            entry.material.normal_texture,
            entry.material.normal_sampler,
        )?;
        let material = materials.len();
        materials.push(material_json(
            &entry.material,
            base_color_texture,
            normal_texture,
        )?);
        let attributes = bin.attributes(mesh)?;
        let mode = match mesh.topology() {
            MeshTopology::PointList => 0,
            MeshTopology::LineList => 1,
            MeshTopology::TriangleList => 4,
        };
        let whole = [SubMeshRange {
            first_index: 0,
            index_count: mesh.indices().len() as u32,
        }];
        let ranges = if mesh.submeshes().is_empty() {
            &whole
        } else {
            mesh.submeshes()
        };
        let mut primitives = Vec::with_capacity(ranges.len());
        for range in ranges {
            let indices = bin.indices(mesh.indices(), *range)?;
            primitives.push(object([
                ("attributes", attributes.clone()),
                ("indices", indices.to_string()),
                ("material", material.to_string()),
                ("mode", mode.to_string()),
            ]));
        }
        nodes.push(object([
            ("name", string(entry.name)),
            ("mesh", geometry.len().to_string()),
        ]));
        geometry.push(object([
            ("name", string(entry.name)),
            ("primitives", array(primitives)),
        ]));
    }
    let mut root = vec![
        ("asset", object([("version", string("2.0"))])),
        ("scene", "0".to_string()),
        (
            "scenes",
            array([object([("nodes", array(0..nodes.len()))])]),
        ),
        ("nodes", array(nodes)),
        ("meshes", array(geometry)),
        ("materials", array(materials)),
        (
            "buffers",
            array([object([("byteLength", bin.bytes.len().to_string())])]),
        ),
        ("bufferViews", array(bin.views)),
        ("accessors", array(bin.accessors.into_iter().map(object))),
    ];
    if !samplers.is_empty() {
        root.push((
            "samplers",
            array(samplers.into_iter().map(|sampler| {
                object([
                    ("magFilter", sampler.mag_filter.to_string()),
                    ("minFilter", sampler.min_filter.to_string()),
                    ("wrapS", sampler.wrap_s.to_string()),
                    ("wrapT", sampler.wrap_t.to_string()),
                ])
            })),
        ));
    }
    if !images.is_empty() {
        root.push(("textures", array(textures)));
        root.push(("images", array(images)));
    }
    let mut json = object(root).into_bytes();
    pad(&mut json, b' ');
    pad(&mut bin.bytes, 0);
    let length = 28_u64 + json.len() as u64 + bin.bytes.len() as u64;
    let length = u32::try_from(length).map_err(|_| GlbExportError::TooLarge)?;
    let mut glb = Vec::with_capacity(length as usize);
    glb.extend(b"glTF");
    glb.extend(2_u32.to_le_bytes());
    glb.extend(length.to_le_bytes());
    for (kind, bytes) in [(0x4E4F534A_u32, json), (0x004E4942, bin.bytes)] {
        glb.extend((bytes.len() as u32).to_le_bytes());
        glb.extend(kind.to_le_bytes());
        glb.extend(bytes);
    }
    Ok(glb)
}

#[cfg(not(target_family = "wasm"))]
pub fn write_glb_file(
    path: impl AsRef<std::path::Path>,
    bytes: &[u8],
) -> Result<(), GlbExportError> {
    Ok(std::fs::write(path, bytes)?)
}

fn material_json(
    material: &GlbExportMaterial<'_>,
    base_color_texture: Option<usize>,
    normal_texture: Option<usize>,
) -> Result<String, GlbExportError> {
    let Color { r, g, b, a } = material.base_color;
    if ![r, g, b, a, material.metallic, material.roughness]
        .into_iter()
        .all(in_unit_interval)
        || !material.normal_scale.is_finite()
        || material.normal_scale < 0.0
    {
        return Err(GlbExportError::InvalidMaterial(material.name.into()));
    }
    let mut pbr = vec![
        ("baseColorFactor", array([r, g, b, a])),
        ("metallicFactor", material.metallic.to_string()),
        ("roughnessFactor", material.roughness.to_string()),
    ];
    if let Some(index) = base_color_texture {
        pbr.push(("baseColorTexture", object([("index", index.to_string())])));
    }
    let mode = match material.alpha_mode {
        MaterialAlphaMode::Opaque => "OPAQUE",
        MaterialAlphaMode::Mask { .. } => "MASK",
        MaterialAlphaMode::Blend => "BLEND",
    };
    let mut value = vec![
        ("name", string(material.name)),
        ("pbrMetallicRoughness", object(pbr)),
        ("doubleSided", material.double_sided.to_string()),
        ("alphaMode", string(mode)),
    ];
    if let Some(index) = normal_texture {
        value.push((
            "normalTexture",
            object([
                ("index", index.to_string()),
                ("scale", material.normal_scale.to_string()),
            ]),
        ));
    }
    if let MaterialAlphaMode::Mask { cutoff } = material.alpha_mode {
        if !in_unit_interval(cutoff) {
            return Err(GlbExportError::InvalidMaterial(material.name.into()));
        }
        value.push(("alphaCutoff", cutoff.to_string()));
    }
    Ok(object(value))
}

#[derive(Default)]
struct Binary {
    bytes: Vec<u8>,
    views: Vec<String>,
    accessors: Vec<Vec<(&'static str, String)>>,
}

impl Binary {
    fn view(&mut self, bytes: &[u8], target: Option<u32>) -> Result<usize, GlbExportError> {
        pad(&mut self.bytes, 0);
        if self.bytes.len() as u64 + bytes.len() as u64 > u64::from(u32::MAX) {
            return Err(GlbExportError::TooLarge);
        }
        let index = self.views.len();
        let mut view = vec![
            ("buffer", "0".to_string()),
            ("byteOffset", self.bytes.len().to_string()),
            ("byteLength", bytes.len().to_string()),
        ];
        if let Some(target) = target {
            view.push(("target", target.to_string()));
        }
        self.views.push(object(view));
        self.bytes.extend_from_slice(bytes);
        Ok(index)
    }

    fn accessor(&mut self, kind: &str, count: usize, component: u32, view: usize) -> usize {
        let index = self.accessors.len();
        self.accessors.push(vec![
            ("type", string(kind)),
            ("count", count.to_string()),
            ("componentType", component.to_string()),
            ("bufferView", view.to_string()),
        ]);
        index
    }

    fn attribute<const N: usize>(
        &mut self,
        values: impl ExactSizeIterator<Item = [f32; N]>,
        kind: &str,
    ) -> Result<usize, GlbExportError> {
        let count = values.len();
        let bytes: Vec<_> = values.flatten().flat_map(f32::to_le_bytes).collect();
        let view = self.view(&bytes, Some(34962))?;
        Ok(self.accessor(kind, count, 5126, view))
    }

    fn attributes(&mut self, mesh: &MeshAsset) -> Result<String, GlbExportError> {
        let mut result = Vec::new();
        // Nara uses right-handed +Y up, -Z forward; glTF 2.0 uses right-handed +Y up, +Z forward.
        // Rotating 180 deg around +Y (det = +1) maps (-x, y, -z) while preserving triangle winding
        // and tangent handedness, matching `nara_import_baozi`'s `ConvertSpace::wgpu()`.
        let to_gltf_vec3 = |v: nara_core::Vec3| -> [f32; 3] {
            let clean = |c: f32| if c == 0.0 { 0.0 } else { c };
            [clean(-v.x), clean(v.y), clean(-v.z)]
        };
        let to_gltf_tangent = |v: nara_core::Vec4| -> [f32; 4] {
            let clean = |c: f32| if c == 0.0 { 0.0 } else { c };
            [clean(-v.x), clean(v.y), clean(-v.z), clean(v.w)]
        };
        let position =
            self.attribute(mesh.positions().iter().copied().map(to_gltf_vec3), "VEC3")?;
        let bounds = mesh.bounds();
        let min_pos = [
            if -bounds.max().x == 0.0 {
                0.0
            } else {
                -bounds.max().x
            },
            if bounds.min().y == 0.0 {
                0.0
            } else {
                bounds.min().y
            },
            if -bounds.max().z == 0.0 {
                0.0
            } else {
                -bounds.max().z
            },
        ];
        let max_pos = [
            if -bounds.min().x == 0.0 {
                0.0
            } else {
                -bounds.min().x
            },
            if bounds.max().y == 0.0 {
                0.0
            } else {
                bounds.max().y
            },
            if -bounds.min().z == 0.0 {
                0.0
            } else {
                -bounds.min().z
            },
        ];
        self.accessors[position].push(("min", array(min_pos)));
        self.accessors[position].push(("max", array(max_pos)));
        result.push(("POSITION", position.to_string()));
        let attrs = mesh.attributes();
        if let Some(values) = &attrs.normals {
            let index = self.attribute(values.iter().copied().map(to_gltf_vec3), "VEC3")?;
            result.push(("NORMAL", index.to_string()));
        }
        if let Some(values) = &attrs.tangents {
            let index = self.attribute(values.iter().copied().map(to_gltf_tangent), "VEC4")?;
            result.push(("TANGENT", index.to_string()));
        }
        macro_rules! stream {
            ($field:ident, $semantic:literal, $kind:literal) => {
                if let Some(values) = &attrs.$field {
                    let index = self.attribute(values.iter().map(|v| v.to_array()), $kind)?;
                    result.push(($semantic, index.to_string()));
                }
            };
        }
        stream!(tex_coords_0, "TEXCOORD_0", "VEC2");
        stream!(tex_coords_1, "TEXCOORD_1", "VEC2");
        stream!(colors, "COLOR_0", "VEC4");
        Ok(object(result))
    }

    fn indices(&mut self, indices: &Indices, range: SubMeshRange) -> Result<usize, GlbExportError> {
        let start = range.first_index as usize;
        let end = start + range.index_count as usize;
        // glTF reserves the maximum value of each index component type for primitive restart.
        let (bytes, component): (Vec<_>, _) = match indices {
            Indices::U16(values) if !values[start..end].contains(&u16::MAX) => (
                values[start..end]
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect(),
                5123,
            ),
            Indices::U16(values) => (
                values[start..end]
                    .iter()
                    .flat_map(|&value| u32::from(value).to_le_bytes())
                    .collect(),
                5125,
            ),
            Indices::U32(values) => (
                values[start..end]
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect(),
                5125,
            ),
        };
        let view = self.view(&bytes, Some(34963))?;
        Ok(self.accessor("SCALAR", range.index_count as usize, component, view))
    }
}

fn pad(bytes: &mut Vec<u8>, value: u8) {
    bytes.resize(bytes.len().next_multiple_of(4), value);
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn crc32(tag: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in tag.iter().chain(data) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn validate_png(bytes: &[u8]) -> Result<(), GlbExportError> {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err(GlbExportError::InvalidImage);
    }
    let mut cursor = PNG_SIGNATURE.len();
    let mut first = true;
    let mut saw_idat = false;
    let mut saw_iend = false;
    while cursor < bytes.len() {
        let header = bytes
            .get(cursor..cursor + 8)
            .ok_or(GlbExportError::InvalidImage)?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let tag: [u8; 4] = [header[4], header[5], header[6], header[7]];
        if len > i32::MAX as usize {
            return Err(GlbExportError::InvalidImage);
        }
        let data_start = cursor + 8;
        let data_end = data_start
            .checked_add(len)
            .ok_or(GlbExportError::InvalidImage)?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or(GlbExportError::InvalidImage)?;
        let data = bytes
            .get(data_start..data_end)
            .ok_or(GlbExportError::InvalidImage)?;
        let expected_crc = u32::from_be_bytes(
            bytes
                .get(data_end..crc_end)
                .ok_or(GlbExportError::InvalidImage)?
                .try_into()
                .map_err(|_| GlbExportError::InvalidImage)?,
        );
        if crc32(&tag, data) != expected_crc {
            return Err(GlbExportError::InvalidImage);
        }
        if first {
            if &tag != b"IHDR" || len != 13 {
                return Err(GlbExportError::InvalidImage);
            }
            first = false;
        }
        if &tag == b"IDAT" {
            saw_idat = true;
        }
        cursor = crc_end;
        if &tag == b"IEND" {
            if len != 0 || cursor != bytes.len() {
                return Err(GlbExportError::InvalidImage);
            }
            saw_iend = true;
            break;
        }
    }
    if first || !saw_idat || !saw_iend {
        return Err(GlbExportError::InvalidImage);
    }
    Ok(())
}

fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, GlbExportError> {
    let stride = u64::from(width) * 4;
    if width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || stride.checked_mul(u64::from(height)) != Some(pixels.len() as u64)
    {
        return Err(GlbExportError::InvalidImage);
    }
    let raw_size = pixels.len() as u64 + u64::from(height);
    let encoded_size = raw_size + raw_size.div_ceil(65_535) * 5 + 6;
    if encoded_size > i32::MAX as u64 {
        return Err(GlbExportError::TooLarge);
    }
    let mut raw = Vec::with_capacity(raw_size as usize);
    for row in pixels.chunks_exact(stride as usize) {
        raw.push(0); // PNG filter None.
        raw.extend_from_slice(row);
    }
    // zlib wrapping stored DEFLATE blocks and their Adler-32 checksum.
    let mut zlib = Vec::with_capacity(encoded_size as usize);
    zlib.extend([0x78, 0x01]);
    let mut blocks = raw.chunks(65_535).peekable();
    let (mut a, mut b) = (1_u32, 0_u32);
    while let Some(block) = blocks.next() {
        let size = block.len() as u16;
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend(size.to_le_bytes());
        zlib.extend((!size).to_le_bytes());
        zlib.extend_from_slice(block);
        for &byte in block {
            a = (a + u32::from(byte)) % 65_521;
            b = (b + a) % 65_521;
        }
    }
    zlib.extend(((b << 16) | a).to_be_bytes());
    let mut png = PNG_SIGNATURE.to_vec();
    let mut header = [8, 6, 0, 0, 0].to_vec();
    header.splice(
        ..0,
        width.to_be_bytes().into_iter().chain(height.to_be_bytes()),
    );
    png_chunk(&mut png, b"IHDR", &header);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn png_chunk(png: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    png.extend(tag);
    png.extend(data);
    png.extend(crc32(tag, data).to_be_bytes());
}

// glTF needs only finite numbers, booleans, arrays, objects, and escaped UTF-8 names.
fn object<'a>(members: impl IntoIterator<Item = (&'a str, String)>) -> String {
    collection(
        '{',
        '}',
        members
            .into_iter()
            .map(|(key, value)| format!("{}:{value}", string(key))),
    )
}

fn array(values: impl IntoIterator<Item = impl std::fmt::Display>) -> String {
    collection('[', ']', values)
}

fn collection(
    open: char,
    close: char,
    values: impl IntoIterator<Item = impl std::fmt::Display>,
) -> String {
    let mut result = String::from(open);
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            result.push(',');
        }
        write!(result, "{value}").expect("formatting into String succeeds");
    }
    result.push(close);
    result
}

fn string(value: &str) -> String {
    let mut result = String::from('"');
    for ch in value.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\u{0}'..='\u{1f}' => {
                write!(result, "\\u{:04x}", ch as u32).expect("formatting into String succeeds")
            }
            _ => result.push(ch),
        }
    }
    result.push('"');
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MeshAttributes;
    use nara_core::{Vec2, Vec3};

    #[test]
    fn rejects_texcoord1_without_texcoord0() {
        let mesh = MeshAsset::from_streams(
            vec![
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
            ],
            Indices::U16(vec![0, 1, 2]),
            MeshAttributes {
                tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
                ..Default::default()
            },
            MeshTopology::TriangleList,
            Vec::new(),
        )
        .unwrap();
        let err = export_mesh_to_glb(&mesh, &GlbExportMaterial::default()).unwrap_err();
        assert!(matches!(
            err,
            GlbExportError::NonConsecutiveTextureCoordinates(_)
        ));
    }

    #[test]
    fn rejects_truncated_or_corrupt_preencoded_png() {
        let valid = encode_png(1, 1, &[255, 0, 0, 255]).unwrap();
        validate_png(&valid).unwrap();

        let truncated = &valid[..valid.len() - 4];
        assert!(matches!(
            validate_png(truncated),
            Err(GlbExportError::InvalidImage)
        ));

        let mut bad_crc = valid.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xFF;
        assert!(matches!(
            validate_png(&bad_crc),
            Err(GlbExportError::InvalidImage)
        ));
    }

    #[cfg(any(feature = "image-import", feature = "cook"))]
    #[test]
    fn multi_block_deflate_png_boundaries() {
        use crate::image::{ImageAsset, ImageColorSpace};

        // 16383*4 + 1 = 65533, and 128*(128*4+1) = 65664 (crosses 65535 stored DEFLATE block boundary).
        for (width, height) in [(16383u32, 1u32), (128u32, 128u32)] {
            let pixels: Vec<u8> = (0..(width * height * 4) as usize)
                .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
                .collect();
            let png = encode_png(width, height, &pixels).unwrap();
            validate_png(&png).unwrap();
            let decoded = ImageAsset::from_png(&png, ImageColorSpace::Srgb).unwrap();
            assert_eq!(decoded.extent().width, width);
            assert_eq!(decoded.extent().height, height);
            assert_eq!(decoded.mips().next().unwrap().bytes, pixels.as_slice());
        }
        // Exact 65535 raw scanline bytes: height=3, width=5461 -> 3 * (5461*4 + 1) = 65535!
        let exact_pixels = vec![0x7Au8; (5461 * 3 * 4) as usize];
        let exact_png = encode_png(5461, 3, &exact_pixels).unwrap();
        validate_png(&exact_png).unwrap();
        let decoded = ImageAsset::from_png(&exact_png, ImageColorSpace::Srgb).unwrap();
        assert_eq!(
            decoded.mips().next().unwrap().bytes,
            exact_pixels.as_slice()
        );
    }

    #[test]
    fn u16_max_index_promotes_and_glb_chunks_stay_padded() {
        // u16::MAX (65535) index must promote to UNSIGNED_INT (5125) and GLB chunks stay 4-byte padded.
        let mut positions = vec![Vec3::ZERO; 65_536];
        positions[65_535] = Vec3::new(1.0, 2.0, 3.0);
        let mesh = MeshAsset::from_streams(
            positions,
            Indices::U16(vec![0, 1, u16::MAX]),
            MeshAttributes::default(),
            MeshTopology::TriangleList,
            Vec::new(),
        )
        .unwrap();
        let glb = export_mesh_to_glb(&mesh, &GlbExportMaterial::default()).unwrap();
        assert_eq!(glb.len() % 4, 0);
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        assert_eq!(json_len % 4, 0);
        let json = std::str::from_utf8(&glb[20..20 + json_len]).unwrap();
        assert!(json.contains("\"componentType\":5125"), "{json}");
    }
}
