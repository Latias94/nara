//! Build compatible products and seam bindings for a changed tile neighborhood.
use super::*;
use crate::query::to_h;
use hodox::{
    NavTile3d,
    identity::SurfaceSheetId,
    seam::{CanonicalSeam, SeamBinding, SeamHeightProfile, SeamProvenance},
};
use std::collections::BTreeSet;

// Align T-junctions in producer geometry. Hodox requires exact, opposing half-edges.
// Only the new product and its immediate neighbors can gain or lose a split.
struct Product {
    tile: Arc<NavTile3d>,
    edges: Vec<(BoundaryEdge, Option<SeamSource>, usize)>,
    layers: BTreeMap<Span, Vec<usize>>,
}
// Projection compares finite XZ positions exactly, including signed-zero equality.
type Span = [[u64; 2]; 2];
fn bits(x: f64) -> u64 {
    if x == 0. { 0 } else { x.to_bits() }
}
fn span([a, b]: [DVec3; 2]) -> Span {
    [a, b].map(|p| p.xz().to_array().map(bits))
}

impl Product {
    // Select the peer's slot in height order before applying provenance filters.
    // A slot is local to its original edge, so coincident layers can differ.
    fn candidates(&self, peer: BoundaryEdge, profile: AgentProfile, matches: &mut Vec<usize>) {
        matches.clear();
        let [a, b] = peer.endpoints;
        let Some(layers) = self.layers.get(&span([b, a])) else {
            return;
        };
        let climb = profile.max_climb();
        // The linear difference can cross the admissible band even if both ends miss.
        matches.extend(layers.iter().copied().filter(|&i| {
            let edge = self.edges[i].0;
            let [p, q] = edge.endpoints;
            let (d0, d1) = (p.y - b.y, q.y - a.y);
            d0.min(d1) <= climb
                && d0.max(d1) >= -climb
                && canonical_seam(peer, edge, 0).admits(profile)
        }));
        let n = matches.len();
        if n > 1 {
            let mut rank = 0;
            matches.retain(|&i| {
                let keep = self.edges[i].2 % n == rank;
                rank += 1;
                keep
            });
            // Preserve the original border publication order.
            matches.sort_unstable();
        }
    }
}

#[derive(Default)]
struct BorderCuts {
    positions: Vec<f64>,
    counts: BTreeMap<[u64; 2], usize>,
}
impl BorderCuts {
    fn new(tile: &NavMeshTile3d, side: Side, axis: usize) -> Self {
        let mut index = Self::default();
        for item in &tile.borders[side as usize] {
            let [a, b] = tile.edges[item.data].endpoints.map(|p| p[axis]);
            index.positions.extend([a, b]);
            *index
                .counts
                .entry([bits(a.min(b)), bits(a.max(b))])
                .or_default() += 1;
        }
        index.positions.sort_unstable_by(f64::total_cmp);
        index.positions.dedup();
        index
    }
}

type DirectedEdges = BTreeMap<(u32, u32), (usize, usize)>;
fn index_face(edges: &mut DirectedEdges, i: usize, t: [u32; 3]) {
    for j in 0..3 {
        edges.insert((t[j], t[(j + 1) % 3]), (i, j));
    }
}

impl NavMeshTile3d {
    fn product(
        &self,
        coord: NavTileCoord,
        lookup: &impl Fn(NavTileCoord) -> Option<Arc<NavMeshTile3d>>,
        profile: AgentProfile,
    ) -> Result<Product, NavTileError> {
        let mut points = self.mesh.source_vertices().to_vec();
        let mut triangles = self.mesh.triangles().to_vec();
        let mut parents: Vec<_> = (0..triangles.len() as u32).collect();
        let mut fragments = Vec::new();
        let mut directed = DirectedEdges::new();
        for (i, &face) in triangles.iter().enumerate() {
            index_face(&mut directed, i, face);
        }
        let mut cuts = Vec::new();
        for side in Side::ALL {
            let other = side.neighbor(coord).and_then(lookup);
            let axis = match side {
                Side::West | Side::East => 2,
                _ => 0,
            };
            let borders = other.as_ref().map(|peer| {
                (
                    BorderCuts::new(self, side, axis),
                    BorderCuts::new(peer, side.opposite(), axis),
                )
            });
            for e in &self.borders[side as usize] {
                let edge = self.edges[e.data];
                let [a, b] = edge.endpoints;
                cuts.clear();
                if let Some((local, peer)) = &borders {
                    let (lo, hi) = (a[axis].min(b[axis]), a[axis].max(b[axis]));
                    let begin = peer.positions.partition_point(|&x| x <= lo);
                    let end = peer.positions.partition_point(|&x| x < hi);
                    for &x in &peer.positions[begin..end] {
                        let t = (x - a[axis]) / (b[axis] - a[axis]);
                        if t > 0. && t < 1. {
                            cuts.push((t, x));
                        }
                    }
                    let key = [bits(lo), bits(hi)];
                    let n = local.counts[&key].max(peer.counts.get(&key).copied().unwrap_or(0));
                    for i in 1..n {
                        let x = lo + (hi - lo) * i as f64 / n as f64;
                        cuts.push(((x - a[axis]) / (b[axis] - a[axis]), x));
                    }
                }
                cuts.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
                cuts.dedup();
                let [mut start, end] = self.mesh.edge(edge.edge);
                let source = self
                    .source
                    .as_ref()
                    .and_then(|s| s.edges[edge.edge / 3][edge.edge % 3]);
                // Number fragments from the low end of the source edge, independent
                // of winding, world coordinates and absolute origin.
                let last = cuts.len();
                let ordinal = |i| if a[axis] < b[axis] { i } else { last - i };
                for (index, (t, x)) in cuts.iter().copied().enumerate() {
                    let mut p = a.lerp(b, t);
                    p[axis] = x;
                    let id = points.len() as u32;
                    points.push(p);
                    let (i, j) = directed
                        .remove(&(start, end))
                        .ok_or(NavTileError::OutsideTile(coord))?;
                    let third = triangles[i][(j + 2) % 3];
                    triangles[i] = [start, id, third];
                    triangles.push([id, end, third]);
                    index_face(&mut directed, i, triangles[i]);
                    index_face(
                        &mut directed,
                        triangles.len() - 1,
                        *triangles.last().unwrap(),
                    );
                    parents.push(parents[i]);
                    fragments.push((start, id, source, ordinal(index)));
                    start = id;
                }
                fragments.push((start, end, source, ordinal(last)));
            }
        }
        let edges: Vec<_> = fragments
            .into_iter()
            .map(|(a, b, source, ordinal)| {
                let (face, side) = directed
                    .get(&(a, b))
                    .copied()
                    .expect("boundary fragment retained");
                (
                    BoundaryEdge {
                        endpoints: [points[a as usize], points[b as usize]],
                        edge: face * 3 + side,
                    },
                    source,
                    ordinal,
                )
            })
            .collect();
        let areas = parents
            .iter()
            .map(|&i| {
                hodox::filter::NavAreaId::new(self.mesh.triangle_areas()[i as usize].0).unwrap()
            })
            .collect::<Vec<_>>();
        let tile = NavTile3d::new_with_costs(
            points.into_iter().map(to_h).collect::<Vec<_>>(),
            triangles,
            areas,
            self.mesh.area_costs().map(f64::from),
            profile,
            self.mesh.wall_clearance(),
        )
        .and_then(|tile| tile.with_surface_ids(Some(vec![SurfaceSheetId(0); parents.len()]), None))
        .map_err(|e| NavTileError::Publication(hodox::TransactionError::Surface(e)))?;
        let mut layers = BTreeMap::<Span, Vec<usize>>::new();
        for (i, (edge, _, _)) in edges.iter().enumerate() {
            layers.entry(span(edge.endpoints)).or_default().push(i);
        }
        for ids in layers.values_mut() {
            ids.sort_unstable_by(|&i, &j| {
                let (a, b) = (edges[i].0, edges[j].0);
                a.endpoints[0]
                    .y
                    .total_cmp(&b.endpoints[0].y)
                    .then(a.edge.cmp(&b.edge))
                    .then(i.cmp(&j))
            });
        }
        Ok(Product {
            layers,
            tile: Arc::new(tile),
            edges,
        })
    }
}
fn edge_index(edge: BoundaryEdge) -> (u32, u8) {
    ((edge.edge / 3) as u32, (edge.edge % 3) as u8)
}
fn canonical_seam(a: BoundaryEdge, b: BoundaryEdge, border: u64) -> CanonicalSeam {
    let [p, q] = b.endpoints;
    let provenance = SeamProvenance::ExplicitBorderContract(border);
    CanonicalSeam {
        border,
        interval: [0., 1.],
        sheet: SurfaceSheetId(0),
        provenance,
        outgoing: heights(a.endpoints),
        incoming: heights([q, p]),
    }
}
fn heights([a, b]: [DVec3; 2]) -> SeamHeightProfile {
    SeamHeightProfile::new(vec![(0., a.y), (1., b.y)]).unwrap()
}
impl TiledNavMesh3d {
    pub(in crate::tiled) fn products(
        &self,
        pending: &BTreeMap<NavTileCoord, Option<Arc<NavMeshTile3d>>>,
        owner: TileOwner,
    ) -> Result<
        (
            hodox::NavTransaction<hodox::verim::DVec3>,
            u64,
            AgentProfile,
        ),
        NavTileError,
    > {
        let mut tx = self.runtime.tx();
        let mut next = self.next_border;
        let mut profile = self.profile_bound.then_some(self.runtime.profile);
        for tile in pending.values().flatten() {
            let baked = tile.mesh.agent_profile();
            if !same_envelope(
                *profile.get_or_insert_with(|| self.product_profile(baked)),
                baked,
            ) {
                return Err(NavTileError::IncompatibleEnvelope);
            }
        }
        let profile = profile.unwrap_or(self.runtime.profile);
        let view = self.view();
        let lookup = |c| {
            pending
                .get(&c)
                .cloned()
                .unwrap_or_else(|| self.tiles.get(&c).cloned())
        };
        let adjacent = |c| {
            Side::ALL
                .into_iter()
                .filter_map(move |side| side.neighbor(c))
        };
        let mut products = BTreeMap::new();
        let mut changed = BTreeSet::new();
        for c in pending
            .keys()
            .copied()
            .flat_map(|c| std::iter::once(c).chain(adjacent(c)))
            .collect::<BTreeSet<_>>()
        {
            let Some(input) = lookup(c) else {
                if let Some(previous) = view.tile_owner(c.into()) {
                    tx.retire_tile(c.into(), previous);
                }
                continue;
            };
            let product = input.product(c, &lookup, profile)?;
            if pending.contains_key(&c) || view.tile(c.into()) != Some(product.tile.as_ref()) {
                let id = if pending.contains_key(&c) {
                    owner
                } else {
                    view.tile_owner(c.into()).unwrap_or(owner)
                };
                if input.variants.is_empty() {
                    tx.mount_tile(
                        c.into(),
                        hodox::TilePackage3d::new(product.tile.clone()).with_owner(id),
                    );
                } else {
                    let mut package = hodox::TilePackage3d::new(product.tile.clone());
                    package.owner = Some(id);
                    for (&key, alternative) in &input.variants {
                        package
                            .variants
                            .insert(key, alternative.product(c, &lookup, profile)?.tile);
                    }
                    tx.mount_tile(c.into(), package);
                    if !pending.contains_key(&c)
                        && let Some(selected) = view.tile_variant(c.into())
                    {
                        tx.set_tile_variant(c.into(), selected);
                    }
                }
                changed.insert(c);
            }
            products.insert(c, product);
        }
        let mut matches = Vec::new();
        let mut reciprocal = Vec::new();
        for &c in &changed {
            for peer in adjacent(c) {
                if changed.contains(&peer) && peer < c {
                    continue;
                }
                let Some(other) = lookup(peer) else { continue };
                if let std::collections::btree_map::Entry::Vacant(entry) = products.entry(peer) {
                    entry.insert(other.product(peer, &lookup, profile)?);
                }
                let input = lookup(c).unwrap();
                let (local, remote) = (&products[&c], &products[&peer]);
                reciprocal.clear();
                for (j, &(b, _, _)) in remote.edges.iter().enumerate() {
                    local.candidates(b, profile, &mut matches);
                    // Both indices are visited in ascending order.
                    reciprocal.extend(matches.iter().map(|&i| (j, i)));
                }
                for (i, &(a, src, _)) in local.edges.iter().enumerate() {
                    remote.candidates(a, profile, &mut matches);
                    for &j in &matches {
                        if reciprocal.binary_search(&(j, i)).is_err() {
                            continue;
                        }
                        let (b, dst, _) = remote.edges[j];

                        if let (Some(x), Some(y)) = (&input.source, &other.source)
                            && (!Arc::ptr_eq(&x.identity, &y.identity)
                                || src != dst
                                || src.is_none())
                        {
                            continue;
                        }
                        // Matching above establishes source provenance. Fragment splitting
                        // assigns new local faces, so the resulting products share an explicit
                        // border contract, independent of the original mesh's parent IDs.
                        let seam = canonical_seam(a, b, next);
                        tx.register_seam(SeamBinding {
                            tile_a: c.into(),
                            tile_b: peer.into(),
                            edge_a: edge_index(a),
                            edge_b: edge_index(b),
                            seam,
                        });
                        next = next
                            .checked_add(1)
                            .ok_or(NavTileError::GenerationExhausted(c))?;
                    }
                }
            }
        }
        Ok((tx, next, profile))
    }
}
