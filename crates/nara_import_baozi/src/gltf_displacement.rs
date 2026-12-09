//! Projects draft displacement textureInfo through Baozi's normal resource loader.

use std::{borrow::Cow, collections::BTreeMap};

use baozi::{
    Scene,
    formats::gltf::{
        GltfExtensionContext, GltfExtensionHost, GltfExtensionSite, GltfImportExtension,
    },
    scene::{MetadataValue, TextureRole},
};
use nara_asset::ImportError;

use super::gltf_diagnostics::{Json, gltf_json};

const EXTENSIONS: [&str; 2] = ["KHR_materials_displacement", "EXT_materials_displacement"];
const CARRIER: &[u8] = b"KHR_materials_iridescence";

type Displacements = BTreeMap<usize, f32>;

pub(super) struct Extension(pub(super) &'static str);

impl GltfImportExtension for Extension {
    fn name(&self) -> &'static str {
        self.0
    }

    fn hosts(&self) -> &'static [GltfExtensionHost] {
        &[GltfExtensionHost::Material]
    }

    fn read(
        &self,
        _: GltfExtensionSite,
        _: &str,
        _: &mut GltfExtensionContext<'_, '_>,
    ) -> Result<Option<MetadataValue>, baozi::ImportError> {
        // `project` has already decoded the payload. Keep Baozi's strict declaration and
        // host validation for the original extension alongside the projected texture.
        Ok(None)
    }
}

pub(super) fn project(bytes: &[u8]) -> Result<(Cow<'_, [u8]>, Displacements), ImportError> {
    let mut scales = BTreeMap::new();
    let Some(json) = gltf_json(bytes) else {
        return Ok((Cow::Borrowed(bytes), scales));
    };
    let root = Json::document(json);
    let Some(materials) = root.member(b"materials") else {
        return Ok((Cow::Borrowed(bytes), scales));
    };
    let offset = |value: Json<'_>| value.0.as_ptr() as usize - json.as_ptr() as usize;
    let mut insertions = Vec::new();
    for (ordinal, material) in materials.elements().enumerate() {
        let Some(extensions) = material.member(b"extensions") else {
            continue;
        };
        let mut displacement = EXTENSIONS
            .iter()
            .filter_map(|name| extensions.member(name.as_bytes()));
        let Some(displacement_info) = displacement.next() else {
            continue;
        };
        if displacement.next().is_some() || extensions.member(CARRIER).is_some() {
            return Err(invalid(
                "ambiguous displacement or simultaneous iridescence",
            ));
        }
        let texture = displacement_info
            .member(b"displacementTexture")
            .or_else(|| displacement_info.member(b"displacementGeometryTexture"))
            .filter(|texture| texture.0.starts_with(b"{"))
            .ok_or_else(|| invalid("displacementTexture must be a textureInfo object"))?;
        let scale = number(displacement_info, b"displacementFactor", 1.0)?;
        if scale < 0.0 || number(displacement_info, b"displacementOffset", 0.0)? != 0.0 {
            return Err(invalid(
                "displacement factor must be nonnegative and offset must be zero",
            ));
        }
        // Baozi retains only textures associated with the selected materials. Project the
        // textureInfo through an unused scalar binding so GLB, scoped URI, sampler, and UV
        // transform validation all use the same path as the native material extensions.
        let mut binding = br#""KHR_materials_iridescence":{"iridescenceTexture":"#.to_vec();
        binding.extend_from_slice(texture.0);
        binding.extend_from_slice(b"},");
        let start = offset(displacement_info);
        let mut opaque = br#"{"extras":"#.to_vec();
        opaque.extend_from_slice(displacement_info.0);
        opaque.push(b'}');
        insertions.push((offset(extensions) + 1, offset(extensions) + 1, binding));
        insertions.push((start, start + displacement_info.0.len(), opaque));
        scales.insert(ordinal, scale);
    }
    if insertions.is_empty() {
        return Ok((Cow::Borrowed(bytes), scales));
    }
    if let Some(used) = root.member(b"extensionsUsed") {
        if !used.0.starts_with(b"[") {
            return Err(invalid("extensionsUsed must be an array"));
        }
        let mut elements = used.elements();
        let first = elements.next();
        if !first
            .into_iter()
            .chain(elements)
            .any(|name| name.is_string(CARRIER))
        {
            let mut declaration = br#""KHR_materials_iridescence""#.to_vec();
            if first.is_some() {
                declaration.push(b',');
            }
            insertions.push((offset(used) + 1, offset(used) + 1, declaration));
        }
    } else {
        // The original extension still goes through Baozi's declaration validation.
        let start = root.0.trim_ascii_start();
        let start = offset(Json(start)) + 1;
        insertions.push((
            start,
            start,
            br#""extensionsUsed":["KHR_materials_iridescence"],"#.to_vec(),
        ));
    }
    insertions.sort_unstable_by_key(|(start, _, _)| *start);
    let mut projected = Vec::new();
    let mut cursor = 0;
    for (start, end, insertion) in insertions {
        projected.extend_from_slice(&json[cursor..start]);
        projected.extend(insertion);
        cursor = end;
    }
    projected.extend_from_slice(&json[cursor..]);
    if bytes.starts_with(b"glTF") {
        let tail = &bytes[20 + json.len()..];
        projected.resize(projected.len().next_multiple_of(4), b' ');
        let length =
            u32::try_from(projected.len()).map_err(|_| invalid("GLB JSON size overflow"))?;
        let total = u32::try_from(20 + projected.len() + tail.len())
            .map_err(|_| invalid("GLB size overflow"))?;
        let mut glb = Vec::with_capacity(total as usize);
        glb.extend_from_slice(&bytes[..8]);
        glb.extend_from_slice(&total.to_le_bytes());
        glb.extend_from_slice(&length.to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend(projected);
        glb.extend_from_slice(tail);
        projected = glb;
    }
    Ok((Cow::Owned(projected), scales))
}

pub(super) fn restore(scene: &mut Scene, scales: &Displacements) -> Result<(), ImportError> {
    for material in &mut scene.materials {
        let Some(scale) = material
            .source_index
            .and_then(|index| scales.get(&(index as usize)))
        else {
            continue;
        };
        let binding = material
            .bindings
            .iter_mut()
            .find(|binding| binding.role == TextureRole::Iridescence)
            .ok_or_else(|| invalid("displacement texture was not loaded"))?;
        binding.role = TextureRole::Displacement;
        binding.strength = *scale;
        material.iridescence = None;
    }
    Ok(())
}

fn number(json: Json<'_>, property: &[u8], default: f32) -> Result<f32, ImportError> {
    let Some(value) = json.member(property) else {
        return Ok(default);
    };
    std::str::from_utf8(value.0)
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .ok_or_else(|| invalid("displacement factors must be finite numbers"))
}

fn invalid(message: &str) -> ImportError {
    ImportError::adapter(baozi::ImportError::invalid_data(message))
}
