//! Real model sources shared by the fixture writer and delivery tests.

use std::{f32::consts::FRAC_1_SQRT_2, fs, io, path::Path};

pub const GLB_ID: &str = "a3f0ba10-0100-7000-8000-000000000001";
pub const GLTF_ID: &str = "a3f0ba10-0100-7000-8000-000000000002";
pub const OBJ_ID: &str = "a3f0ba10-0100-7000-8000-000000000003";
pub const MODELS: [(&str, &str); 5] = [
    ("panel.glb", GLB_ID),
    ("gltf/panel.gltf", GLTF_ID),
    ("obj/panel.obj", OBJ_ID),
    ("panel.stl", "a3f0ba10-0100-7000-8000-000000000004"),
    ("panel.ply", "a3f0ba10-0100-7000-8000-000000000005"),
];

pub const ASSET_ROOT: &str = "assets";
const IMPORTER: &str = "nara.baozi";
pub const REST_Y: f32 = 0.25;
pub const LIFT_Y: f32 = 0.75;
pub const OBJ_DIFFUSE: [f32; 3] = [0.75, 0.5, 0.25];

const GLTF_BIN: &str = "gltf/buffers/panel.bin";
const GLTF_ALBEDO: &str = "gltf/textures/albedo.png";
const OBJ_MTL: &str = "obj/materials/panel.mtl";
pub const OBJ_ALBEDO: &str = "obj/materials/maps/albedo.png";
const TEXTURES: [(&str, &[u8]); 3] = [
    (GLTF_ALBEDO, ALBEDO_PNG),
    ("gltf/textures/normal.png", NORMAL_PNG),
    (
        "gltf/textures/metallic-roughness.png",
        METALLIC_ROUGHNESS_PNG,
    ),
];

const POSITIONS: [[f32; 3]; 4] = [
    [-0.5, -0.5, 0.0],
    [0.5, -0.5, 0.0],
    [0.5, 0.5, 0.0],
    [-0.5, 0.5, 0.0],
];
const TRIANGLES: [u16; 6] = [0, 1, 2, 0, 2, 3];

const OBJ: &str = "\
mtllib materials/panel.mtl
o Panel
v -0.5 -0.5 0
v  0.5 -0.5 0
v  0.5  0.5 0
v -0.5  0.5 0
vt 0 0
vt 1 0
vt 1 1
vt 0 1
usemtl Paint
f 1/1 2/2 3/3 4/4
";

const PLY: &str = "\
ply
format ascii 1.0
element vertex 4
property float x
property float y
property float z
element face 1
property list uchar int vertex_indices
end_header
-0.5 -0.5 0
0.5 -0.5 0
0.5 0.5 0
-0.5 0.5 0
4 0 1 2 3
";

/// Writes `nara.toml`, five model sources and their companions with stable sidecars.
/// Use a fresh directory and add the game manifest separately for standalone export.
pub fn write_project(project: &Path) -> io::Result<()> {
    fs::create_dir_all(project)?;
    let ids = MODELS.map(|(_, id)| id);
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Baozi fixture'\nversion = '0.1.0'\n[delivery]\nassets = {ids:?}\n"
        ),
    )?;

    let assets = project.join(ASSET_ROOT);
    let buffer = panel_buffer(LIFT_Y);
    let images = TEXTURES.map(|(path, _)| {
        let uri = path.strip_prefix("gltf/").unwrap();
        format!(r#"{{"uri":"{uri}"}}"#)
    });
    let gltf = panel_json(&buffer, r#", "uri":"buffers/panel.bin""#, &images);
    write_source(
        &assets,
        GLTF_BIN,
        "a3f0ba10-0100-7000-8000-000000000011",
        "nara.raw",
        &buffer.bytes,
    )?;
    let glb = panel_glb(buffer);
    let stl = binary_stl();
    for ((path, id), bytes) in MODELS.into_iter().zip([
        glb.as_slice(),
        gltf.as_bytes(),
        OBJ.as_bytes(),
        stl.as_slice(),
        PLY.as_bytes(),
    ]) {
        write_source(&assets, path, id, IMPORTER, bytes)?;
    }
    for ((path, png), id) in TEXTURES.into_iter().zip([
        "a3f0ba10-0100-7000-8000-000000000012",
        "a3f0ba10-0100-7000-8000-000000000013",
        "a3f0ba10-0100-7000-8000-000000000014",
    ]) {
        write_source(&assets, path, id, "nara.image", png)?;
    }
    write_source(
        &assets,
        OBJ_MTL,
        "a3f0ba10-0100-7000-8000-000000000015",
        "nara.raw",
        obj_mtl(OBJ_DIFFUSE).as_bytes(),
    )?;
    write_source(
        &assets,
        OBJ_ALBEDO,
        "a3f0ba10-0100-7000-8000-000000000016",
        "nara.image",
        ALBEDO_PNG,
    )
}

#[cfg(test)]
pub fn edit_gltf_bin(project: &Path, lift_y: f32) -> io::Result<()> {
    fs::write(
        project.join(ASSET_ROOT).join(GLTF_BIN),
        panel_buffer(lift_y).bytes,
    )
}

#[cfg(test)]
pub fn edit_obj_mtl(project: &Path, diffuse: [f32; 3]) -> io::Result<()> {
    fs::write(project.join(ASSET_ROOT).join(OBJ_MTL), obj_mtl(diffuse))
}

#[cfg(test)]
pub fn edit_obj_png(project: &Path) -> io::Result<()> {
    fs::write(project.join(ASSET_ROOT).join(OBJ_ALBEDO), EDITED_ALBEDO_PNG)
}

#[cfg(test)]
pub fn edit_gltf_png(project: &Path) -> io::Result<()> {
    fs::write(
        project.join(ASSET_ROOT).join(GLTF_ALBEDO),
        EDITED_ALBEDO_PNG,
    )
}

fn write_source(
    assets: &Path,
    path: &str,
    id: &str,
    importer: &str,
    bytes: &[u8],
) -> io::Result<()> {
    let file = assets.join(path);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(file, bytes)?;
    fs::write(
        assets.join(format!("{path}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
}

fn obj_mtl([r, g, b]: [f32; 3]) -> String {
    format!("newmtl Paint\nKd {r} {g} {b}\nmap_Kd maps/albedo.png\n")
}

#[derive(Default)]
struct GltfBuffer {
    bytes: Vec<u8>,
    views: Vec<String>,
}

impl GltfBuffer {
    fn push(&mut self, bytes: impl IntoIterator<Item = u8>, byte_stride: Option<usize>) {
        let offset = self.bytes.len().next_multiple_of(4);
        self.bytes.resize(offset, 0);
        self.bytes.extend(bytes);
        let len = self.bytes.len() - offset;
        let stride = byte_stride
            .map(|stride| format!(r#", "byteStride":{stride}"#))
            .unwrap_or_default();
        self.views.push(format!(
            r#"{{"buffer":0,"byteOffset":{offset},"byteLength":{len}{stride}}}"#
        ));
    }

    fn floats(&mut self, values: impl IntoIterator<Item = f32>) {
        self.push(values.into_iter().flat_map(f32::to_le_bytes), None);
    }
}

fn panel_buffer(lift_y: f32) -> GltfBuffer {
    let mut buffer = GltfBuffer::default();
    // The view order matches the accessors in panel.gltf.json.in.
    buffer.floats(POSITIONS.into_iter().flatten());
    buffer.floats([0.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0]);
    // Skin palette order is Tip, Root. The lower edge follows Root and the upper edge blends.
    // Baozi requires an explicit four-byte stride for the unsigned byte joint rows.
    buffer.push([1, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0], Some(4));
    buffer.floats([
        1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.75, 0.25, 0.0, 0.0, 0.75, 0.25, 0.0, 0.0,
    ]);
    buffer.push(TRIANGLES.into_iter().flat_map(u16::to_le_bytes), None);
    buffer.floats([-REST_Y, 0.0].into_iter().flat_map(|y| {
        [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, y, 0.0, 1.0,
        ]
    }));
    // Both clips span one second and animate the Tip node's full local TRS.
    buffer.floats([0.0, 1.0]);
    buffer.floats([0.0, REST_Y, 0.0, 0.0, lift_y, 0.0]);
    buffer.floats([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    buffer.floats([1.0; 6]);
    buffer.floats([0.0, REST_Y, 0.0, 0.0, REST_Y, 0.0]);
    buffer.floats([0.0, 0.0, 0.0, 1.0, 0.0, FRAC_1_SQRT_2, 0.0, FRAC_1_SQRT_2]);
    buffer.floats([1.0, 1.0, 1.0, 1.5, 1.25, 1.5]);
    buffer
}

fn panel_json(buffer: &GltfBuffer, buffer_uri: &str, images: &[String]) -> String {
    include_str!("panel.gltf.json.in")
        .replace("@BYTE_LENGTH@", &buffer.bytes.len().to_string())
        .replace("@BUFFER_URI@", buffer_uri)
        .replace("@BUFFER_VIEWS@", &buffer.views.join(","))
        .replace("@IMAGES@", &images.join(","))
}

fn panel_glb(mut buffer: GltfBuffer) -> Vec<u8> {
    let images = TEXTURES.map(|(_, png)| {
        let view = buffer.views.len();
        buffer.push(png.iter().copied(), None);
        format!(r#"{{"bufferView":{view},"mimeType":"image/png"}}"#)
    });
    let mut json = panel_json(&buffer, "", &images).into_bytes();
    json.resize(json.len().next_multiple_of(4), b' ');
    buffer
        .bytes
        .resize(buffer.bytes.len().next_multiple_of(4), 0);

    let mut glb = b"glTF".to_vec();
    glb.extend(2u32.to_le_bytes());
    glb.extend(((12 + 8 + json.len() + 8 + buffer.bytes.len()) as u32).to_le_bytes());
    for (tag, bytes) in [(b"JSON", json), (b"BIN\0", buffer.bytes)] {
        glb.extend((bytes.len() as u32).to_le_bytes());
        glb.extend(tag);
        glb.extend(bytes);
    }
    glb
}

fn binary_stl() -> Vec<u8> {
    let mut bytes = vec![0; 80];
    bytes.extend(2u32.to_le_bytes());
    for triangle in TRIANGLES.as_chunks::<3>().0.iter() {
        bytes.extend([0.0, 0.0, 1.0].into_iter().flat_map(f32::to_le_bytes));
        for &index in triangle {
            bytes.extend(
                POSITIONS[usize::from(index)]
                    .into_iter()
                    .flat_map(f32::to_le_bytes),
            );
        }
        bytes.extend(0u16.to_le_bytes());
    }
    bytes
}

// RGBA8 1×1 PNGs. The encoded bytes keep the fixture writer independent of an image encoder.
const ALBEDO_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xb8, 0x1d, 0xa7, 0xfd,
    0x1f, 0x00, 0x05, 0xe0, 0x02, 0x64, 0x73, 0x39, 0x52, 0xcf, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const NORMAL_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x68, 0xd8, 0xf7, 0xee,
    0x3f, 0x00, 0x07, 0x1a, 0x03, 0x2c, 0xa9, 0x82, 0x2d, 0x4c, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const METALLIC_ROUGHNESS_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0x3f, 0x4b, 0xf9,
    0x3f, 0x00, 0x07, 0x14, 0x02, 0xbc, 0xf6, 0xd4, 0xa7, 0x20, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
#[cfg(test)]
const EDITED_ALBEDO_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x50, 0x9e, 0x72, 0xef,
    0x3f, 0x00, 0x05, 0x08, 0x02, 0x95, 0xdc, 0x8f, 0x90, 0xfb, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
