use crate::*;
use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_asset::AssetProductRef;
use nara_core::Vec3;
use nara_reflect::{
    __macro_support::postcard_serde::{Deserialize, Deserializer, Serializer, de},
    Bytes, ComponentValueShape, PostcardElementBudget, PostcardField,
};
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, PostcardLimits, PostcardReference,
    Schema, SchemaValue, TypeSchema,
};

pub const GRIDMAP_3D_PLUGIN_ID: PluginId = PluginId::new("nara.gridmap3d");

#[derive(Clone, Copy, Debug, Default)]
pub struct GridMap3dPlugin;

impl Plugin for GridMap3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(GRIDMAP_3D_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Deterministic);
        &DECLARATION
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        #[cfg(not(feature = "scene-runtime"))]
        {
            use nara_reflect::RegisterSchema;
            if nara_reflect::component_registry(app.world()).is_some() {
                app.ensure_schema::<GridMap3d>()
                    .map_err(|e| PluginError::SetupFailed {
                        plugin: GRIDMAP_3D_PLUGIN_ID,
                        message: e.to_string(),
                    })?;
            }
            Ok(())
        }
        #[cfg(feature = "scene-runtime")]
        nara_scene::register_builtin_scene_component::<GridMap3d>(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: GRIDMAP_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        self.build(app)
    }
}

const MAX_CHUNKS: usize = 4096;
const MAX_BYTES: usize = 80 * 1024 * 1024;
const MAX_REFS: usize = 16384;
fn invalid() -> ComponentCodecError {
    ComponentCodecError::invalid_field("grid", "bounded canonical v2 data with complete pieces")
}
fn codec(e: GridMap3dError) -> ComponentCodecError {
    ComponentCodecError::Message(e.to_string())
}
/// Keep the v2 Bytes wire shape and validate the borrowed payload before copying.
#[derive(Clone)]
struct ChunkBytes(Vec<u8>);
impl ChunkBytes {
    fn from_slice(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
        if bytes.len() != CHUNK_VOLUME * 4 {
            return Err(invalid());
        }
        Ok(Self(bytes.to_vec()))
    }
}
impl SchemaValue for ChunkBytes {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Bytes::value_shape()
    }
    fn decode(value: ComponentValueRef<'_>, _: &str) -> Result<Self, ComponentCodecError> {
        let ComponentValue::Bytes(bytes) = value.as_value() else {
            return Err(invalid());
        };
        Self::from_slice(bytes)
    }
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::Bytes(self.0.clone()))
    }
}
impl PostcardField for ChunkBytes {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _: usize,
        _: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _: usize,
        _: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        Self::from_slice(<&[u8]>::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}
#[derive(Clone, SchemaValue)]
struct ChunkRow {
    coord: GridChunkCoord,
    data: ChunkBytes,
}
#[derive(Clone, SchemaValue)]
struct BindingRow {
    slot: u16,
    material: Option<AssetProductRef>,
    cast_shadow: bool,
    vertex_alpha_as_ao: bool,
}
#[derive(Clone, SchemaValue)]
enum VisualRow {
    #[schema(discriminant = 0)]
    Block {
        shape: GridBlockShape,
        slots: Bytes,
        uv_scale: f32,
        ruleset: Option<u16>,
    },
    #[schema(discriminant = 1)]
    Kit {
        mesh: AssetProductRef,
        pivot_offset: Vec3,
        visual_bounds_overshoot: Vec3,
        double_sided: bool,
    },
}
#[derive(Clone, SchemaValue)]
struct EntryRow {
    id: u16,
    name: String,
    width: u8,
    height: u8,
    depth: u8,
    visual: VisualRow,
    occlusion: Bytes,
    solid_collider: bool,
    walkable_nav: bool,
    cast_shadow: bool,
    blocks_los: bool,
    nav_cover: GridCoverClass,
}
impl From<&GridPaletteEntry> for EntryRow {
    fn from(e: &GridPaletteEntry) -> Self {
        let visual = match e.visual {
            VisualRepr::KitMesh {
                mesh,
                pivot_offset,
                visual_bounds_overshoot,
                double_sided,
            } => VisualRow::Kit {
                mesh,
                pivot_offset,
                visual_bounds_overshoot,
                double_sided,
            },
            v => {
                let (shape, faces, uv_scale) = v.block().unwrap();
                let slots = Bytes(
                    CubeFace::ALL
                        .into_iter()
                        .flat_map(|f| faces.for_face(f).0.to_le_bytes())
                        .collect(),
                );
                let ruleset = if let VisualRepr::AutoTileLogical { ruleset_id, .. } = v {
                    Some(ruleset_id)
                } else {
                    None
                };
                VisualRow::Block {
                    shape,
                    slots,
                    uv_scale,
                    ruleset,
                }
            }
        };
        let mut bytes = Vec::new();
        for (p, faces) in &e.occlusion.0 {
            bytes.extend(p);
            for m in faces {
                bytes.extend([m.coverage_out, m.occlusion_in]);
            }
        }
        let [width, height, depth] = e.footprint;
        Self {
            id: e.id.get(),
            name: e.name.clone(),
            width,
            height,
            depth,
            visual,
            occlusion: Bytes(bytes),
            solid_collider: e.solid_collider,
            walkable_nav: e.walkable_nav,
            cast_shadow: e.cast_shadow,
            blocks_los: e.blocks_los,
            nav_cover: e.nav_cover,
        }
    }
}
impl EntryRow {
    fn decode(self) -> Result<GridPaletteEntry, ComponentCodecError> {
        let visual = match self.visual {
            VisualRow::Kit {
                mesh,
                pivot_offset,
                visual_bounds_overshoot,
                double_sided,
            } => VisualRepr::KitMesh {
                mesh,
                pivot_offset,
                visual_bounds_overshoot,
                double_sided,
            },
            VisualRow::Block {
                shape,
                slots,
                uv_scale,
                ruleset,
            } => {
                if slots.0.len() != 12 {
                    return Err(invalid());
                }
                let [pos_x, neg_x, top, bottom, pos_z, neg_z] = std::array::from_fn(|i| {
                    GridMaterialSlotId(u16::from_le_bytes([slots.0[2 * i], slots.0[2 * i + 1]]))
                });
                let faces = FaceMaterialSlots {
                    top,
                    bottom,
                    pos_x,
                    neg_x,
                    pos_z,
                    neg_z,
                };
                match ruleset {
                    Some(ruleset_id) => VisualRepr::AutoTileLogical {
                        ruleset_id,
                        fallback_shape: shape,
                        faces,
                        uv_scale,
                    },
                    None => VisualRepr::ProceduralBlock {
                        shape,
                        faces,
                        uv_scale,
                    },
                }
            }
        };
        let mut occlusion = PieceOcclusionProfile::default();
        if self.occlusion.0.len() > 19 * CHUNK_VOLUME || !self.occlusion.0.len().is_multiple_of(19)
        {
            return Err(invalid());
        }
        for row in self.occlusion.0.as_chunks::<19>().0 {
            let key = [row[0], row[1], row[2]];
            let faces = std::array::from_fn(|i| FaceOcclusionMask {
                coverage_out: row[3 + i * 2],
                occlusion_in: row[4 + i * 2],
            });
            if occlusion.0.insert(key, faces).is_some() {
                return Err(invalid());
            }
        }
        Ok(GridPaletteEntry {
            id: PaletteId::new(self.id).ok_or_else(invalid)?,
            name: self.name,
            footprint: [self.width, self.height, self.depth],
            visual,
            occlusion,
            solid_collider: self.solid_collider,
            walkable_nav: self.walkable_nav,
            cast_shadow: self.cast_shadow,
            blocks_los: self.blocks_los,
            nav_cover: self.nav_cover,
        })
    }
}
#[derive(Clone, SchemaValue)]
struct RuleRow {
    ruleset_id: u16,
    required: u8,
    forbidden: u8,
    target: u16,
    yaw: u8,
}
#[derive(Schema)]
#[schema(
    id = "nara.GridMap3d",
    version = 2,
    group = "Level",
    default,
    authoring_initial
)]
struct GridRecord {
    cell_size: Vec3,
    topology: GridTopology,
    palette: Vec<EntryRow>,
    bindings: Vec<BindingRow>,
    rules: Vec<RuleRow>,
    chunks: Vec<ChunkRow>,
}
impl Default for GridRecord {
    fn default() -> Self {
        Self {
            cell_size: Vec3::ONE,
            topology: GridTopology::Cube,
            palette: vec![],
            bindings: vec![],
            rules: vec![],
            chunks: vec![],
        }
    }
}
fn budget(
    chunks: usize,
    refs: usize,
    entries: impl Iterator<Item = (usize, usize)>,
) -> Result<(), ComponentCodecError> {
    if chunks > MAX_CHUNKS || refs > MAX_REFS {
        return Err(invalid());
    }
    let mut total = chunks * CHUNK_VOLUME * 4;
    for (name, profile) in entries {
        total = total
            .checked_add(name)
            .and_then(|n| n.checked_add(profile))
            .filter(|n| *n <= MAX_BYTES)
            .ok_or_else(invalid)?;
    }
    Ok(())
}
impl GridRecord {
    fn pack(m: &GridMap3d) -> Result<Self, ComponentCodecError> {
        if m.has_unloaded_chunks() {
            return Err(ComponentCodecError::invalid_field(
                "chunks",
                "a complete GridMap3d (materialize unloaded chunks before saving)",
            ));
        }
        let mut refs = 0;
        m.visit_postcard_references(&mut |_| refs += 1)?;
        budget(
            m.chunks.len(),
            refs,
            m.palette
                .iter()
                .map(|e| (e.name.len(), e.occlusion.0.len() * 19)),
        )?;
        Ok(Self {
            cell_size: m.cell_size,
            topology: m.topology,
            palette: m.palette.iter().map(EntryRow::from).collect(),
            bindings: m
                .palette
                .bindings()
                .map(|b| BindingRow {
                    slot: b.slot.0,
                    material: b.material,
                    cast_shadow: b.cast_shadow,
                    vertex_alpha_as_ao: b.vertex_alpha_as_ao,
                })
                .collect(),
            rules: m
                .rules
                .declarations()
                .iter()
                .map(|r| RuleRow {
                    ruleset_id: r.ruleset_id,
                    required: r.required,
                    forbidden: r.forbidden,
                    target: r.target.get(),
                    yaw: r.yaw as u8,
                })
                .collect(),
            chunks: m
                .chunks
                .iter()
                .map(|(&coord, ch)| ChunkRow {
                    coord,
                    data: ChunkBytes(
                        ch.cells()
                            .iter()
                            .flat_map(|v| v.raw().to_le_bytes())
                            .collect(),
                    ),
                })
                .collect(),
        })
    }
    fn into_map(self) -> Result<GridMap3d, ComponentCodecError> {
        if self.rules.len() > crate::resolve::MAX_FACE_RULES {
            return Err(invalid());
        }
        let refs = self
            .bindings
            .iter()
            .filter(|b| b.material.is_some())
            .count()
            + self
                .palette
                .iter()
                .filter(|e| matches!(e.visual, VisualRow::Kit { .. }))
                .count();
        budget(
            self.chunks.len(),
            refs,
            self.palette
                .iter()
                .map(|e| (e.name.len(), e.occlusion.0.len())),
        )?;
        let mut palette = GridCellPalette::for_topology(self.topology);
        for e in self.palette {
            palette.insert(e.decode()?).map_err(codec)?;
        }
        for b in self.bindings {
            if palette
                .bind(GridMaterialBinding {
                    slot: GridMaterialSlotId(b.slot),
                    material: b.material,
                    cast_shadow: b.cast_shadow,
                    vertex_alpha_as_ao: b.vertex_alpha_as_ao,
                })
                .is_some()
            {
                return Err(invalid());
            }
        }
        let mut m = GridMap3d::new(self.cell_size, self.topology, palette).map_err(codec)?;
        if !self.rules.is_empty() {
            let mut rules = RuleTileResolver::default();
            for row in self.rules {
                rules.rules.push(RuleTile {
                    ruleset_id: row.ruleset_id,
                    required: row.required,
                    forbidden: row.forbidden,
                    target: PaletteId::new(row.target).ok_or_else(invalid)?,
                    yaw: *Yaw4::ALL.get(usize::from(row.yaw)).ok_or_else(invalid)?,
                });
            }
            m.set_rules(rules).map_err(codec)?;
        }
        for row in self.chunks {
            if row.coord.origin().is_none() || m.chunks.contains_key(&row.coord) {
                return Err(invalid());
            }
            let mut chunk = Chunk16::default();
            chunk.dirty = ChunkDirtyDomains::ALL;
            for (i, b) in row.data.0.as_chunks::<4>().0.iter().enumerate() {
                let raw = u32::from_le_bytes(*b);
                if raw != 0 {
                    chunk.write(
                        i,
                        PackedCell::from_raw(raw, m.topology).ok_or_else(invalid)?,
                    );
                }
            }
            if chunk.occupied_count == 0 {
                return Err(invalid());
            }
            m.chunks.insert(row.coord, chunk);
        }
        // Distinct owners cannot claim the same follower because its reverse offset is unique.
        let mut count = 0usize;
        let mut expected = 0usize;
        let mut spans = PieceSpanIndex::default();
        for (p, cell) in m.cells() {
            if let Some(v) = cell.value() {
                let mut span = std::collections::BTreeSet::new();
                m.expand(p, v, |q, want| {
                    if q != p {
                        expected += 1;
                        if m.packed(q) != Some(want) {
                            return Err(GridMap3dError::InvalidPiece(q));
                        }
                        span.insert(q.chunk_coord());
                    }
                    Ok(())
                })
                .map_err(codec)?;
                if !span.is_empty() {
                    span.insert(p.chunk_coord());
                    if span.len() > 1 {
                        spans.insert(p, span);
                    }
                }
            } else {
                count += 1
            }
        }
        if expected != count {
            return Err(invalid());
        }
        m.spans = spans;
        Ok(m)
    }
}
impl Schema for GridMap3d {
    const COMPONENT_ID: &'static str = GridRecord::COMPONENT_ID;
    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        GridRecord::type_schema()
    }
    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        GridRecord::decode_component(value)?.into_map()
    }
    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        GridRecord::pack(self)?.encode_component()
    }
    fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
        self.encode_postcard_with_limits(PostcardLimits::default())
    }
    fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
        Self::decode_postcard_with_limits(bytes, PostcardLimits::default())
    }
    fn encode_postcard_with_limits(
        &self,
        limits: PostcardLimits,
    ) -> Result<Vec<u8>, ComponentCodecError> {
        let bytes = GridRecord::pack(self)?.encode_postcard_with_limits(limits)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        Ok(bytes)
    }
    fn decode_postcard_with_limits(
        bytes: &[u8],
        limits: PostcardLimits,
    ) -> Result<Self, ComponentCodecError> {
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        GridRecord::decode_postcard_with_limits(bytes, limits)?.into_map()
    }
    fn visit_postcard_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        for b in self.palette.bindings() {
            b.material.visit_references(visit)?;
        }
        for e in self.palette.iter() {
            if let VisualRepr::KitMesh { mesh, .. } = e.visual {
                mesh.visit_references(visit)?;
            }
        }
        Ok(())
    }
}
