use crate::*;
use blake3::Hasher;

impl TacticalGridGraph {
    /// Combine with terrain digests in replay state. Never invalidates terrain caches.
    pub fn dynamic_edge_digest(&self) -> [u8; 32] {
        use TacticalMoveKind::*;
        let mut hash = Hasher::new();
        hash.update(b"nara.GridMap3d.dynamic-edges.v1");
        for edge in self.dynamic_edges().values() {
            hash.update(&edge.id.0.to_le_bytes());
            for span in [edge.from, edge.to] {
                hash.update(&span.column.a.to_le_bytes());
                hash.update(&span.column.b.to_le_bytes());
                hash.update(&span.floor_substeps.to_le_bytes());
            }
            let (tag, gap, height) = match edge.move_kind {
                Walk => (0, 0, 0),
                StepUp(n) => (1, 0, n),
                DropDown(n) => (2, 0, n),
                JumpGap {
                    horizontal,
                    dy_substeps,
                } => (3, horizontal, dy_substeps as u32),
                Ladder => (4, 0, 0),
            };
            hash.update(&[u8::from(edge.bidirectional), tag, gap]);
            hash.update(&height.to_le_bytes());
        }
        *hash.finalize().as_bytes()
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Domain {
    Authored,
    Render,
    Collision,
    Nav,
    Tactical,
}
fn canonical_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}
fn shape(h: &mut Hasher, s: GridBlockShape) {
    use GridBlockShape::*;
    let (tag, data) = match s {
        Solid => (0, 0),
        Slab { height } => (1, canonical_bits(height)),
        Slope => (2, 0),
        Stairs { steps } => (3, u32::from(steps)),
        BridgeDeck { thickness } => (4, canonical_bits(thickness)),
        CornerInner => (5, 0),
        CornerOuter => (6, 0),
    };
    h.update(&[tag]);
    h.update(&data.to_le_bytes());
}
impl GridPaletteEntry {
    pub fn hash_render(&self) -> [u8; 32] {
        self.semantic(Domain::Render)
    }
    pub fn hash_collision(&self) -> [u8; 32] {
        self.semantic(Domain::Collision)
    }
    pub fn hash_nav(&self) -> [u8; 32] {
        self.semantic(Domain::Nav)
    }
    pub fn hash_tactical(&self) -> [u8; 32] {
        self.semantic(Domain::Tactical)
    }
    fn semantic(&self, d: Domain) -> [u8; 32] {
        let mut h = Hasher::new();
        h.update(b"nara.GridMap3d.entry.v2");
        h.update(&[d as u8]);
        h.update(&self.footprint);
        if d == Domain::Authored {
            h.update(&(self.name.len() as u64).to_le_bytes());
            h.update(self.name.as_bytes());
        }
        h.update(&[self.solid_collider as u8]);
        if matches!(d, Domain::Nav | Domain::Tactical | Domain::Authored) {
            h.update(&[self.walkable_nav as u8]);
        }
        if matches!(d, Domain::Tactical | Domain::Authored) {
            h.update(&[self.nav_cover as u8, self.blocks_los as u8]);
        }
        let render = matches!(d, Domain::Render | Domain::Authored);
        if render {
            h.update(&[self.cast_shadow as u8]);
        }
        if let Some((s, faces, uv)) = self.visual.block() {
            shape(&mut h, s);
            if render {
                for f in CubeFace::ALL {
                    h.update(&faces.for_face(f).0.to_le_bytes());
                }
                h.update(&canonical_bits(uv).to_le_bytes());
            }
            if let VisualRepr::AutoTileLogical { ruleset_id, .. } = self.visual {
                h.update(&[1]);
                h.update(&ruleset_id.to_le_bytes());
            } else {
                h.update(&[0]);
            }
        } else if let VisualRepr::KitMesh {
            mesh,
            pivot_offset,
            visual_bounds_overshoot,
            double_sided,
        } = self.visual
        {
            h.update(&[7]);
            h.update(&mesh.to_bytes());
            for x in pivot_offset.to_array() {
                h.update(&canonical_bits(x).to_le_bytes());
            }
            if render {
                h.update(&[double_sided as u8]);
                for x in visual_bounds_overshoot.to_array() {
                    h.update(&canonical_bits(x).to_le_bytes());
                }
            }
        }
        for (local, masks) in &self.occlusion.0 {
            h.update(local);
            for m in masks {
                h.update(&[m.coverage_out, m.occlusion_in]);
            }
        }
        *h.finalize().as_bytes()
    }
}
impl GridMap3d {
    pub fn chunk_authored_digest(&self, c: GridChunkCoord) -> [u8; 32] {
        self.digest(c, Domain::Authored)
    }
    pub fn chunk_render_digest(&self, c: GridChunkCoord) -> [u8; 32] {
        self.digest(c, Domain::Render)
    }
    pub fn chunk_collision_digest(&self, c: GridChunkCoord) -> [u8; 32] {
        self.digest(c, Domain::Collision)
    }
    pub fn chunk_nav_digest(&self, c: GridChunkCoord) -> [u8; 32] {
        self.digest(c, Domain::Nav)
    }
    pub fn chunk_tactical_digest(&self, c: GridChunkCoord) -> [u8; 32] {
        self.digest(c, Domain::Tactical)
    }
    fn digest(&self, c: GridChunkCoord, d: Domain) -> [u8; 32] {
        let mut h = Hasher::new();
        h.update(b"nara.GridMap3d.chunk.v2");
        h.update(&[d as u8, self.topology as u8]);
        for x in c.array() {
            h.update(&x.to_le_bytes());
        }
        for x in self.cell_size.to_array() {
            h.update(&canonical_bits(x).to_le_bytes());
        }
        let mut cache = std::collections::BTreeMap::new();
        if let Some(base) = c.origin() {
            let range = if d == Domain::Authored {
                0..=15
            } else {
                -1..=16
            };
            for z in range.clone() {
                for y in range.clone() {
                    for x in range.clone() {
                        let Some(p) = base.checked_add([x, y, z]) else {
                            continue;
                        };
                        let Some(cell) = self.packed(p) else { continue };
                        let (a, v) = if d == Domain::Authored {
                            self.anchor_at(p).unwrap()
                        } else {
                            let a = self.resolve_cell(p).anchor().unwrap();
                            (a.coord, a.value)
                        };
                        for n in p.array().into_iter().chain(a.array()) {
                            h.update(&n.to_le_bytes());
                        }
                        if d == Domain::Authored {
                            h.update(&cell.raw().to_le_bytes());
                        }
                        h.update(&PackedCell::anchor(v).raw().to_le_bytes());
                        let hash = cache.entry(v.palette_id).or_insert_with(|| {
                            let e = self.palette.get(v.palette_id).unwrap();
                            let mut h = Hasher::new();
                            h.update(&e.semantic(d));
                            if matches!(d, Domain::Authored | Domain::Render)
                                && let Some((_, faces, _)) = e.visual.block()
                            {
                                for f in CubeFace::ALL {
                                    let b = self.palette.binding(faces.for_face(f));
                                    h.update(&[
                                        b.cast_shadow as u8,
                                        b.vertex_alpha_as_ao as u8,
                                        b.material.is_some() as u8,
                                    ]);
                                    h.update(&b.material.map_or([0; 32], |r| r.to_bytes()));
                                }
                            }
                            *h.finalize().as_bytes()
                        });
                        h.update(hash);
                    }
                }
            }
        }
        *h.finalize().as_bytes()
    }
}
