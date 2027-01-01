//! Projects additional material textureInfo through Baozi's glTF resource loader.

use std::{
    collections::{BTreeMap, HashSet},
    ops::Range,
};

use baozi::{
    Scene,
    formats::gltf::{
        GltfExtensionContext, GltfExtensionHost, GltfExtensionSite, GltfImportExtension,
    },
    scene::{Material, MetadataValue, TextureChannelSwizzle, TextureRole},
};
use nara_asset::{ImportDependencyIo, model::Material3dDescriptor};

use super::{
    BaoziImportSettings,
    appearance::{gltf_material_key, material_slot_key},
    gltf_diagnostics::{Json, gltf_parts},
    name_counts,
};

const DISPLACEMENT: [&str; 2] = ["KHR_materials_displacement", "EXT_materials_displacement"];
const SUBSURFACE: &str = "NARA_materials_subsurface";
const CARRIER: &str = "KHR_materials_iridescence";
const TRANSFORM: &[u8] = b"KHR_texture_transform";
const DISPLACEMENT_TEXTURE: [&str; 2] = ["displacementTexture", "displacementGeometryTexture"];
const BIN_URI_PREFIX: &str = "nara-glb:bin-";
const MAX_PROJECTED_JSON_BYTES: usize = 2 * ImportDependencyIo::MAX_FILE_BYTES;

type ReadError = baozi::ImportError;

struct Extension(&'static str);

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
    ) -> Result<Option<MetadataValue>, ReadError> {
        Ok(None)
    }
}

pub(super) fn register(
    mut options: baozi::formats::gltf::GltfOptions,
) -> baozi::formats::gltf::GltfOptions {
    for name in [DISPLACEMENT[0], DISPLACEMENT[1], SUBSURFACE] {
        options = options.with_extension(Extension(name));
    }
    options
}

#[derive(Default)]
struct MaterialProjection {
    height_scale: Option<f32>,
    subsurface: Option<Subsurface>,
}

struct Subsurface {
    factor: f32,
    color: [f32; 3],
    radius: f32,
    textured: bool,
}

pub(super) struct Projection<'a> {
    pub json: Option<Vec<u8>>,
    pub bin: Option<(String, &'a [u8])>,
    materials: BTreeMap<u32, MaterialProjection>,
    images: BTreeMap<u32, baozi::scene::ImageData>,
}

pub(super) fn project<'a>(
    bytes: &'a [u8],
    settings: &BaoziImportSettings,
) -> Result<Projection<'a>, ReadError> {
    let mut projected = Projection {
        json: None,
        bin: None,
        materials: BTreeMap::new(),
        images: BTreeMap::new(),
    };
    let Some((json, bin)) = gltf_parts(bytes) else {
        return Ok(projected);
    };
    let root = Json::document(json);
    if !root
        .member(b"asset")
        .and_then(|asset| asset.member(b"version"))
        .is_some_and(|version| version.is_string(b"2.0"))
    {
        return Ok(projected);
    }
    let mut edits = JsonEdits::new(json);
    project_images(root, bin, &mut edits, &mut projected.images)?;
    let materials: Vec<_> = root
        .member(b"materials")
        .into_iter()
        .flat_map(Json::elements)
        .collect();
    if edits.changes.is_empty()
        && !materials.iter().any(|&material| {
            material.member(b"extensions").is_some_and(|extensions| {
                [DISPLACEMENT[0], DISPLACEMENT[1], SUBSURFACE]
                    .iter()
                    .any(|name| extensions.member(name.as_bytes()).is_some())
            })
        })
    {
        return Ok(projected);
    }
    let used = validate_declarations(root, &materials)?;
    let Some(selected) = selected_materials(root, materials.len()) else {
        return Ok(projected);
    };
    let names: Vec<_> = materials
        .iter()
        .zip(&selected)
        .map(|(material, &selected)| {
            selected
                .then(|| material.member(b"name").and_then(Json::string_value))
                .flatten()
        })
        .collect();
    let name_counts = name_counts(names.iter().filter_map(Option::as_deref));
    let mut used_carrier = false;
    for (ordinal, material) in materials.into_iter().enumerate() {
        let Some(extensions) = material.member(b"extensions") else {
            continue;
        };
        let ordinal = u32::try_from(ordinal).map_err(|_| invalid("too many glTF materials"))?;
        let displacement = DISPLACEMENT.map(|name| extensions.member(name.as_bytes()));
        let subsurface = extensions.member(SUBSURFACE.as_bytes());
        if displacement.iter().all(Option::is_none) && subsurface.is_none() {
            continue;
        }
        let key = gltf_material_key(ordinal, names[ordinal as usize].as_deref(), &name_counts);
        let slot = material_slot_key(&key, Some(ordinal));
        if !selected[ordinal as usize] || settings.material_overrides.contains_key(&slot) {
            for texture in displacement
                .into_iter()
                .flatten()
                .flat_map(|payload| {
                    DISPLACEMENT_TEXTURE.map(|name| payload.member(name.as_bytes()))
                })
                .chain(subsurface.map(|payload| payload.member(b"subsurfaceTexture")))
                .flatten()
            {
                hide_ignored_transform(ordinal, texture, &mut edits)?;
            }
            continue;
        }
        let mut decoded = MaterialProjection::default();
        let displacement_texture = match displacement {
            [Some(_), Some(_)] => {
                return Err(material_error(
                    ordinal,
                    "both displacement extensions are present",
                ));
            }
            [Some(payload), None] | [None, Some(payload)] => {
                let (texture, scale) = displacement_fields(ordinal, payload)?;
                decoded.height_scale = Some(scale);
                Some(texture)
            }
            [None, None] => None,
        };
        let subsurface_texture = if let Some(payload) = subsurface {
            let (fields, texture) = subsurface_fields(ordinal, payload)?;
            decoded.subsurface = Some(fields);
            texture
        } else {
            None
        };
        if displacement_texture.is_some() || subsurface_texture.is_some() {
            if extensions.member(CARRIER.as_bytes()).is_some() {
                return Err(material_error(
                    ordinal,
                    "displacement and subsurface textures cannot be imported with iridescence",
                ));
            }
            let mut binding = br#""KHR_materials_iridescence":{"#.to_vec();
            let mut needs_comma = false;
            for (name, texture) in [
                (b"iridescenceTexture".as_slice(), displacement_texture),
                (
                    b"iridescenceThicknessTexture".as_slice(),
                    subsurface_texture,
                ),
            ] {
                if let Some(texture) = texture {
                    if needs_comma {
                        binding.push(b',');
                    }
                    binding.push(b'"');
                    binding.extend_from_slice(name);
                    binding.extend_from_slice(b"\":");
                    binding.extend_from_slice(texture.0);
                    edits.replace(texture, b"{}".to_vec());
                    needs_comma = true;
                }
            }
            binding.extend_from_slice(b"},");
            edits.insert_at_start(extensions, binding);
            used_carrier = true;
        }
        projected.materials.insert(ordinal, decoded);
    }
    if used_carrier && !used.is_string_in_array(CARRIER.as_bytes()) {
        edits.insert_at_start(used, br#""KHR_materials_iridescence","#.to_vec());
    }
    if edits.changes.is_empty() {
        return Ok(projected);
    }
    if let Some(bin) = bin {
        projected.bin = project_bin(root, bin, &mut edits)?;
    }
    projected.json = Some(edits.finish()?);
    Ok(projected)
}

impl Projection<'_> {
    pub(super) fn restore(&self, scene: &mut Scene) -> Result<(), ReadError> {
        for image in &mut scene.images {
            if let Some(data) = image.source_index.and_then(|index| self.images.get(&index)) {
                image.data = data.clone();
            }
        }
        for material in &mut scene.materials {
            let Some((ordinal, projected)) = material
                .source_index
                .and_then(|ordinal| self.materials.get(&ordinal).map(|value| (ordinal, value)))
            else {
                continue;
            };
            if let Some(scale) = projected.height_scale {
                let binding = material
                    .bindings
                    .iter_mut()
                    .find(|binding| binding.role == TextureRole::Iridescence)
                    .ok_or_else(|| {
                        material_error(ordinal, "displacement texture was not loaded")
                    })?;
                binding.role = TextureRole::Displacement;
                binding.strength = scale;
                material.iridescence = None;
            }
            if let Some(subsurface) = &projected.subsurface {
                if subsurface.textured {
                    let binding = material
                        .bindings
                        .iter_mut()
                        .find(|binding| binding.role == TextureRole::IridescenceThickness)
                        .ok_or_else(|| {
                            material_error(ordinal, "subsurface texture was not loaded")
                        })?;
                    binding.swizzle = TextureChannelSwizzle::RED;
                    material.iridescence = None;
                }
                material.metadata.insert(
                    SUBSURFACE.into(),
                    MetadataValue::Map(BTreeMap::from([
                        (
                            "subsurfaceFactor".into(),
                            MetadataValue::Float(f64::from(subsurface.factor)),
                        ),
                        (
                            "subsurfaceColorFactor".into(),
                            MetadataValue::Vec3(subsurface.color),
                        ),
                        (
                            "subsurfaceRadius".into(),
                            MetadataValue::Float(f64::from(subsurface.radius)),
                        ),
                    ])),
                );
            }
        }
        Ok(())
    }
}

pub(super) fn apply_subsurface(material: &Material, descriptor: &mut Material3dDescriptor) {
    let Some(MetadataValue::Map(fields)) = material.metadata.get(SUBSURFACE) else {
        return;
    };
    if let Some(MetadataValue::Float(factor)) = fields.get("subsurfaceFactor") {
        descriptor.subsurface_factor = *factor as f32;
    }
    if let Some(MetadataValue::Vec3(color)) = fields.get("subsurfaceColorFactor") {
        descriptor.subsurface_color = (*color).into();
    }
    if let Some(MetadataValue::Float(radius)) = fields.get("subsurfaceRadius") {
        descriptor.subsurface_radius = *radius as f32;
    }
}

fn validate_declarations<'a>(
    root: Json<'a>,
    materials: &[Json<'a>],
) -> Result<Json<'a>, ReadError> {
    let used = root.member(b"extensionsUsed").unwrap_or(Json(b"[]"));
    if let Some(required) = root.member(b"extensionsRequired") {
        for name in required.elements().filter_map(Json::string_value) {
            if !used.is_string_in_array(name.as_bytes()) {
                return Err(invalid(format!(
                    "required glTF extension {name} is missing from extensionsUsed"
                )));
            }
        }
    }
    for (ordinal, material) in materials.iter().enumerate() {
        let Some(extensions) = material.member(b"extensions") else {
            continue;
        };
        for name in [DISPLACEMENT[0], DISPLACEMENT[1], SUBSURFACE, CARRIER] {
            let Some(payload) = extensions.member(name.as_bytes()) else {
                continue;
            };
            if !used.is_string_in_array(name.as_bytes()) {
                return Err(invalid(format!(
                    "material {ordinal}: glTF extension {name} is present but missing from extensionsUsed"
                )));
            }
            let texture_fields: &[&str] = match name {
                SUBSURFACE => &["subsurfaceTexture"],
                CARRIER => continue,
                _ => &DISPLACEMENT_TEXTURE,
            };
            for texture in texture_fields
                .iter()
                .filter_map(|name| payload.member(name.as_bytes()))
            {
                if texture
                    .member(b"extensions")
                    .and_then(|extensions| extensions.member(TRANSFORM))
                    .is_some()
                    && !used.is_string_in_array(TRANSFORM)
                {
                    return Err(invalid(format!(
                        "material {ordinal}: glTF extension KHR_texture_transform is present but missing from extensionsUsed"
                    )));
                }
            }
        }
    }
    Ok(used)
}

fn selected_materials(root: Json<'_>, count: usize) -> Option<Vec<bool>> {
    let elements = |name: &[u8]| root.member(name).into_iter().flat_map(Json::elements);
    let scenes: Vec<_> = elements(b"scenes").collect();
    let nodes: Vec<_> = elements(b"nodes").collect();
    let meshes: Vec<_> = elements(b"meshes").collect();
    let default = root.member(b"scene").filter(|value| value.0 != b"null");
    let roots = match (default, scenes.as_slice()) {
        (Some(index), _) => Some(*scenes.get(index.index()?)?),
        (None, [scene]) => Some(*scene),
        (None, []) => None,
        (None, _) => return None,
    };
    let mut pending: Vec<_> = if let Some(scene) = roots {
        scene
            .member(b"nodes")
            .into_iter()
            .flat_map(Json::elements)
            .map(Json::index)
            .collect::<Option<_>>()?
    } else {
        // With no explicit scene Baozi visits every node in a valid hierarchy.
        (0..nodes.len()).collect()
    };
    let mut visited_nodes = vec![false; nodes.len()];
    let mut visited_meshes = vec![false; meshes.len()];
    let mut selected = vec![false; count];
    while let Some(index) = pending.pop() {
        let visited = visited_nodes.get_mut(index)?;
        if std::mem::replace(visited, true) {
            continue;
        }
        let node = nodes[index];
        if roots.is_some() {
            for child in node
                .member(b"children")
                .into_iter()
                .flat_map(Json::elements)
            {
                pending.push(child.index()?);
            }
        }
        let Some(mesh) = node.member(b"mesh").filter(|value| value.0 != b"null") else {
            continue;
        };
        let index = mesh.index()?;
        if std::mem::replace(visited_meshes.get_mut(index)?, true) {
            continue;
        }
        for primitive in meshes[index].member(b"primitives")?.elements() {
            let variants = primitive
                .member(b"extensions")
                .and_then(|extensions| extensions.member(b"KHR_materials_variants"))
                .and_then(|variants| variants.member(b"mappings"))
                .into_iter()
                .flat_map(Json::elements)
                .filter_map(|mapping| mapping.member(b"material"));
            for material in primitive.member(b"material").into_iter().chain(variants) {
                if material.0 != b"null" {
                    *selected.get_mut(material.index()?)? = true;
                }
            }
        }
    }
    Some(selected)
}

fn displacement_fields(ordinal: u32, payload: Json<'_>) -> Result<(Json<'_>, f32), ReadError> {
    let (texture, texture_name) = alias(ordinal, payload, DISPLACEMENT_TEXTURE)?;
    let texture = texture_info(ordinal, texture, texture_name)?
        .ok_or_else(|| material_error(ordinal, format!("missing {texture_name}")))?;
    let (scale, scale_name) = alias(
        ordinal,
        payload,
        ["displacementFactor", "displacementGeometryFactor"],
    )?;
    let scale = scalar(ordinal, scale, scale_name, 1.0, f32::MAX)?;
    let (offset, offset_name) = alias(
        ordinal,
        payload,
        ["displacementOffset", "displacementGeometryOffset"],
    )?;
    if let Some(offset) = offset {
        scalar(ordinal, Some(offset), offset_name, 0.0, 0.0)
            .map_err(|_| material_error(ordinal, format!("{offset_name} must be zero")))?;
        if offset
            .0
            .split(|byte| matches!(byte, b'e' | b'E'))
            .next()
            .is_some_and(|significand| significand.iter().any(|byte| matches!(byte, b'1'..=b'9')))
        {
            return Err(material_error(
                ordinal,
                format!("{offset_name} must be zero"),
            ));
        }
    }
    Ok((texture, scale))
}

fn alias<'a>(
    ordinal: u32,
    payload: Json<'a>,
    [short, long]: [&'static str; 2],
) -> Result<(Option<Json<'a>>, &'static str), ReadError> {
    match (
        payload.member(short.as_bytes()),
        payload.member(long.as_bytes()),
    ) {
        (Some(_), Some(_)) => Err(material_error(
            ordinal,
            format!("conflicting aliases {short} and {long}"),
        )),
        (None, Some(value)) => Ok((Some(value), long)),
        (value, None) => Ok((value, short)),
    }
}

fn subsurface_fields(
    ordinal: u32,
    payload: Json<'_>,
) -> Result<(Subsurface, Option<Json<'_>>), ReadError> {
    let factor = scalar(
        ordinal,
        payload.member(b"subsurfaceFactor"),
        "subsurfaceFactor",
        0.0,
        1.0,
    )?;
    let radius = scalar(
        ordinal,
        payload.member(b"subsurfaceRadius"),
        "subsurfaceRadius",
        0.0,
        f32::MAX,
    )?;
    let mut color = [1.0; 3];
    if let Some(value) = payload.member(b"subsurfaceColorFactor") {
        let mut channels = value.elements();
        for channel in &mut color {
            let value = channels.next().ok_or_else(|| {
                material_error(ordinal, "subsurfaceColorFactor must contain three channels")
            })?;
            *channel = scalar(ordinal, Some(value), "subsurfaceColorFactor", 1.0, 1.0)?;
        }
        if channels.next().is_some() {
            return Err(material_error(
                ordinal,
                "subsurfaceColorFactor must contain three channels",
            ));
        }
    }
    let texture = texture_info(
        ordinal,
        payload.member(b"subsurfaceTexture"),
        "subsurfaceTexture",
    )?;
    Ok((
        Subsurface {
            factor,
            color,
            radius,
            textured: texture.is_some(),
        },
        texture,
    ))
}

fn scalar(
    ordinal: u32,
    value: Option<Json<'_>>,
    field: &str,
    default: f32,
    maximum: f32,
) -> Result<f32, ReadError> {
    let Some(value) = value else {
        return Ok(default);
    };
    std::str::from_utf8(value.0)
        .ok()
        .and_then(|text| text.parse::<f64>().ok())
        .filter(|value| (0.0..=f64::from(maximum)).contains(value))
        .map(|value| value as f32)
        .ok_or_else(|| {
            material_error(
                ordinal,
                format!("{field} must be a finite number in [0, {maximum}]"),
            )
        })
}

fn texture_info<'a>(
    ordinal: u32,
    value: Option<Json<'a>>,
    field: &str,
) -> Result<Option<Json<'a>>, ReadError> {
    if value.is_some_and(|value| !value.0.starts_with(b"{")) {
        return Err(material_error(
            ordinal,
            format!("{field} must be a textureInfo object"),
        ));
    }
    Ok(value)
}

fn hide_ignored_transform(
    ordinal: u32,
    texture: Json<'_>,
    edits: &mut JsonEdits<'_>,
) -> Result<(), ReadError> {
    let Some(extensions) = texture.member(b"extensions") else {
        return Ok(());
    };
    if extensions.member(TRANSFORM).is_none() {
        return Ok(());
    }
    if extensions.members().count() != 1 {
        return Err(material_error(
            ordinal,
            "custom textureInfo only supports KHR_texture_transform",
        ));
    }
    // Baozi cannot recognize textureInfo hosts nested in a vendor payload. Preserve the
    // skipped texture as opaque JSON so its resources and transform need not be decoded.
    let mut opaque = br#"{"extras":"#.to_vec();
    opaque.extend_from_slice(texture.0);
    opaque.push(b'}');
    edits.replace(texture, opaque);
    Ok(())
}

// A GLB BIN chunk can include up to three bytes outside the addressable buffer.
struct GlbBuffer<'j, 'b> {
    buffer: Json<'j>,
    byte_length: Json<'j>,
    data: &'b [u8],
}

fn declared_bin<'j, 'b>(
    root: Json<'j>,
    bin: &'b [u8],
) -> Result<Option<GlbBuffer<'j, 'b>>, ReadError> {
    let Some(buffer) = root
        .member(b"buffers")
        .and_then(|buffers| buffers.elements().next())
    else {
        return Ok(None);
    };
    let uri = buffer.member(b"uri");
    if uri.is_some_and(|uri| uri.0 != b"null") {
        return Ok(None);
    }
    let invalid_length = || invalid("invalid GLB buffer byteLength");
    let byte_length = buffer.member(b"byteLength").ok_or_else(invalid_length)?;
    let declared = byte_length.index().ok_or_else(invalid_length)?;
    let data = bin
        .get(..declared)
        .ok_or_else(|| invalid("GLB BIN chunk is shorter than the declared buffer length"))?;
    if bin.len() - declared > 3 {
        return Err(invalid("GLB BIN chunk has more than three padding bytes"));
    }
    Ok(Some(GlbBuffer {
        buffer,
        byte_length,
        data,
    }))
}

fn project_bin<'a>(
    root: Json<'_>,
    bin: &'a [u8],
    edits: &mut JsonEdits<'_>,
) -> Result<Option<(String, &'a [u8])>, ReadError> {
    let Some(GlbBuffer {
        buffer,
        byte_length,
        data,
    }) = declared_bin(root, bin)?
    else {
        return Ok(None);
    };
    let declared = data.len();
    let uri = buffer.member(b"uri");
    // Baozi owns external buffer bytes when it opens them. Retain only the used prefix
    // when core buffer views describe all byte ranges. Extensions can add their own ranges.
    let data = if buffer.member(b"extensions").is_none()
        && let Some(end) = bin_view_end(root)
        && (1..declared).contains(&end)
    {
        edits.replace(byte_length, end.to_string().into_bytes());
        &data[..end]
    } else {
        data
    };
    let authored_uris: HashSet<_> = [b"buffers".as_slice(), b"images"]
        .into_iter()
        .filter_map(|field| root.member(field))
        .flat_map(Json::elements)
        .filter_map(|resource| resource.member(b"uri").and_then(Json::string_value))
        .filter(|uri| uri.starts_with(BIN_URI_PREFIX))
        .collect();
    let mut suffix = 0;
    let uri_text = loop {
        let candidate = format!("{BIN_URI_PREFIX}{suffix}");
        if !authored_uris.contains(candidate.as_str()) {
            break candidate;
        }
        suffix += 1;
    };
    if let Some(uri) = uri {
        edits.replace(uri, format!("\"{uri_text}\"").into_bytes());
    } else {
        edits.insert_at_start(buffer, format!("\"uri\":\"{uri_text}\",").into_bytes());
    }
    Ok(Some((uri_text, data)))
}

fn bin_view_end(root: Json<'_>) -> Option<usize> {
    root.member(b"bufferViews")?
        .elements()
        .try_fold(0, |end, view| {
            if view.member(b"extensions").is_some() {
                return None;
            }
            if view.member(b"buffer")?.index()? != 0 {
                return Some(end);
            }
            let start = view
                .member(b"byteOffset")
                .filter(|offset| offset.0 != b"null")
                .map_or(Some(0), Json::index)?;
            let len = view.member(b"byteLength")?.index()?;
            Some(end.max(start.checked_add(len)?))
        })
}

struct JsonEdits<'a> {
    source: &'a [u8],
    changes: Vec<(Range<usize>, Vec<u8>)>,
}

impl<'a> JsonEdits<'a> {
    fn new(source: &'a [u8]) -> Self {
        Self {
            source,
            changes: Vec::new(),
        }
    }

    fn replace(&mut self, value: Json<'_>, replacement: Vec<u8>) {
        let start = value.0.as_ptr() as usize - self.source.as_ptr() as usize;
        self.changes
            .push((start..start + value.0.len(), replacement));
    }

    fn insert_at_start(&mut self, object: Json<'_>, insertion: Vec<u8>) {
        self.replace(Json(&object.0[1..1]), insertion);
    }

    fn finish(mut self) -> Result<Vec<u8>, ReadError> {
        self.changes.sort_unstable_by_key(|(range, _)| range.start);
        let len = self
            .changes
            .iter()
            .try_fold(self.source.len(), |len, (range, bytes)| {
                len.checked_sub(range.len())?.checked_add(bytes.len())
            })
            .filter(|&len| len <= MAX_PROJECTED_JSON_BYTES)
            .ok_or_else(|| invalid("projected glTF JSON exceeds its expansion budget"))?;
        let mut projected = Vec::new();
        projected
            .try_reserve_exact(len)
            .map_err(|_| invalid("could not allocate projected glTF JSON"))?;
        let mut cursor = 0;
        for (range, replacement) in self.changes {
            projected.extend_from_slice(&self.source[cursor..range.start]);
            projected.extend(replacement);
            cursor = range.end;
        }
        projected.extend_from_slice(&self.source[cursor..]);
        Ok(projected)
    }
}

fn material_error(ordinal: u32, message: impl std::fmt::Display) -> ReadError {
    invalid(format!("material {ordinal}: {message}"))
}

fn invalid(message: impl Into<String>) -> ReadError {
    ReadError::invalid_data(message)
}

// Core glTF admits only PNG/JPEG, and KHR_texture_basisu requires compressed data.
// Carry explicitly declared embedded KTX2 through strict scene validation by ordinal.
// Restore the original payload before inspecting any bindings or encoding products.
fn project_images(
    root: Json<'_>,
    bin: Option<&[u8]>,
    edits: &mut JsonEdits<'_>,
    images: &mut BTreeMap<u32, baozi::scene::ImageData>,
) -> Result<(), ReadError> {
    use baozi::import::util::uri::{decode_data_uri, split_data_uri};
    let views: Vec<_> = root
        .member(b"bufferViews")
        .into_iter()
        .flat_map(Json::elements)
        .collect();
    let mut basis = HashSet::new();
    for texture in root
        .member(b"textures")
        .into_iter()
        .flat_map(Json::elements)
    {
        let Some(extensions) = texture.member(b"extensions") else {
            continue;
        };
        let Some(source) = extensions
            .member(b"KHR_texture_basisu")
            .and_then(|b| b.member(b"source"))
        else {
            continue;
        };
        let index = source
            .index()
            .ok_or_else(|| invalid("invalid KHR_texture_basisu source"))?;
        // Preserve the binding for attribution, even when a core fallback exists. The
        // BasisU payload is never admitted as an uncompressed source.
        basis.insert(index);
        edits.replace(extensions, b"{}".to_vec());
        if let Some(fallback) = texture.member(b"source") {
            edits.replace(fallback, source.0.to_vec());
        } else {
            edits.insert_at_start(texture, format!(r#""source":{index},"#).into_bytes());
        }
    }
    let mut image_buffer = None;
    let mut remaining = ImportDependencyIo::MAX_FILE_BYTES;
    for (index, image) in root
        .member(b"images")
        .into_iter()
        .flat_map(Json::elements)
        .enumerate()
    {
        let uri = image.member(b"uri").and_then(Json::string_value);
        let declared = image
            .member(b"mimeType")
            .is_some_and(|v| v.is_string(b"image/ktx2"));
        let inline = uri
            .as_deref()
            .is_some_and(|s| s.starts_with("data:image/ktx2;"));
        let external = uri.as_deref().is_some_and(|s| {
            !s.starts_with("data:") && (declared || s.to_ascii_lowercase().ends_with(".ktx2"))
        });
        if !declared && !inline && !external && !basis.contains(&index) {
            continue;
        }
        let data = if basis.contains(&index) {
            baozi::scene::ImageData::External {
                uri: format!("basisu:{index}"),
                media_type: Some("image/ktx2".into()),
            }
        } else if external {
            baozi::scene::ImageData::External {
                uri: uri.unwrap().into_owned(),
                media_type: Some("image/ktx2".into()),
            }
        } else {
            let bytes = if inline && image.member(b"bufferView").is_none() {
                let data = split_data_uri(uri.as_deref().unwrap())?;
                decode_data_uri(&data, remaining as u64, baozi::ImportMode::Strict)?
            } else if let (Some(bin), None, Some(view)) = (
                bin,
                uri,
                image
                    .member(b"bufferView")
                    .and_then(Json::index)
                    .and_then(|v| views.get(v)),
            ) {
                if view.member(b"buffer").and_then(Json::index) != Some(0) {
                    continue;
                }
                let start = view
                    .member(b"byteOffset")
                    .map_or(Some(0), Json::index)
                    .ok_or_else(|| invalid("invalid image byteOffset"))?;
                let len = view
                    .member(b"byteLength")
                    .and_then(Json::index)
                    .filter(|&len| len <= remaining)
                    .ok_or_else(|| invalid("invalid image byteLength"))?;
                if image_buffer.is_none() {
                    image_buffer = declared_bin(root, bin)?;
                }
                image_buffer
                    .as_ref()
                    .ok_or_else(|| invalid("KTX2 buffer view requires a GLB buffer"))?
                    .data
                    .get(start..)
                    .and_then(|b| b.get(..len))
                    .ok_or_else(|| invalid("truncated KTX2 buffer view"))?
                    .to_vec()
            } else {
                continue;
            };
            remaining -= bytes.len();
            baozi::scene::ImageData::Encoded {
                bytes: bytes.into(),
                media_type: Some("image/ktx2".into()),
                uri: None,
            }
        };
        // An incomplete signature cannot accidentally be cooked if restoration fails.
        let mut replacement = br#"{"uri":"data:image/png;base64,iVBORw0KGgo=""#.to_vec();
        if let Some(name) = image.member(b"name") {
            replacement.extend_from_slice(br#", "name":"#);
            replacement.extend_from_slice(name.0);
        }
        replacement.push(b'}');
        edits.replace(image, replacement);
        images.insert(index as u32, data);
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/gltf_displacement.rs"]
mod tests;
