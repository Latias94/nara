//! Defensive, zero-dependency MagicaVoxel VOX reader.
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
const MAX_DIMENSION: u32 = 256;
const MAX_VOXELS: usize = 4 * 1024 * 1024;
const MAX_INSTANCES: usize = 65_536;
const MAX_EXPANSION_WORK: usize = 262_144;
const MAX_CHUNKS: usize = 65_536;
const MAX_STRING: usize = 1 << 20;
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VoxError {
    #[error("invalid VOX magic")]
    InvalidMagic,
    #[error("unsupported VOX version {0}")]
    UnsupportedVersion(u32),
    #[error("truncated VOX data at byte {0}")]
    Truncated(usize),
    #[error("invalid chunk {kind:?}")]
    InvalidChunk { kind: [u8; 4] },
    #[error("chunk size overflow at byte {0}")]
    ChunkSizeOverflow(usize),
    #[error("too many chunks")]
    TooManyChunks,
    #[error("dimension {axis}={value} exceeds the import limit")]
    ExcessiveDimension { axis: char, value: u32 },
    #[error("voxel count {0} exceeds the import limit")]
    ExcessiveVoxelCount(u32),
    #[error("voxel {position:?} is outside model size {size:?}")]
    VoxelOutOfBounds { position: [u8; 3], size: [u32; 3] },
    #[error("duplicate scene node id {0}")]
    DuplicateNodeId(i32),
    #[error("scene node {0} references missing node {1}")]
    MissingNode(i32, i32),
    #[error("scene graph cycle at node {0}")]
    CyclicSceneGraph(i32),
    #[error("invalid packed VOX rotation 0x{0:02x}")]
    InvalidRotation(u8),
    #[error("invalid dictionary string")]
    InvalidString,
    #[error("truncated dictionary")]
    TruncatedDictionary,
    #[error("invalid model reference {0}")]
    MissingModel(i32),
    #[error("invalid VOX attribute {0}")]
    InvalidAttribute(&'static str),
    #[error("VOX scene exceeds import budget")]
    Limit,
    #[error("VOX transform overflow")]
    Overflow,
    #[error("invalid material property {0}")]
    InvalidMaterialProperty(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoxColor {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}
impl VoxColor {
    pub const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoxVoxel {
    pub position: [u8; 3],
    pub color_index: u8,
    pub color: VoxColor,
}
impl VoxVoxel {
    pub const fn y_up_position(self) -> [i32; 3] {
        [
            self.position[0] as i32,
            self.position[2] as i32,
            -(self.position[1] as i32),
        ]
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct VoxModel {
    pub size: [u32; 3],
    pub voxels: Vec<VoxVoxel>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct VoxMaterial {
    pub id: i32,
    pub properties: BTreeMap<String, String>,
    pub material_type: Option<String>,
    pub roughness: Option<f32>,
    pub metallic: Option<f32>,
    pub ior: Option<f32>,
    pub emission: Option<f32>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoxLayer {
    pub id: i32,
    pub name: String,
    pub hidden: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoxFrame {
    pub translation: [i32; 3],
    pub rotation: u8,
    pub frame: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoxTransformNode {
    pub id: i32,
    pub child: i32,
    pub layer_id: i32,
    pub frames: Vec<VoxFrame>,
    pub attributes: BTreeMap<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoxGroupNode {
    pub id: i32,
    pub children: Vec<i32>,
    pub attributes: BTreeMap<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoxShapeNode {
    pub id: i32,
    pub models: Vec<(i32, BTreeMap<String, String>)>,
    pub attributes: BTreeMap<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoxNode {
    Transform(VoxTransformNode),
    Group(VoxGroupNode),
    Shape(VoxShapeNode),
}
impl VoxNode {
    fn id(&self) -> i32 {
        match self {
            Self::Transform(n) => n.id,
            Self::Group(n) => n.id,
            Self::Shape(n) => n.id,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct VoxScene {
    pub version: u32,
    pub models: Vec<VoxModel>,
    pub palette: [VoxColor; 256],
    pub palette_from_file: bool,
    pub materials: Vec<VoxMaterial>,
    pub layers: Vec<VoxLayer>,
    pub nodes: Vec<VoxNode>,
    pub roots: Vec<i32>,
}
/// RGBA chunk order. Index 1 is white, the final reserved entry is transparent.
pub fn default_palette() -> [VoxColor; 256] {
    let levels = [255, 204, 153, 102, 51, 0];
    std::array::from_fn(|i| {
        if i < 215 {
            return VoxColor::rgba(levels[i / 36], levels[i / 6 % 6], levels[i % 6], 255);
        }
        let v = [238, 221, 187, 170, 136, 119, 85, 68, 34, 17][(i - 215) % 10];
        match (i - 215) / 10 {
            0 => VoxColor::rgba(v, 0, 0, 255),
            1 => VoxColor::rgba(0, v, 0, 255),
            2 => VoxColor::rgba(0, 0, v, 255),
            3 => VoxColor::rgba(v, v, v, 255),
            _ => VoxColor::rgba(0, 0, 0, 0),
        }
    })
}
pub fn parse(bytes: &[u8]) -> Result<VoxScene, VoxError> {
    parse_vox(bytes)
}
pub fn parse_vox(bytes: &[u8]) -> Result<VoxScene, VoxError> {
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(VoxError::Limit);
    }
    let mut r = Reader::new(bytes);
    if r.take(4)? != b"VOX " {
        return Err(VoxError::InvalidMagic);
    }
    let version = r.u32()?;
    if !(150..=200).contains(&version) {
        return Err(VoxError::UnsupportedVersion(version));
    }
    let main = r.chunk()?;
    if main.kind != *b"MAIN" || !main.content.is_empty() || !r.remaining().is_empty() {
        return Err(VoxError::InvalidChunk { kind: main.kind });
    }
    let mut state = ParseState::default();
    parse_chunks(main.children, &mut state)?;
    state.finish(version)
}
#[derive(Default)]
struct ParseState {
    models: Vec<VoxModel>,
    pending_size: Option<[u32; 3]>,
    palette: Option<[VoxColor; 256]>,
    materials: BTreeMap<i32, VoxMaterial>,
    layers: BTreeMap<i32, VoxLayer>,
    nodes: Vec<VoxNode>,
    voxel_count: usize,
    pack: Option<usize>,
}
impl ParseState {
    fn finish(mut self, version: u32) -> Result<VoxScene, VoxError> {
        if self.pending_size.is_some() || self.pack.is_some_and(|n| n != self.models.len()) {
            return Err(VoxError::InvalidChunk { kind: *b"SIZE" });
        }
        let palette = self.palette.unwrap_or_else(default_palette);
        for voxel in self.models.iter_mut().flat_map(|m| &mut m.voxels) {
            voxel.color = palette[usize::from(voxel.color_index) - 1];
        }
        let mut scene = VoxScene {
            version,
            models: self.models,
            palette,
            palette_from_file: self.palette.is_some(),
            materials: self.materials.into_values().collect(),
            layers: self.layers.into_values().collect(),
            nodes: self.nodes,
            roots: vec![],
        };
        scene.roots = scene.validate_graph()?;
        Ok(scene)
    }
}
impl VoxNode {
    fn children(&self) -> &[i32] {
        match self {
            Self::Transform(t) => std::slice::from_ref(&t.child),
            Self::Group(g) => &g.children,
            Self::Shape(_) => &[],
        }
    }
}
impl VoxScene {
    // Kahn's algorithm also visits disconnected components and rejects rootless cycles.
    fn validate_graph(&self) -> Result<Vec<i32>, VoxError> {
        let mut degrees = BTreeMap::new();
        for node in &self.nodes {
            if node.id() < 0 {
                return Err(VoxError::InvalidAttribute("node id"));
            }
            if degrees.insert(node.id(), (node, 0usize)).is_some() {
                return Err(VoxError::DuplicateNodeId(node.id()));
            }
            if let VoxNode::Shape(shape) = node {
                for &(model, _) in &shape.models {
                    if model as usize >= self.models.len() {
                        return Err(VoxError::MissingModel(model));
                    }
                }
            }
        }
        for node in &self.nodes {
            for child in node.children() {
                degrees
                    .get_mut(child)
                    .ok_or(VoxError::MissingNode(node.id(), *child))?
                    .1 += 1;
            }
        }
        let roots: Vec<_> = degrees
            .iter()
            .filter_map(|(&id, (_, n))| (*n == 0).then_some(id))
            .collect();
        let mut ready = roots.clone();
        while let Some(id) = ready.pop() {
            let node = degrees[&id].0;
            for child in node.children() {
                let degree = &mut degrees.get_mut(child).unwrap().1;
                *degree -= 1;
                if *degree == 0 {
                    ready.push(*child);
                }
            }
        }
        if let Some((&id, _)) = degrees.iter().find(|(_, (_, n))| *n != 0) {
            return Err(VoxError::CyclicSceneGraph(id));
        }
        Ok(roots)
    }
}
fn parse_chunks(mut bytes: &[u8], state: &mut ParseState) -> Result<(), VoxError> {
    let mut count = 0;
    while !bytes.is_empty() {
        count += 1;
        if count > MAX_CHUNKS {
            return Err(VoxError::TooManyChunks);
        }
        let mut r = Reader::new(bytes);
        let c = r.chunk()?;
        let consumed = bytes.len() - r.remaining().len();
        parse_chunk(&c, state)?;
        bytes = &bytes[consumed..];
    }
    Ok(())
}
fn parse_chunk(c: &Chunk<'_>, state: &mut ParseState) -> Result<(), VoxError> {
    if !c.children.is_empty() {
        return Err(VoxError::InvalidChunk { kind: c.kind });
    }
    match &c.kind {
        b"MAIN" => return Err(VoxError::InvalidChunk { kind: c.kind }),
        b"PACK" => {
            if c.content.len() != 4 || state.pack.replace(u32le(c.content) as usize).is_some() {
                return Err(VoxError::InvalidChunk { kind: c.kind });
            }
        }
        b"SIZE" => {
            if state.pending_size.is_some() || c.content.len() != 12 {
                return Err(VoxError::InvalidChunk { kind: c.kind });
            }
            let size = [
                u32le(&c.content[0..4]),
                u32le(&c.content[4..8]),
                u32le(&c.content[8..12]),
            ];
            for (axis, value) in ['x', 'y', 'z'].into_iter().zip(size) {
                if value == 0 || value > MAX_DIMENSION {
                    return Err(VoxError::ExcessiveDimension { axis, value });
                }
            }
            state.pending_size = Some(size);
        }
        b"XYZI" => {
            if c.content.len() < 4 {
                return Err(VoxError::InvalidChunk { kind: c.kind });
            }
            let count = u32le(&c.content[..4]);
            if count as usize > MAX_VOXELS - state.voxel_count {
                return Err(VoxError::ExcessiveVoxelCount(count));
            }
            if c.content.len() != 4 + count as usize * 4 {
                return Err(VoxError::InvalidChunk { kind: c.kind });
            }
            let size = state
                .pending_size
                .take()
                .ok_or(VoxError::InvalidChunk { kind: c.kind })?;
            state.voxel_count += count as usize;
            if count > size.into_iter().product() {
                return Err(VoxError::ExcessiveVoxelCount(count));
            }
            let mut voxels = Vec::with_capacity(count as usize);
            for raw in c.content[4..].as_chunks::<4>().0 {
                let position = [raw[0], raw[1], raw[2]];
                if position
                    .iter()
                    .enumerate()
                    .any(|(i, &v)| u32::from(v) >= size[i])
                {
                    return Err(VoxError::VoxelOutOfBounds { position, size });
                }
                let index = raw[3];
                if index == 0 {
                    return Err(VoxError::InvalidAttribute("color index"));
                }
                voxels.push(VoxVoxel {
                    position,
                    color_index: index,
                    color: VoxColor::rgba(0, 0, 0, 0),
                });
            }
            state.models.push(VoxModel { size, voxels });
        }
        b"RGBA" => {
            if c.content.len() != 1024 || state.palette.is_some() {
                return Err(VoxError::InvalidChunk { kind: c.kind });
            }
            state.palette = Some(std::array::from_fn(|i| {
                let raw = &c.content[4 * i..];
                VoxColor::rgba(raw[0], raw[1], raw[2], raw[3])
            }));
        }
        b"MATL" => parse_matl(c.content, state)?,
        b"LAYR" => parse_layer(c.content, state)?,
        b"nTRN" => parse_trn(c.content, state)?,
        b"nGRP" => parse_grp(c.content, state)?,
        b"nSHP" => parse_shp(c.content, state)?,
        _ => {}
    }

    Ok(())
}
fn parse_matl(bytes: &[u8], state: &mut ParseState) -> Result<(), VoxError> {
    let mut r = Reader::new(bytes);
    let id = r.i32()?;
    let properties = r.dict()?;
    let number = |key: &str| properties.get(key).and_then(|v| v.parse().ok());
    r.finish(*b"MATL")?;
    if !(0..=256).contains(&id) || state.materials.contains_key(&id) {
        return Err(VoxError::InvalidAttribute("material id"));
    }
    for key in ["_rough", "_metal", "_weight", "_ior", "_flux", "_emit"] {
        if properties.contains_key(key) && !number(key).is_some_and(f32::is_finite) {
            return Err(VoxError::InvalidMaterialProperty(key.into()));
        }
    }
    state.materials.insert(
        id,
        VoxMaterial {
            id,
            material_type: properties.get("_type").cloned(),
            roughness: number("_rough"),
            metallic: number("_metal").or_else(|| number("_weight")),
            ior: number("_ior"),
            emission: number("_flux").or_else(|| number("_emit")),
            properties,
        },
    );
    Ok(())
}
fn parse_layer(bytes: &[u8], state: &mut ParseState) -> Result<(), VoxError> {
    let mut r = Reader::new(bytes);
    let id = r.i32()?;
    let attributes = r.dict()?;
    let name = attributes.get("_name").cloned().unwrap_or_default();
    let hidden = attributes
        .get("_hidden")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if r.i32()? != -1
        || state
            .layers
            .insert(id, VoxLayer { id, name, hidden })
            .is_some()
    {
        return Err(VoxError::InvalidChunk { kind: *b"LAYR" });
    }
    r.finish(*b"LAYR")?;
    Ok(())
}
fn parse_trn(bytes: &[u8], state: &mut ParseState) -> Result<(), VoxError> {
    let mut r = Reader::new(bytes);
    let id = r.i32()?;
    let attributes = r.dict()?;
    let child = r.i32()?;
    if r.i32()? != -1 {
        return Err(VoxError::InvalidChunk { kind: *b"nTRN" });
    }
    let layer_id = r.i32()?;
    let count = r.u32()?;
    if !(1..=10_000).contains(&count) {
        return Err(VoxError::InvalidChunk { kind: *b"nTRN" });
    }
    let mut frames = Vec::new();
    for i in 0..count {
        let d = r.dict()?;
        let translation = d
            .get("_t")
            .map(|v| parse_i32x3(v).ok_or(VoxError::InvalidAttribute("_t")))
            .transpose()?
            .unwrap_or_default();
        let rotation = d
            .get("_r")
            .map(|v| v.parse().map_err(|_| VoxError::InvalidAttribute("_r")))
            .transpose()?
            .unwrap_or(4);
        if valid_rotation(rotation).is_none() {
            return Err(VoxError::InvalidRotation(rotation));
        }
        let frame = d
            .get("_f")
            .map(|v| v.parse().map_err(|_| VoxError::InvalidAttribute("_f")))
            .transpose()?
            .unwrap_or(i);
        frames.push(VoxFrame {
            translation,
            rotation,
            frame,
        });
    }
    r.finish(*b"nTRN")?;
    state.nodes.push(VoxNode::Transform(VoxTransformNode {
        id,
        attributes,
        child,
        layer_id,
        frames,
    }));
    Ok(())
}
fn parse_grp(bytes: &[u8], state: &mut ParseState) -> Result<(), VoxError> {
    let mut r = Reader::new(bytes);
    let id = r.i32()?;
    let attributes = r.dict()?;
    let count = r.i32()?;
    if count < 0 || count as usize > MAX_CHUNKS {
        return Err(VoxError::InvalidChunk { kind: *b"nGRP" });
    }
    let mut children = Vec::new();
    for _ in 0..count {
        children.push(r.i32()?);
    }
    r.finish(*b"nGRP")?;
    state.nodes.push(VoxNode::Group(VoxGroupNode {
        id,
        children,
        attributes,
    }));
    Ok(())
}
fn parse_shp(bytes: &[u8], state: &mut ParseState) -> Result<(), VoxError> {
    let mut r = Reader::new(bytes);
    let id = r.i32()?;
    let attributes = r.dict()?;
    let count = r.i32()?;
    if count < 0 || count as usize > MAX_CHUNKS {
        return Err(VoxError::InvalidChunk { kind: *b"nSHP" });
    }
    let mut models = Vec::new();
    for _ in 0..count {
        let model = r.i32()?;
        let d = r.dict()?;
        if d.get("_f").is_some_and(|v| v.parse::<u32>().is_err()) {
            return Err(VoxError::InvalidAttribute("_f"));
        }
        models.push((model, d));
    }
    r.finish(*b"nSHP")?;
    state.nodes.push(VoxNode::Shape(VoxShapeNode {
        id,
        models,
        attributes,
    }));
    Ok(())
}
fn parse_i32x3(value: &str) -> Option<[i32; 3]> {
    let mut p = value.split_whitespace().map(str::parse::<i32>);
    let xyz = [p.next()?.ok()?, p.next()?.ok()?, p.next()?.ok()?];
    p.next().is_none().then_some(xyz)
}
fn valid_rotation(byte: u8) -> Option<[[i8; 3]; 3]> {
    let a = byte & 3;
    let b = (byte >> 2) & 3;
    if byte & 128 != 0 || a > 2 || b > 2 || a == b {
        return None;
    }
    let c = 3 - a - b;
    let mut out = [[0; 3]; 3];
    for (row, axis) in [a, b, c].into_iter().enumerate() {
        out[row][axis as usize] = if byte & (1 << (4 + row)) == 0 { 1 } else { -1 };
    }
    Some(out)
}
struct Chunk<'a> {
    kind: [u8; 4],
    content: &'a [u8],
    children: &'a [u8],
}
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    fn finish(&self, kind: [u8; 4]) -> Result<(), VoxError> {
        if self.remaining().is_empty() {
            Ok(())
        } else {
            Err(VoxError::InvalidChunk { kind })
        }
    }
    fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.offset..]
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], VoxError> {
        let end = self
            .offset
            .checked_add(n)
            .ok_or(VoxError::ChunkSizeOverflow(self.offset))?;
        if end > self.bytes.len() {
            return Err(VoxError::Truncated(self.offset));
        }
        let v = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32, VoxError> {
        Ok(u32le(self.take(4)?))
    }
    fn i32(&mut self) -> Result<i32, VoxError> {
        Ok(self.u32()? as i32)
    }
    fn chunk(&mut self) -> Result<Chunk<'a>, VoxError> {
        let start = self.offset;
        let kind = self
            .take(4)?
            .try_into()
            .map_err(|_| VoxError::Truncated(start))?;
        let content_len = self.u32()? as usize;
        let children_len = self.u32()? as usize;
        if content_len > i32::MAX as usize
            || children_len > i32::MAX as usize
            || content_len + children_len > i32::MAX as usize
        {
            return Err(VoxError::ChunkSizeOverflow(start));
        }
        let content = self.take(content_len)?;
        let children = self.take(children_len)?;
        Ok(Chunk {
            kind,
            content,
            children,
        })
    }
    fn string(&mut self) -> Result<String, VoxError> {
        let n = self.i32()?;
        if n < 0 || n as usize > MAX_STRING {
            return Err(VoxError::InvalidString);
        }
        String::from_utf8(self.take(n as usize)?.to_vec()).map_err(|_| VoxError::InvalidString)
    }
    fn dict(&mut self) -> Result<BTreeMap<String, String>, VoxError> {
        let n = self.i32()?;
        if n < 0 || n as usize > MAX_CHUNKS {
            return Err(VoxError::TruncatedDictionary);
        }
        let mut out = BTreeMap::new();
        for _ in 0..n {
            if out.insert(self.string()?, self.string()?).is_some() {
                return Err(VoxError::InvalidString);
            }
        }
        Ok(out)
    }
}
fn u32le(v: &[u8]) -> u32 {
    u32::from_le_bytes([v[0], v[1], v[2], v[3]])
}
type Basis = [[i8; 3]; 3];
const IDENTITY: Basis = [[1, 0, 0], [0, 1, 0], [0, 0, 1]];
fn compose(a: Basis, b: Basis) -> Basis {
    a.map(|row| std::array::from_fn(|j| (0..3).map(|i| row[i] * b[i][j]).sum()))
}
fn transform(b: Basis, p: [i32; 3], t: [i32; 3]) -> Result<[i32; 3], VoxError> {
    let mut result = t;
    for (out, row) in result.iter_mut().zip(b) {
        let offset = row
            .into_iter()
            .zip(p)
            .map(|(a, x)| i64::from(a) * i64::from(x))
            .sum::<i64>();
        *out = (i64::from(*out) + offset)
            .try_into()
            .map_err(|_| VoxError::Overflow)?;
    }
    Ok(result)
}
/// Conjugate the signed permutation by the coordinate change (x,y,z) -> (x,z,-y).
pub fn y_up_rotation(rotation: u8) -> Result<u8, VoxError> {
    let r = valid_rotation(rotation).ok_or(VoxError::InvalidRotation(rotation))?;
    let b = compose(
        compose([[1, 0, 0], [0, 0, 1], [0, -1, 0]], r),
        [[1, 0, 0], [0, 0, -1], [0, 1, 0]],
    );
    Ok(pack(b))
}
fn pack(b: Basis) -> u8 {
    let mut byte = 0;
    for (i, row) in b.iter().enumerate() {
        let j = row.iter().position(|v| *v != 0).unwrap();
        if i < 2 {
            byte |= (j as u8) << (2 * i)
        }
        if row[j] < 0 {
            byte |= 1 << (4 + i)
        }
    }
    byte
}
/// Position, Y-up packed rotation, one-based palette index, RGBA and original MATL dictionary.
pub type VoxSample<'a> = (
    [i32; 3],
    u8,
    u8,
    [u8; 4],
    Option<&'a BTreeMap<String, String>>,
);
struct Instance<'a> {
    model: &'a VoxModel,
    basis: Basis,
    translation: [i32; 3],
    rotation: u8,
    center: [i32; 3],
}
impl VoxScene {
    fn instances(&self, frame: u32) -> Result<Vec<Instance<'_>>, VoxError> {
        let mut output = Vec::new();
        let mut budget = MAX_VOXELS;
        let mut add = |index: i32, basis: Basis, translation| {
            let model = self
                .models
                .get(index as usize)
                .ok_or(VoxError::MissingModel(index))?;
            if model.voxels.is_empty() {
                return Ok(());
            }
            if output.len() >= MAX_INSTANCES {
                return Err(VoxError::Limit);
            }
            budget = budget
                .checked_sub(model.voxels.len())
                .ok_or(VoxError::Limit)?;
            // Scene translations address the integer model pivot. Bare models retain their origin.
            let center = if self.nodes.is_empty() {
                [0; 3]
            } else {
                model.size.map(|n| (n / 2) as i32)
            };
            output.try_reserve(1).map_err(|_| VoxError::Limit)?;
            output.push(Instance {
                model,
                basis,
                translation,
                rotation: y_up_rotation(pack(basis))?,
                center,
            });
            Ok::<_, VoxError>(())
        };
        // Charge nodes when scheduled, before growing the stack. Repeated DAG edges
        // and even empty or unselected model references consume expansion work.
        let mut remaining = MAX_EXPANSION_WORK;
        let mut charge = |count| {
            remaining = remaining.checked_sub(count).ok_or(VoxError::Limit)?;
            Ok::<_, VoxError>(())
        };
        if self.nodes.is_empty() {
            charge(self.models.len())?;
            for i in 0..self.models.len() {
                add(i as i32, IDENTITY, [0; 3])?
            }
        }
        let nodes: BTreeMap<_, _> = self.nodes.iter().map(|n| (n.id(), n)).collect();
        let hidden: std::collections::BTreeSet<_> = self
            .layers
            .iter()
            .filter(|l| l.hidden)
            .map(|l| l.id)
            .collect();
        charge(self.roots.len())?;
        let mut stack: Vec<_> = self
            .roots
            .iter()
            .rev()
            .map(|&id| (id, IDENTITY, [0; 3]))
            .collect();
        while let Some((id, b, t)) = stack.pop() {
            match nodes.get(&id).ok_or(VoxError::MissingNode(id, id))? {
                VoxNode::Transform(node) => {
                    if hidden.contains(&node.layer_id)
                        || node.attributes.get("_hidden").is_some_and(|v| v == "1")
                    {
                        continue;
                    }
                    charge(1 + node.frames.len())?;
                    let f = node
                        .frames
                        .iter()
                        .filter(|f| f.frame <= frame)
                        .max_by_key(|f| f.frame)
                        .or_else(|| node.frames.first())
                        .ok_or(VoxError::InvalidAttribute("frame"))?;
                    let r =
                        valid_rotation(f.rotation).ok_or(VoxError::InvalidRotation(f.rotation))?;
                    stack.push((node.child, compose(b, r), transform(b, f.translation, t)?));
                }
                VoxNode::Group(node) => {
                    charge(node.children.len())?;
                    stack.extend(node.children.iter().rev().map(|&child| (child, b, t)))
                }
                VoxNode::Shape(node) => {
                    charge(node.models.len())?;
                    let mut keyed = None;
                    for (model, attrs) in &node.models {
                        if let Some(index) = attrs.get("_f") {
                            let key = index
                                .parse::<u32>()
                                .map_err(|_| VoxError::InvalidAttribute("_f"))?;
                            if key <= frame && keyed.is_none_or(|(k, _)| key > k) {
                                keyed = Some((key, *model))
                            }
                        } else {
                            add(*model, b, t)?
                        }
                    }
                    if let Some((_, model)) = keyed {
                        add(model, b, t)?
                    }
                }
            }
        }
        Ok(output)
    }
    pub fn samples(
        &self,
        frame: u32,
    ) -> Result<impl Iterator<Item = Result<VoxSample<'_>, VoxError>>, VoxError> {
        let mut materials = [None; 256];
        for m in &self.materials {
            if let Some(slot) = materials.get_mut(m.id as usize) {
                *slot = Some(&m.properties)
            }
        }
        Ok(self
            .instances(frame)?
            .into_iter()
            .flat_map(move |instance| {
                instance.model.voxels.iter().map(move |v| {
                    let local =
                        std::array::from_fn(|i| i32::from(v.position[i]) - instance.center[i]);
                    let [x, y, z] = transform(instance.basis, local, instance.translation)?;
                    let c = v.color;
                    Ok((
                        [x, z, y.checked_neg().ok_or(VoxError::Overflow)?],
                        instance.rotation,
                        v.color_index,
                        [c.red, c.green, c.blue, c.alpha],
                        materials[v.color_index as usize],
                    ))
                })
            }))
    }
}
/// Iterating a parsed scene selects its visible frame zero.
impl<'a> IntoIterator for &'a VoxScene {
    type Item = Result<VoxSample<'a>, VoxError>;
    type IntoIter = Box<dyn Iterator<Item = Self::Item> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        match self.samples(0) {
            Ok(iter) => Box::new(iter),
            Err(error) => Box::new(std::iter::once(Err(error))),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn chunk(k: &[u8; 4], c: &[u8], d: &[u8]) -> Vec<u8> {
        let mut x = Vec::new();
        x.extend_from_slice(k);
        x.extend_from_slice(&(c.len() as u32).to_le_bytes());
        x.extend_from_slice(&(d.len() as u32).to_le_bytes());
        x.extend_from_slice(c);
        x.extend_from_slice(d);
        x
    }
    fn dict(v: &[(&str, &str)]) -> Vec<u8> {
        let mut x = (v.len() as i32).to_le_bytes().to_vec();
        for (k, val) in v {
            x.extend_from_slice(&(k.len() as i32).to_le_bytes());
            x.extend_from_slice(k.as_bytes());
            x.extend_from_slice(&(val.len() as i32).to_le_bytes());
            x.extend_from_slice(val.as_bytes());
        }
        x
    }
    #[test]
    fn parses_vox() {
        let size = chunk(b"SIZE", &[2, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0], &[]);
        let mut x = 1u32.to_le_bytes().to_vec();
        x.extend_from_slice(&[1, 0, 1, 2]);
        let xyzi = chunk(b"XYZI", &x, &[]);
        let mut m = 7i32.to_le_bytes().to_vec();
        m.extend(dict(&[
            ("_type", "_metal"),
            ("_rough", "0.25"),
            ("_weight", "0.8"),
            ("_ior", "1.4"),
            ("_emit", "0.5"),
        ]));
        let mat = chunk(b"MATL", &m, &[]);
        let mut children = size;
        children.extend(xyzi);
        children.extend(mat);
        let main = chunk(b"MAIN", &[], &children);
        let mut file = b"VOX ".to_vec();
        file.extend_from_slice(&150u32.to_le_bytes());
        file.extend(main);
        let scene = parse(&file).unwrap();
        assert_eq!(scene.models[0].voxels[0].y_up_position(), [1, 1, 0]);
        assert_eq!(scene.materials[0].metallic, Some(0.8));
        assert!(!scene.palette_from_file);
        let m = &scene.materials[0];
        assert_eq!(
            (m.material_type.as_deref(), m.roughness, m.ior, m.emission),
            (Some("_metal"), Some(0.25), Some(1.4), Some(0.5))
        );
    }
    #[test]
    fn rejects_bad_rotation() {
        let mut t = 1i32.to_le_bytes().to_vec();
        t.extend(dict(&[]));
        t.extend(1i32.to_le_bytes());
        t.extend((-1i32).to_le_bytes());
        t.extend((-1i32).to_le_bytes());
        t.extend(1i32.to_le_bytes());
        t.extend(dict(&[("_r", "3")]));
        let n = chunk(b"nTRN", &t, &[]);
        let main = chunk(b"MAIN", &[], &n);
        let mut file = b"VOX ".to_vec();
        file.extend_from_slice(&150u32.to_le_bytes());
        file.extend(main);
        assert!(matches!(parse(&file), Err(VoxError::InvalidRotation(_))));
    }
    fn file(chunks: Vec<Vec<u8>>) -> Vec<u8> {
        [
            b"VOX ".to_vec(),
            150u32.to_le_bytes().to_vec(),
            chunk(b"MAIN", &[], &chunks.concat()),
        ]
        .concat()
    }
    fn ints(values: &[i32]) -> Vec<u8> {
        values.iter().flat_map(|n| n.to_le_bytes()).collect()
    }
    fn trn(child: i32) -> Vec<u8> {
        chunk(
            b"nTRN",
            &[
                ints(&[0, 0, child, -1, 7, 2]),
                dict(&[("_t", "2 3 4"), ("_r", "17"), ("_f", "0")]),
                dict(&[("_f", "3")]),
            ]
            .concat(),
            &[],
        )
    }
    fn repeated_dag(xyzi: &[u8], references: i32) -> VoxScene {
        let mut chunks = vec![
            chunk(b"SIZE", &ints(&[1; 3]), &[]),
            chunk(b"XYZI", xyzi, &[]),
        ];
        // Ten shared levels visit one shape 1,024 times with a tiny DFS stack.
        for id in 0..10 {
            chunks.push(chunk(b"nGRP", &ints(&[id, 0, 2, id + 1, id + 1]), &[]));
        }
        let mut shape = ints(&[10, 0, references]);
        shape.resize(shape.len() + references as usize * 8, 0);
        chunks.push(chunk(b"nSHP", &shape, &[]));
        parse(&file(chunks)).unwrap()
    }
    #[test]
    fn empty_model_dag_charges_every_reference_without_allocating_instances() {
        let empty = ints(&[0]);
        let scene = repeated_dag(&empty, 128);
        assert_eq!(scene.instances(0).unwrap().capacity(), 0);
        assert!(matches!(
            repeated_dag(&empty, 256).samples(0),
            Err(VoxError::Limit)
        ));
    }
    #[test]
    fn nonempty_dag_limits_instances_independently_of_voxel_count() {
        let single = [1, 0, 0, 0, 0, 0, 0, 1];
        assert!(matches!(
            repeated_dag(&single, 65).instances(0),
            Err(VoxError::Limit)
        ));
    }
    #[test]
    fn scene_and_palette() {
        let mut rgba = vec![0; 1024];
        rgba[..4].copy_from_slice(&[9, 8, 7, 255]);
        let bytes = file(vec![
            chunk(b"SIZE", &ints(&[3, 1, 1]), &[]),
            chunk(b"XYZI", &[1, 0, 0, 0, 2, 0, 0, 1], &[]),
            trn(1),
            chunk(b"nGRP", &ints(&[1, 0, 1, 2]), &[]),
            chunk(b"nSHP", &ints(&[2, 0, 1, 0, 0]), &[]),
            chunk(b"RGBA", &rgba, &[]),
            chunk(
                b"LAYR",
                &[ints(&[7]), dict(&[("_name", "visible")]), ints(&[-1])].concat(),
                &[],
            ),
        ]);
        let scene = parse(&bytes).unwrap();
        assert_eq!(scene.layers[0].name, "visible");
        assert_eq!(scene.roots, [0]);
        let (p, r, _, color, _) = (&scene).into_iter().next().unwrap().unwrap();
        assert_eq!(p, [2, 4, -4]);
        assert_eq!(color, [9, 8, 7, 255]);
        assert_eq!(
            transform(valid_rotation(r).unwrap(), [1, 0, 0], [0; 3]).unwrap(),
            [0, 0, -1]
        );
        assert_eq!(
            scene.samples(3).unwrap().next().unwrap().unwrap().0,
            [1, 0, 0]
        );
        for n in 0..bytes.len() {
            assert!(parse(&bytes[..n]).is_err());
        }
    }
    #[test]
    fn rejects_cycles_duplicates_overflow_and_invalid_models() {
        assert!(matches!(
            parse(&file(vec![
                trn(1),
                chunk(b"nGRP", &ints(&[1, 0, 1, 0]), &[])
            ])),
            Err(VoxError::CyclicSceneGraph(_))
        ));
        assert!(matches!(
            parse(&file(vec![trn(1), trn(1)])),
            Err(VoxError::DuplicateNodeId(0))
        ));
        assert!(matches!(
            parse(&file(vec![chunk(b"SIZE", &ints(&[257, 1, 1]), &[])])),
            Err(VoxError::ExcessiveDimension { .. })
        ));
        assert!(matches!(
            parse(&file(vec![chunk(b"XYZI", &ints(&[-1]), &[])])),
            Err(VoxError::ExcessiveVoxelCount(_))
        ));
        assert!(matches!(
            parse(&file(vec![
                chunk(b"SIZE", &ints(&[1; 3]), &[]),
                chunk(b"XYZI", &[1, 0, 0, 0, 1, 0, 0, 1], &[])
            ])),
            Err(VoxError::VoxelOutOfBounds { .. })
        ));
        assert!(matches!(
            parse(&file(vec![vec![255; 12]])),
            Err(VoxError::ChunkSizeOverflow(_))
        ));
        assert!(matches!(
            parse(&file(vec![vec![0; 11]])),
            Err(VoxError::Truncated(_))
        ));
        assert_eq!(default_palette()[0], VoxColor::rgba(255, 255, 255, 255));
        assert_eq!(default_palette()[254], VoxColor::rgba(17, 17, 17, 255));
        assert_eq!((0..=255).filter(|&b| y_up_rotation(b).is_ok()).count(), 48);
    }
}
