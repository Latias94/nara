use crate::{GridCellCoord as P, GridMap3dError as E, *};
use nara_core::DeterministicRng;
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedAnchor {
    pub coord: P,
    pub value: GridCellValue,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResolvedCell {
    #[default]
    Air,
    Unavailable,
    Occupied {
        anchor: ResolvedAnchor,
        local: [u8; 3],
    },
}
impl ResolvedCell {
    pub fn anchor(self) -> Option<ResolvedAnchor> {
        if let Self::Occupied { anchor, .. } = self {
            Some(anchor)
        } else {
            None
        }
    }
}
pub struct ResolverContext<'a> {
    pub(crate) map: &'a GridMap3d,
}
impl ResolverContext<'_> {
    pub fn authored(&self, p: P) -> ResolvedCell {
        let Some((coord, value)) = self.map.anchor_at(p) else {
            return if self.map.residency(p.chunk_coord()) == ChunkResidency::Loaded {
                ResolvedCell::Air
            } else {
                ResolvedCell::Unavailable
            };
        };
        let local = if coord == p {
            [0; 3]
        } else {
            let t = self.map.topology;
            let delta = self
                .map
                .packed(p)
                .unwrap()
                .offset()
                .unwrap()
                .map(|d| -i32::from(d));
            value
                .orientation
                .inverse(t)
                .unwrap()
                .transform_offset(t, delta)
                .unwrap()
                .map(|d| d as u8)
        };
        ResolvedCell::Occupied {
            anchor: ResolvedAnchor { coord, value },
            local,
        }
    }
    pub fn palette(&self) -> &GridCellPalette {
        &self.map.palette
    }
}
pub trait GridResolver {
    fn resolve_cell(&self, context: &ResolverContext<'_>, coord: P) -> ResolvedCell;
}
/// First matching rule wins. Only authored neighbors participate.
#[derive(Clone, Debug)]
pub struct RuleTileResolver<R = Vec<RuleTile>> {
    pub rules: R,
}
impl Default for RuleTileResolver {
    fn default() -> Self {
        Self { rules: Vec::new() }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct RuleTile {
    pub ruleset_id: u16,
    pub required: u8,
    pub forbidden: u8,
    pub target: PaletteId,
    pub yaw: Yaw4,
}
// At most 4,194,304 mask tests, independent of the number of resolved cells.
pub(crate) const MAX_FACE_RULES: usize = 65_536;
type FaceTable = [Option<(PaletteId, GridOrientation)>; 64];

/// Immutable six-face lookup tables. Only the authored declarations are serialized.
#[derive(Clone, Debug, Default)]
pub struct CompiledFaceRules {
    declarations: Vec<RuleTile>,
    tables: BTreeMap<u16, Box<FaceTable>>,
}
impl CompiledFaceRules {
    pub(crate) fn declarations(&self) -> &[RuleTile] {
        &self.declarations
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }
}
fn validate_face_target(palette: &GridCellPalette, target: PaletteId) -> Result<(), E> {
    if palette.topology() != GridTopology::Cube {
        return Err(E::UnsupportedTopology);
    }
    if !palette.get(target).is_some_and(|entry| {
        entry.footprint == [1; 3] && matches!(entry.visual, VisualRepr::ProceduralBlock { .. })
    }) {
        return Err(E::InvalidEntry(target.get()));
    }
    Ok(())
}
impl RuleTileResolver {
    /// Compile up to 65,536 declarations for direct use with a resolver context.
    /// Maps perform this step automatically in [`GridMap3d::set_rules`].
    pub fn compile_faces(self, palette: &GridCellPalette) -> Result<CompiledFaceRules, E> {
        if self.rules.len() > MAX_FACE_RULES {
            return Err(E::EditBudgetExceeded);
        }
        let mut tables = BTreeMap::new();
        for r in &self.rules {
            if (r.required | r.forbidden) > 63 || r.required & r.forbidden != 0 {
                return Err(E::InvalidEntry(r.target.get()));
            }
            validate_face_target(palette, r.target)?;
            let table = tables
                .entry(r.ruleset_id)
                .or_insert_with(|| Box::new([None; 64]));
            for (bits, output) in table.iter_mut().enumerate() {
                let bits = bits as u8;
                if bits & r.required == r.required && bits & r.forbidden == 0 {
                    output.get_or_insert((r.target, GridOrientation::from_yaw4(r.yaw)));
                }
            }
        }
        Ok(CompiledFaceRules {
            declarations: self.rules,
            tables,
        })
    }
}
impl GridResolver for CompiledFaceRules {
    fn resolve_cell(&self, ctx: &ResolverContext<'_>, p: P) -> ResolvedCell {
        let original = ctx.authored(p);
        let Some(mut a) = original.anchor() else {
            return original;
        };
        let Some(VisualRepr::AutoTileLogical { ruleset_id, .. }) =
            ctx.palette().get(a.value.palette_id).map(|e| e.visual)
        else {
            return original;
        };
        let Some(table) = self.tables.get(&ruleset_id) else {
            return original;
        };
        let mut bits = 0usize;
        for f in CubeFace::ALL {
            if p.neighbor(f).and_then(|q| ctx.map.cell(q)).is_some() {
                bits |= 1 << f as u8
            }
        }
        let Some((target, orientation)) = table[bits] else {
            return original;
        };
        if validate_face_target(ctx.palette(), target).is_err() {
            return original;
        }
        a.value.palette_id = target;
        a.value.orientation = orientation;
        ResolvedCell::Occupied {
            anchor: a,
            local: [0; 3],
        }
    }
}
impl GridMap3d {
    pub fn set_rules(&mut self, rules: RuleTileResolver) -> Result<(), E> {
        if self.topology != GridTopology::Cube {
            return Err(E::UnsupportedTopology);
        }
        let rules = rules.compile_faces(&self.palette)?;
        self.rules_revision = crate::map::next(self.rules_revision)?;
        self.rules = rules;
        for ch in self.chunks.values_mut() {
            ch.dirty = ChunkDirtyDomains::ALL
        }
        Ok(())
    }
    pub fn resolver_context(&self) -> ResolverContext<'_> {
        ResolverContext { map: self }
    }
    pub fn resolve_cell(&self, p: P) -> ResolvedCell {
        self.rules.resolve_cell(&self.resolver_context(), p)
    }
}

/// A dual tile is a separate draw at a half-cell offset. It never substitutes
/// for a logic anchor in collision, navigation or a chunk snapshot.
#[derive(Clone, Debug)]
pub struct DualGrid25dResolver {
    pub tiles: [PaletteId; 19],
}
impl DualGrid25dResolver {
    pub fn resolve(
        &self,
        map: &GridMap3d,
        origin: P,
        matcher: impl Fn(GridCellValue) -> bool,
    ) -> Result<Option<(ResolvedDualCell, GridCellValue)>, E> {
        let Some(cell) = resolve_cube_dual_cell(map, origin, matcher)? else {
            return Ok(None);
        };
        let id = self.tiles[cell.tile.canonical_id as usize];
        validate_target(map.palette(), id)?;
        Ok(Some((
            cell,
            GridCellValue {
                orientation: cell.tile.orientation,
                ..GridCellValue::new(id)
            },
        )))
    }
}

fn validate_target(palette: &GridCellPalette, id: PaletteId) -> Result<(), E> {
    let entry = palette.get(id).ok_or(E::UnknownEntry(id.get()))?;
    if entry.footprint != [1; 3] || matches!(entry.visual, VisualRepr::AutoTileLogical { .. }) {
        return Err(E::InvalidEntry(id.get()));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RulePredicate {
    #[default]
    Any,
    Occupied,
    Empty,
    /// Both authored entries have the same AutoTileLogical ruleset ID.
    SameLogicalGroup,
    HasPalette(PaletteId),
    /// Matches air and other palette IDs. Unavailable cells match only Any.
    NotPalette(PaletteId),
    HasLayer(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleSymmetry {
    Fixed,
    Yaw4,
    D4,
}

#[derive(Clone, Debug)]
pub struct RuleTile3d {
    pub ruleset_id: u16,
    /// Higher priorities win. Ties follow declaration order, then yaw before reflected yaw.
    pub priority: i32,
    pub symmetry: RuleSymmetry,
    /// Indexed by [dx + 1][dy + 1][dz + 1], including the center.
    pub predicates: [[[RulePredicate; 3]; 3]; 3],
    pub target: PaletteId,
}
impl RuleTile3d {
    pub fn new(ruleset_id: u16, target: PaletteId, symmetry: RuleSymmetry) -> Self {
        Self {
            ruleset_id,
            priority: 0,
            symmetry,
            predicates: [[[RulePredicate::Any; 3]; 3]; 3],
            target,
        }
    }
}

// Each bit represents a candidate in priority order. A sample intersects all
// surviving candidates at once, even for a fully populated 3×3×3 rule.
#[derive(Clone, Debug, Default)]
struct PredicateMasks {
    constrained: u128,
    occupied: u128,
    empty: u128,
    same: u128,
    palette: BTreeMap<PaletteId, u128>,
    except: BTreeMap<PaletteId, u128>,
    layer: BTreeMap<u8, u128>,
}
impl PredicateMasks {
    fn add(&mut self, predicate: RulePredicate, bit: u128) {
        use RulePredicate::*;
        self.constrained |= bit;
        match predicate {
            Any => unreachable!(),
            Occupied => self.occupied |= bit,
            Empty => self.empty |= bit,
            SameLogicalGroup => self.same |= bit,
            HasPalette(id) => *self.palette.entry(id).or_default() |= bit,
            NotPalette(id) => {
                self.occupied |= bit;
                self.empty |= bit;
                *self.except.entry(id).or_default() |= bit;
            }
            HasLayer(l) => *self.layer.entry(l).or_default() |= bit,
        }
    }
    fn matching(&self, ctx: &ResolverContext<'_>, point: Option<P>, group: u16) -> u128 {
        let any = !self.constrained;
        let Some(p) = point else {
            return any | self.empty;
        };
        let Some(v) = ctx.map.cell(p) else {
            return if ctx.map.residency(p.chunk_coord()) == ChunkResidency::Loaded {
                any | self.empty
            } else {
                any
            };
        };
        let id = v.palette_id;
        let mut hits = any
            | self.occupied
            | self.palette.get(&id).copied().unwrap_or(0)
            | self.layer.get(&v.layer).copied().unwrap_or(0);
        if self.same != 0 && logical_group(ctx.palette(), id) == Some(group) {
            hits |= self.same;
        }
        hits & !self.except.get(&id).copied().unwrap_or(0)
    }
}
fn logical_group(palette: &GridCellPalette, id: PaletteId) -> Option<u16> {
    match palette.get(id)?.visual {
        VisualRepr::AutoTileLogical { ruleset_id, .. } => Some(ruleset_id),
        _ => None,
    }
}
#[derive(Clone, Debug, Default)]
struct RuleGroup {
    samples: BTreeMap<[i32; 3], PredicateMasks>,
    outputs: Vec<(PaletteId, GridOrientation)>,
}
#[derive(Clone, Debug)]
pub struct CompiledRules(BTreeMap<u16, RuleGroup>);

impl RuleTileResolver {
    /// Compile once per kit. Each ruleset has a 128-bit candidate budget after
    /// expansion. Resolution reads at most 27 authored positions and allocates nothing.
    pub fn compile(
        palette: &GridCellPalette,
        mut rules: Vec<RuleTile3d>,
    ) -> Result<RuleTileResolver<CompiledRules>, E> {
        rules.sort_by_key(|r| std::cmp::Reverse(r.priority));
        let mut groups = BTreeMap::<u16, RuleGroup>::new();
        for rule in rules {
            validate_target(palette, rule.target)?;
            let group = groups.entry(rule.ruleset_id).or_default();
            let count = match rule.symmetry {
                RuleSymmetry::Fixed => 1,
                RuleSymmetry::Yaw4 => 4,
                RuleSymmetry::D4 => 8,
            };
            for i in 0..count {
                let rotation = crate::dual_grid::d4_orientation(i);
                let bit = 1u128
                    .checked_shl(group.outputs.len() as u32)
                    .ok_or(E::EditBudgetExceeded)?;
                group.outputs.push((rule.target, rotation));
                for d in P::new(-1, -1, -1).through(P::new(1, 1, 1)) {
                    let [x, y, z] = d.array().map(|n| (n + 1) as usize);
                    let test = rule.predicates[x][y][z];
                    if test != RulePredicate::Any {
                        let offset = rotation
                            .transform_offset(GridTopology::Cube, d.array())
                            .ok_or(E::InvalidOrientation)?;
                        group.samples.entry(offset).or_default().add(test, bit);
                    }
                }
            }
        }
        Ok(RuleTileResolver {
            rules: CompiledRules(groups),
        })
    }
}
impl GridResolver for RuleTileResolver<CompiledRules> {
    fn resolve_cell(&self, ctx: &ResolverContext<'_>, p: P) -> ResolvedCell {
        let original = ctx.authored(p);
        let Some(mut anchor) = original.anchor() else {
            return original;
        };
        let Some(id) = logical_group(ctx.palette(), anchor.value.palette_id) else {
            return original;
        };
        let Some(group) = self.rules.0.get(&id) else {
            return original;
        };
        let mut candidates = u128::MAX >> (128 - group.outputs.len());
        for (&offset, masks) in &group.samples {
            candidates &= masks.matching(ctx, p.checked_add(offset), id);
            if candidates == 0 {
                return original;
            }
        }
        let (target, orientation) = group.outputs[candidates.trailing_zeros() as usize];
        // A resolver may be reused with a different palette.
        if ctx.map.topology() != GridTopology::Cube
            || validate_target(ctx.palette(), target).is_err()
        {
            return original;
        }
        anchor.value.palette_id = target;
        anchor.value.orientation = orientation;
        ResolvedCell::Occupied {
            anchor,
            local: [0; 3],
        }
    }
}

impl ResolvedChunkSnapshot {
    /// Capture a caller-supplied, immutable ruleset. The publication token tracks
    /// map dependencies. Callers replacing an external resolver must retire its jobs.
    pub fn capture_with_resolver(
        map: &GridMap3d,
        chunk: GridChunkCoord,
        resolver: &(impl GridResolver + ?Sized),
    ) -> Result<Self, E> {
        let token = map.publication_token(chunk)?;
        let base = chunk.origin().ok_or(E::CoordinateOverflow)?;
        // Project just the 18³ window into the ordinary snapshot builder. Its
        // rules are empty. Every decision, including halo decisions, sees the
        // original map (radius two) and never another decision's output.
        // This private view shares the source identity. Capturing must not
        // allocate a new map incarnation or clone unrelated chunks.
        let mut view = GridMap3d {
            topology: map.topology,
            cell_size: map.cell_size,
            palette: GridCellPalette::for_topology(map.topology),
            chunks: BTreeMap::new(),
            ledger: ChunkLedger::default(),
            spans: PieceSpanIndex::default(),
            map_incarnation: map.map_incarnation,
            rollback_epoch: map.rollback_epoch,
            palette_revision: map.palette_revision,
            rules_revision: map.rules_revision,
            rules: CompiledFaceRules::default(),
        };
        let ctx = map.resolver_context();
        for offset in P::new(-1, -1, -1).through(P::new(16, 16, 16)) {
            let Some(p) = base.checked_add(offset.array()) else {
                continue;
            };
            let c = p.chunk_coord();
            let Some(packed) = map.packed(p) else {
                if map.residency(c) == ChunkResidency::Unloaded {
                    view.ledger
                        .stamps
                        .entry(c)
                        .or_insert_with(|| map.ledger.stamp(c));
                }
                continue;
            };
            let (owner, source) = map.anchor_at(p).ok_or(E::InvalidPiece(p))?;
            let value = if logical_group(map.palette(), source.palette_id).is_some() {
                let ResolvedCell::Occupied {
                    anchor,
                    local: [0, 0, 0],
                } = resolver.resolve_cell(&ctx, p)
                else {
                    return Err(E::InvalidPiece(p));
                };
                if anchor.coord != p {
                    return Err(E::InvalidPiece(p));
                }
                if anchor.value != source {
                    validate_target(map.palette(), anchor.value.palette_id)?;
                }
                anchor.value
            } else {
                source
            };
            let entry = map.entry(value)?;
            if view.palette.get(entry.id).is_none() {
                if let Some((_, faces, _)) = entry.visual.block() {
                    for f in CubeFace::ALL {
                        view.palette.bind(map.palette.binding(faces.for_face(f)));
                    }
                }
                view.palette.insert(entry.clone())?;
            }
            // A follower may refer to an anchor beyond the sampling window.
            view.chunks
                .entry(owner.chunk_coord())
                .or_default()
                .write(owner.index(), PackedCell::anchor(value));
            if owner != p {
                view.chunks.entry(c).or_default().write(p.index(), packed);
            }
        }
        let mut snapshot = view.snapshot(chunk)?;
        snapshot.token = token;
        Ok(snapshot)
    }
}

/// Run offline or on a worker with an immutable borrow of the destination.
/// The caller owns commit, conflict handling and the inverse receipt.
pub trait WfcGridProducer: Send + Sync {
    fn produce(
        &self,
        map: &GridMap3d,
        min: P,
        max: P,
        seed: u64,
    ) -> Result<GridMap3dPatch, WfcError>;
}

#[derive(Debug, thiserror::Error)]
pub enum WfcError {
    #[error(transparent)]
    Grid(#[from] E),
    #[error("expected 1..=63 ordinary tiles and one fallback")]
    InvalidKitSize,
    #[error("region must have ordered inclusive bounds")]
    InvalidRegion,
    #[error("disconnected entrances in tile {0:?}")]
    Disconnected(PaletteId),
    #[error("fallback cannot satisfy the seam at {0:?}")]
    Contradiction(P),
}

/// Face order follows CubeFace::ALL in the piece's local frame. Zero seals a
/// face. Equal nonzero labels mate walkable entrances on opposing faces.
#[derive(Clone, Debug)]
pub struct WfcPiece {
    pub value: GridCellValue,
    pub sockets: [u16; 6],
    /// Undirected traversable paths supplied by the kit author or navigation bake.
    pub internal_paths: Vec<[CubeFace; 2]>,
}
impl WfcPiece {
    /// Flood the internal path graph. Closed faces cannot bridge two islands.
    pub fn validate_connectivity(&self) -> Result<(), WfcError> {
        let open = CubeFace::ALL
            .into_iter()
            .filter(|&f| self.sockets[f as usize] != 0)
            .fold(0u8, |bits, f| bits | (1 << f as u8));
        let mut reached = open.isolate_lowest_one();
        while reached != open {
            let before = reached;
            for &[a, b] in &self.internal_paths {
                let edge = (1 << a as u8) | (1 << b as u8);
                if edge & reached != 0 {
                    reached |= edge & open;
                }
            }
            if reached == before {
                return Err(WfcError::Disconnected(self.value.palette_id));
            }
        }
        Ok(())
    }
}

/// Uniform-weight reference WFC for inclusive boxes of up to 4096 cells.
/// Only seams inside the box constrain the solve. The last bit is reserved
/// for a repair piece and never participates in a random choice.
#[derive(Clone, Debug)]
pub struct DeterministicWfcSolver {
    values: Vec<GridCellValue>,
    compatible: Vec<[u64; 6]>,
    fallback: u64,
}
impl DeterministicWfcSolver {
    pub fn new(mut pieces: Vec<WfcPiece>, fallback: WfcPiece) -> Result<Self, WfcError> {
        if !(1..=63).contains(&pieces.len()) {
            return Err(WfcError::InvalidKitSize);
        }
        let repair = 1u64 << pieces.len();
        pieces.push(fallback);
        let mut sockets = Vec::with_capacity(pieces.len());
        for piece in &pieces {
            piece.validate_connectivity()?;
            let mut world = [0; 6];
            for f in CubeFace::ALL {
                world[piece.value.orientation.rotate_cube_face(f) as usize] =
                    piece.sockets[f as usize];
            }
            sockets.push(world);
        }
        let compatible = sockets
            .iter()
            .map(|a| {
                CubeFace::ALL.map(|f| {
                    let mut allowed = 0;
                    for (i, b) in sockets.iter().enumerate() {
                        if a[f as usize] == b[f.opposite() as usize] {
                            allowed |= 1u64 << i;
                        }
                    }
                    allowed
                })
            })
            .collect();
        Ok(Self {
            values: pieces.into_iter().map(|p| p.value).collect(),
            compatible,
            fallback: repair,
        })
    }

    fn propagate(
        &self,
        domains: &mut BTreeMap<P, u64>,
        queue: &mut VecDeque<P>,
    ) -> Result<(), WfcError> {
        while let Some(p) = queue.pop_front() {
            let domain = domains[&p];
            for f in CubeFace::ALL {
                let Some(q) = p.neighbor(f) else { continue };
                let Some(other) = domains.get_mut(&q) else {
                    continue;
                };
                let mut options = domain;
                let mut allowed = 0;
                while options != 0 {
                    allowed |= self.compatible[options.trailing_zeros() as usize][f as usize];
                    options &= options - 1;
                }
                let mut next = *other & allowed;
                if next == 0 {
                    // Retry just this cell. Every repair is propagated like any
                    // other singleton, so a bad repair never leaves a broken seam.
                    next = allowed & self.fallback;
                    if next == 0 {
                        // The opposite side may be the only legal repair.
                        let repair = self.compatible[self.values.len() - 1][f as usize];
                        if domain == self.fallback || repair & *other == 0 {
                            return Err(WfcError::Contradiction(q));
                        }
                        domains.insert(p, self.fallback);
                        queue.push_back(p);
                        break;
                    }
                }
                if next != *other {
                    *other = next;
                    queue.push_back(q);
                }
            }
        }
        Ok(())
    }
}
impl WfcGridProducer for DeterministicWfcSolver {
    fn produce(
        &self,
        map: &GridMap3d,
        min: P,
        max: P,
        seed: u64,
    ) -> Result<GridMap3dPatch, WfcError> {
        if map.topology() != GridTopology::Cube {
            return Err(E::UnsupportedTopology.into());
        }
        if !min.inside(min, max) {
            return Err(WfcError::InvalidRegion);
        }
        for &v in &self.values {
            if map.entry(v)?.footprint != [1; 3] {
                return Err(E::MultiCellRequiresPlacePiece.into());
            }
        }
        let mut domains = BTreeMap::new();
        for p in min.through(max) {
            if domains.len() == CHUNK_VOLUME {
                return Err(E::EditBudgetExceeded.into());
            }
            if map.residency(p.chunk_coord()) == ChunkResidency::Unloaded {
                return Err(E::ChunkUnloaded(p.chunk_coord()).into());
            }
            // set_cell replaces entire owners. Never erase a piece outside the box.
            if let Some(v) = map.cell(p)
                && map.entry(v)?.footprint != [1; 3]
            {
                return Err(E::MultiCellRequiresPlacePiece.into());
            }
            domains.insert(p, self.fallback - 1);
        }
        let mut rng = DeterministicRng::from_seed(seed);
        let mut queue = domains.keys().copied().collect();
        loop {
            self.propagate(&mut domains, &mut queue)?;
            // BTreeMap order breaks equal-entropy ties independently of the host.
            let Some((&p, options)) = domains
                .iter_mut()
                .filter(|(_, m)| m.count_ones() > 1)
                .min_by_key(|(_, m)| m.count_ones())
            else {
                break;
            };
            for _ in 0..rng.next_u32_bounded(options.count_ones()) {
                *options &= *options - 1;
            }
            *options = options.isolate_lowest_one();
            queue.push_back(p);
        }
        let mut patch = GridMap3dPatch::new();
        for (p, mask) in domains {
            patch.set_cell(map, p, self.values[mask.trailing_zeros() as usize])?;
        }
        Ok(patch)
    }
}
