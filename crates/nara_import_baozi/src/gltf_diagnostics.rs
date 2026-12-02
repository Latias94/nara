//! Baozi's strict Ignore policy drops authored tangents without recording a diagnostic.
//! Inspect only attribute names in its already validated glTF JSON to recover their locations.

use baozi::Scene;

use crate::{GeometryRepairKind, ModelImportWarning};

pub(super) fn record_ignored_tangents(
    bytes: &[u8],
    scene: &Scene,
    warnings: &mut Vec<ModelImportWarning>,
) {
    if scene.meshes.iter().all(|mesh| {
        mesh.primitives
            .iter()
            .all(|primitive| primitive.normals.is_some())
    }) {
        return;
    }
    let Some(meshes) = gltf_json(bytes).and_then(|json| Json(json).member(b"meshes")) else {
        return;
    };
    let meshes: Vec<_> = meshes.elements().collect();
    for mesh in &scene.meshes {
        let Some(mesh_ordinal) = mesh.source_index.map(|index| index as usize) else {
            continue;
        };
        let Some(primitives) = meshes
            .get(mesh_ordinal)
            .and_then(|json| json.member(b"primitives"))
        else {
            continue;
        };
        for (primitive, (raw, decoded)) in primitives.elements().zip(&mesh.primitives).enumerate() {
            if decoded.normals.is_none()
                && raw
                    .member(b"attributes")
                    .is_some_and(|attributes| attributes.member(b"TANGENT").is_some())
            {
                warnings.push(ModelImportWarning::GeometryRepair {
                    mesh_ordinal,
                    primitive,
                    kind: GeometryRepairKind::IgnoredTangentsWithoutNormals,
                });
            }
        }
    }
}

fn gltf_json(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.starts_with(b"glTF") {
        let length = u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?) as usize;
        bytes.get(20..)?.get(..length)
    } else {
        Some(bytes)
    }
}

#[derive(Clone, Copy)]
struct Json<'a>(&'a [u8]);

impl<'a> Json<'a> {
    fn member(self, name: &[u8]) -> Option<Self> {
        let mut input = self.0.trim_ascii_start().strip_prefix(b"{")?;
        loop {
            input = input.trim_ascii_start();
            let key = string(&mut input)?;
            input = input.trim_ascii_start().strip_prefix(b":")?;
            let value = value(&mut input)?;
            if key_matches(key, name) {
                return Some(value);
            }
            input = input.trim_ascii_start().strip_prefix(b",")?;
        }
    }

    fn elements(self) -> impl Iterator<Item = Self> {
        let mut input = self
            .0
            .trim_ascii_start()
            .strip_prefix(b"[")
            .unwrap_or_default();
        std::iter::from_fn(move || {
            let item = value(&mut input)?;
            input = input.trim_ascii_start().strip_prefix(b",").unwrap_or(input);
            Some(item)
        })
    }
}

fn string<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let content = input.strip_prefix(b"\"")?;
    let mut cursor = content;
    loop {
        let (&byte, rest) = cursor.split_first()?;
        match byte {
            b'"' => {
                *input = rest;
                return Some(&content[..content.len() - cursor.len()]);
            }
            b'\\' => cursor = rest.get(1..)?,
            _ => cursor = rest,
        }
    }
}

fn key_matches(mut key: &[u8], name: &[u8]) -> bool {
    if !key.contains(&b'\\') {
        return key == name;
    }
    for &byte in name {
        if let Some(escape) = key.strip_prefix(b"\\u") {
            let Some((digits, rest)) = escape.split_at_checked(4) else {
                return false;
            };
            let decoded = std::str::from_utf8(digits)
                .ok()
                .and_then(|digits| u16::from_str_radix(digits, 16).ok());
            if decoded != Some(u16::from(byte)) {
                return false;
            }
            key = rest;
        } else if let Some(rest) = key.strip_prefix(&[byte]) {
            key = rest;
        } else {
            return false;
        }
    }
    key.is_empty()
}

fn value<'a>(input: &mut &'a [u8]) -> Option<Json<'a>> {
    let start = input.trim_ascii_start();
    *input = start;
    match start.first()? {
        b'"' => {
            string(input)?;
        }
        b'{' | b'[' => {
            let mut depth = 0_usize;
            loop {
                let (&byte, rest) = input.split_first()?;
                match byte {
                    b'"' => {
                        string(input)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                *input = rest;
                if depth == 0 {
                    break;
                }
            }
        }
        _ => {
            let end = start
                .iter()
                .position(|byte| matches!(byte, b',' | b'}' | b']') || byte.is_ascii_whitespace())
                .unwrap_or(start.len());
            if end == 0 {
                return None;
            }
            *input = &start[end..];
        }
    }
    Some(Json(&start[..start.len() - input.len()]))
}
