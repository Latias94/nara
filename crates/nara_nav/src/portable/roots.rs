use super::*;
use crate::runtime::{History, PolicyEdit, ProductSource, Recipe, RetainedRoot, Runtime};
use hodox::{NavSnapshot, NavWorld, PortalChange, PortalDelta, PortalId, SurfacePoint};
use hodox_cook::{CookedBundle, CookedTile, ProfileProduct, TileGridSpec, TileKey};

#[derive(Default)]
pub(super) struct Catalog<V, const D: usize> {
    indices: HashMap<*const NavSnapshot<V>, usize>,
    roots: Vec<Arc<NavSnapshot<V>>>,
    digests: Vec<Option<[u8; 32]>>,
    bundles: BTreeMap<[u8; 32], Arc<CookedBundle<D>>>,
    installed: Option<Arc<CookedBundle<D>>>,
    grid: Option<TileGridSpec>,
}
impl<V, const D: usize> Catalog<V, D> {
    fn register(&mut self, root: Arc<NavSnapshot<V>>, digest: Option<[u8; 32]>) {
        self.indices.insert(Arc::as_ptr(&root), self.roots.len());
        self.roots.push(root);
        self.digests.push(digest);
    }
}
// Extract the real decision roots without disturbing the caller's authority.
// In v1 a staged entry reserves the next two catalog IDs for cancel and accept.
// Policy edits and recipes reference those IDs just like ordinary roots.
fn branches<V: SurfacePoint>(world: &mut NavWorld<V>) -> Result<Option<NavWorld<V>>> {
    let Some(token) = world.provisional_token() else {
        return Ok(None);
    };
    let mut next = fork(&world.capture());
    let accept = next.provisional_token().ok_or(Invalid)?;
    next.finalize_provisional(&accept).map_err(|_| Invalid)?;
    world.cancel_provisional(&token).map_err(|_| Invalid)?;
    Ok(Some(next))
}
impl Wire for PortalId {
    fn write(&self, w: &mut Writer) -> Result<()> {
        match self {
            Self::Seam(b, d) => {
                w.put(&0u8)?;
                w.put(&(*b, *d))
            }
            Self::IslandSeam(i, b, d) => {
                w.put(&1u8)?;
                w.put(i)?;
                w.put(&(*b, *d))
            }
            Self::Segment(k, n, d) => {
                w.put(&2u8)?;
                w.put(k)?;
                w.put(&(*n, *d))
            }
            Self::Link(k, d) => {
                w.put(&3u8)?;
                w.put(&(*k, *d))
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.get::<u8>()? {
            0 => Ok(Self::Seam(r.get()?, r.get()?)),
            1 => Ok(Self::IslandSeam(r.get()?, r.get()?, r.get()?)),
            2 => Ok(Self::Segment(r.get()?, r.get()?, r.get()?)),
            3 => Ok(Self::Link(r.get()?, r.get()?)),
            _ => Err(Invalid),
        }
    }
}
fn fork<V: SurfacePoint>(root: &Arc<NavSnapshot<V>>) -> NavWorld<V> {
    let mut world = NavWorld::new();
    world.restore(root);
    world
}
// Package bases (including inactive variants), never the currently carved overlay.
fn assemble<V: SurfacePoint, const D: usize>(
    world: &NavWorld<V>,
    catalog: &Catalog<V, D>,
) -> Result<CookedBundle<D>> {
    // A template contributes authoring metadata only. Every product, including
    // inactive variants, comes from the particular root being serialized.
    let template = catalog.installed.as_deref();
    let mut bundle = CookedBundle {
        grid: template
            .map(|b| b.grid)
            .or(catalog.grid)
            .unwrap_or(crate::asset::SURFACE_GRID),
        profiles: template.map(|b| b.profiles.clone()).unwrap_or_default(),
        tiles: Default::default(),
        seams: template.map(|b| b.seams.clone()).unwrap_or_default(),
        links: template.map(|b| b.links.clone()).unwrap_or_default(),
        debug_symbols: None,
    };
    let profile_key = |p: &ProfileProduct| {
        let a = p.profile;
        (
            [a.radius(), a.height(), a.max_climb(), a.max_slope_rad()].map(f64::to_bits),
            p.wall_clearance == id::WallClearanceConvention::ErodedAgentCenter,
        )
    };
    let mut indices = bundle
        .profiles
        .iter()
        .enumerate()
        .map(|(i, p)| (profile_key(p), i))
        .collect::<BTreeMap<_, _>>();
    let state = world.logical_state();
    check(state.provisional.is_none())?;
    for (&(island, coord), tile) in &state.tiles {
        for (variant, t) in std::iter::once((id::TileVariantId(0), &tile.package.base))
            .chain(tile.package.variants.iter().map(|(&v, t)| (v, t)))
        {
            let key = TileKey {
                island,
                coord,
                variant,
            };

            let product = ProfileProduct {
                profile: t.profile(),
                wall_clearance: t.wall_convention(),
            };
            let index = *indices.entry(profile_key(&product)).or_insert_with(|| {
                bundle.profiles.push(product);
                bundle.profiles.len() - 1
            });
            let vertices = t
                .vertices()
                .iter()
                .map(|v| {
                    let p = v.xyz();
                    std::array::from_fn(|i| {
                        if i == 0 {
                            p.x
                        } else if i == D - 1 {
                            p.z
                        } else {
                            p.y
                        }
                    })
                })
                .collect::<Vec<_>>();
            let vertex_sources = template
                .and_then(|b| b.tiles.get(&key))
                .filter(|base| base.vertices == vertices && base.triangles == t.triangles())
                .map(|base| base.vertex_sources.clone())
                .unwrap_or_else(|| (0..vertices.len() as u64).map(|i| i << 32 | i).collect());
            bundle.tiles.insert(
                key,
                CookedTile {
                    profile_index: index as u32,
                    vertex_sources,
                    vertices,
                    triangles: t.triangles().to_vec(),
                    areas: t.areas().to_vec(),
                    area_costs: *t.cooked_costs(),
                    logical_faces: t.logical_faces().to_vec(),
                    sheets: t.sheets().to_vec(),
                },
            );
        }
    }
    // Product order is canonical even when tiles arrived in a different order.
    let mut remap = vec![0; bundle.profiles.len()];
    for (canonical, &original) in indices.values().enumerate() {
        remap[original] = canonical as u32;
    }
    bundle.profiles.sort_by_key(profile_key);
    for tile in bundle.tiles.values_mut() {
        tile.profile_index = remap[tile.profile_index as usize];
    }
    Ok(bundle)
}
fn charge_rebuild<const D: usize>(
    budget: &mut BinaryBudget,
    bundle: &CookedBundle<D>,
) -> Result<()> {
    // Product bytes are interned. Runtime geometry is rebuilt once per frame.
    for tile in bundle.tiles.values() {
        budget
            .charge(tile.vertices.len() as u64 * 64 + tile.triangles.len() as u64 * 256)
            .map_err(|_| Limit)?;
    }
    Ok(())
}
macro_rules! dimension {
    ($v:ty,$d:literal,$field:ident,$kind:ident,$export:ident,$restore:ident) => {
        impl Catalog<$v, $d> {
            fn checkpoint(
                &self,
                world: &NavWorld<$v>,
            ) -> Result<(CookedBundle<$d>, PortableCheckpoint)> {
                let bundle = assemble(world, self)?;
                let cp = hodox_cook::$export(world, &bundle)?;
                Ok((bundle, cp))
            }
            fn write_frame(w: &mut Writer, world: &NavWorld<$v>) -> Result<()> {
                // HODXBN requires a product. An unloaded grid can still retain
                // revisions, obstacle inputs and an origin between streaming batches.
                let empty = world.view().tiles().is_empty();
                w.put(&empty)?;
                if empty {
                    let state = world.logical_state();
                    check(
                        state.links.is_empty()
                            && state.seams.is_empty()
                            && state.dirty_queue.is_empty(),
                    )?;
                    w.put(&state.origin)?;
                    w.put(&state.topology)?;
                    w.put(&state.pose)?;
                    w.put(&state.admission)?;
                    w.put(&state.next_link_id)?;
                    w.put(&state.next_group)?;
                    w.put(&state.connectivity_complete)?;
                    w.put(&state.islands)?;
                    w.put(&state.retired_islands)?;
                    return w.put(&state.obstacles);
                }
                let (bundle, cp) = w.tables.$field.checkpoint(world)?;
                let bytes = cp.encode()?;
                PortableCheckpoint::decode_with_budget(&bytes, &mut w.budget)?;
                w.blob(&bytes)?;
                charge_rebuild(&mut w.budget, &bundle)?;
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    w.tables.$field.bundles.entry(cp.meta.bundle_digest)
                {
                    let bytes = bundle.encode()?;
                    entry.insert(Arc::new(bundle));
                    w.bundle::<$d>(&bytes)?;
                }
                Ok(())
            }
            fn read_frame(r: &mut Reader<'_>) -> Result<(NavWorld<$v>, Option<[u8; 32]>)> {
                if r.get()? {
                    let mut state = NavWorld::<$v>::new().logical_state();
                    state.origin = r.get()?;
                    state.topology = r.get()?;
                    state.pose = r.get()?;
                    state.admission = r.get()?;
                    state.next_link_id = r.get()?;
                    state.next_group = r.get()?;
                    state.connectivity_complete = r.get()?;
                    state.islands = r.get()?;
                    state.retired_islands = r.get()?;
                    state.obstacles = r.get()?;
                    let world = NavWorld::from_logical_state(state).map_err(|_| Invalid)?;
                    return Ok((world, None));
                }
                let bytes = r.blob()?;
                let cp = PortableCheckpoint::decode_with_budget(bytes, &mut r.budget)?;
                check(cp.provisional.is_none() && cp.encode()? == bytes)?;
                let hash = cp.meta.bundle_digest;
                if !r.tables.$field.bundles.contains_key(&hash) {
                    let bytes = r.blob()?;
                    let bundle = CookedBundle::<$d>::decode_with_budget(bytes, &mut r.budget)?;
                    check(
                        bundle.debug_symbols.is_none()
                            && bundle.digest()? == hash
                            && bundle.encode()? == bytes,
                    )?;
                    r.tables.$field.bundles.insert(hash, Arc::new(bundle));
                }
                let bundle = &r.tables.$field.bundles[&hash];
                charge_rebuild(&mut r.budget, bundle)?;
                let world = hodox_cook::$restore(&cp, bundle)?;
                Ok((world, Some(hash)))
            }
        }
        impl Wire for Arc<NavSnapshot<$v>> {
            fn write(&self, w: &mut Writer) -> Result<()> {
                let c = &mut w.tables.$field;
                if let Some(&i) = c.indices.get(&Arc::as_ptr(self)) {
                    return w.put(&i);
                }
                let i = c.roots.len();
                c.register(self.clone(), None);
                w.put(&i)?;
                let mut world = fork(self);
                // A replacement can reuse a tile address with different geometry. HODXCP
                // indexes one bundle per frame, so encode each side against its own product.
                let successor = branches(&mut world)?;
                Catalog::<$v, $d>::write_frame(w, &world)?;
                w.put(&successor.is_some())?;
                if let Some(next) = successor {
                    Catalog::<$v, $d>::write_frame(w, &next)?;
                    w.tables.$field.register(world.capture(), None);
                    w.tables.$field.register(next.capture(), None);
                }
                Ok(())
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                let i = r.get::<usize>()?;
                let c = &r.tables.$field;
                if i < c.roots.len() {
                    return Ok(c.roots[i].clone());
                }
                check(i == c.roots.len())?;
                let (mut world, digest) = Catalog::<$v, $d>::read_frame(r)?;
                if r.get()? {
                    let (after, after_digest) = Catalog::<$v, $d>::read_frame(r)?;
                    let mut state = world.logical_state();
                    state.provisional = Some(Box::new(after.logical_state()));
                    world = NavWorld::from_logical_state(state).map_err(|_| Invalid)?;
                    let root = world.capture();
                    let next = branches(&mut world)?.ok_or(Invalid)?;
                    let c = &mut r.tables.$field;
                    c.register(root.clone(), digest);
                    c.register(world.capture(), digest);
                    c.register(next.capture(), after_digest);
                    return Ok(root);
                }
                let root = world.capture();
                r.tables.$field.register(root.clone(), digest);
                Ok(root)
            }
        }
        record!(hodox::IslandPose<$v>, translation, yaw_rad);
        record!(hodox::IslandRecord<$v>, incarnation, pose, pose_revision);
        record!(hodox::SurfaceLocation<$v>, key, point);
        impl Wire for RetainedRoot<$v> {
            fn write(&self, w: &mut Writer) -> Result<()> {
                let template = match &self.source {
                    ProductSource::$kind(bundle) => Some(bundle.clone()),
                    ProductSource::Dynamic => None,
                    #[cfg(all(feature = "2d", feature = "3d"))]
                    _ => return Err(Invalid),
                };
                let old = std::mem::replace(&mut w.tables.$field.installed, template);
                let result = w.put(&self.root);
                w.tables.$field.installed = old;
                result
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                let root = r.get::<Arc<NavSnapshot<$v>>>()?;
                let c = &r.tables.$field;
                let i = c.indices[&Arc::as_ptr(&root)];
                let source = c.digests[i].map_or(ProductSource::Dynamic, |hash| {
                    ProductSource::$kind(c.bundles[&hash].clone())
                });
                Ok(Self { root, source })
            }
        }
        impl Wire for Recipe<$v> {
            fn write(&self, w: &mut Writer) -> Result<()> {
                w.put(&RetainedRoot {
                    root: self.root.clone(),
                    source: self.source.clone(),
                })?;
                w.put(&self.profile)?;
                w.put(&self.start)?;
                w.put(&self.goal)?;
                w.put(&self.end)?;
                w.put(&self.filter)?;
                w.put(&self.partial)
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                let RetainedRoot { root, source } = r.get()?;
                Ok(Self {
                    root,
                    source,
                    profile: r.get()?,
                    start: r.get()?,
                    goal: r.get()?,
                    end: r.get()?,
                    filter: r.get()?,
                    partial: r.get()?,
                })
            }
        }
        record!(PolicyEdit<$v>, tick, before, after, key, previous);
        record!(hodox::DynamicObstacle<$v>, min, max, padding, active);
        impl Runtime<$v> {
            pub(crate) fn portable_root(
                &self,
                bundle: Option<&CookedBundle<$d>>,
                grid: Option<TileGridSpec>,
            ) -> Result<PortableCheckpoint> {
                let c = Catalog {
                    installed: bundle.cloned().map(Arc::new),
                    grid,
                    ..Default::default()
                };
                // Public deltas track the committed view. Private successors are
                // independently carried by the owning host checkpoint.
                if self.world.provisional_token().is_some() {
                    let mut committed = fork(&self.world.capture());
                    let token = committed.provisional_token().ok_or(Invalid)?;
                    committed.cancel_provisional(&token).map_err(|_| Invalid)?;
                    return Ok(c.checkpoint(&committed)?.1);
                }
                Ok(c.checkpoint(&self.world)?.1)
            }
            pub(crate) fn write_root(
                &self,
                w: &mut Writer,
                bundle: Option<&CookedBundle<$d>>,
                grid: Option<TileGridSpec>,
            ) -> Result<()> {
                let c = &mut w.tables.$field;
                c.installed = bundle.cloned().map(Arc::new);
                c.grid = grid;
                w.put(&self.world.capture())?;
                w.put(&self.profile)?;
                w.put(&*self.ids)?;
                w.put(&self.obstacles)?;
                w.put(&self.policy_edit)?;
                let h = &self.history;
                w.put(&h.tick)?;
                w.put(&h.seq)?;
                w.put(&h.log.len())?;
                for ((tick, _, changes, delta), roots) in h.log.iter().zip(h.roots.iter()) {
                    w.put(tick)?;
                    w.put(changes)?;
                    w.put(&delta.0)?;
                    w.put(roots)?;
                    let edits = delta
                        .1
                        .iter()
                        .map(|p| match p {
                            PortalChange::Added(a) => (0u8, a.id),
                            PortalChange::Removed(a) => (1, a.id),
                            PortalChange::Updated(a, _) => (2, a.id),
                        })
                        .collect::<Vec<_>>();
                    w.put(&edits)?;
                }
                Ok(())
            }
            pub(crate) fn bound_product<'a>(
                &self,
                r: &'a Reader<'_>,
            ) -> Result<Option<&'a CookedBundle<$d>>> {
                let root = self.world.capture();
                let c = &r.tables.$field;
                let i = *c.indices.get(&Arc::as_ptr(&root)).ok_or(Invalid)?;
                Ok(c.digests[i].map(|hash| c.bundles[&hash].as_ref()))
            }
            pub(crate) fn verify_binding(
                &self,
                r: &Reader<'_>,
                expected: Option<[u8; 32]>,
            ) -> Result<()> {
                if self.bound_product(r)?.map(|b| b.digest()).transpose()? != expected {
                    return Err(Bundle);
                }
                Ok(())
            }
            pub(crate) fn read_root(r: &mut Reader<'_>) -> Result<Self> {
                let world = fork(&r.get()?);
                let profile = r.get()?;
                let ids: BTreeMap<OffMeshLinkId, id::OffMeshLinkId> = r.get()?;
                let view = world.view();
                check(
                    ids.values().all(|&id| view.policy(id).is_some())
                        && ids
                            .values()
                            .collect::<std::collections::BTreeSet<_>>()
                            .len()
                            == ids.len(),
                )?;
                let obstacles = r.get::<Vec<hodox::DynamicObstacle<$v>>>()?;
                let logical = world.logical_state();
                check(
                    logical.obstacles.len() == obstacles.len()
                        && obstacles.iter().enumerate().all(|(i, o)| {
                            logical.obstacles.get(&id::ObstacleId(i as u64)) == Some(o)
                        }),
                )?;
                let policy_edit = r.get()?;
                let mut history = History {
                    tick: r.get()?,
                    ..Default::default()
                };
                let seq = r.get::<u64>()?;
                let n = r.get::<usize>()?;
                check(n <= 1024 && seq != u64::MAX && n as u64 == seq.min(1024))?;
                history.seq = seq - n as u64;
                let latest = history.tick;
                let mut last = 0;
                for _ in 0..n {
                    let tick = r.get()?;
                    check(tick >= last && tick <= latest)?;
                    last = tick;
                    let changes = r.get()?;
                    let policies = r.get()?;
                    let roots: Option<(RetainedRoot<$v>, RetainedRoot<$v>)> = r.get()?;
                    let edits = r.get::<Vec<(u8, PortalId)>>()?;
                    check(roots.is_some() != edits.is_empty())?;
                    let mut portals = Vec::new();
                    if let Some((a, b)) = &roots {
                        let before = fork(&a.root).view();
                        let after = fork(&b.root).view();
                        for (kind, key) in edits {
                            let old = || {
                                before
                                    .regional_graph()
                                    .portals()
                                    .get(&key)
                                    .copied()
                                    .ok_or(Invalid)
                            };
                            let new = || {
                                after
                                    .regional_graph()
                                    .portals()
                                    .get(&key)
                                    .copied()
                                    .ok_or(Invalid)
                            };
                            portals.push(match kind {
                                0 => PortalChange::Added(new()?),
                                1 => PortalChange::Removed(old()?),
                                2 => PortalChange::Updated(old()?, new()?),
                                _ => return Err(Invalid),
                            });
                        }
                    }
                    history.append((tick, history.seq, changes, PortalDelta(policies, portals)));
                    Arc::make_mut(&mut history.roots).push_back(roots);
                }
                Ok(Self {
                    world,
                    profile,
                    ids: ids.into_iter().collect(),
                    obstacles,
                    policy_edit,
                    history,
                })
            }
        }
        impl Recipe<$v> {
            pub(crate) fn corridor(&self, keys: &[id::SurfaceKey]) -> Result<hodox::PathCorridor> {
                let runtime = Runtime {
                    world: fork(&self.root),
                    profile: self.profile,
                    ..Default::default()
                };
                let (planned, _) = runtime
                    .plan(self.start, self.goal, self.end, &self.filter, self.partial)
                    .map_err(|_| Invalid)?;
                let mut corridor = planned.path.corridor;
                let skip = corridor.len().checked_sub(keys.len()).ok_or(Invalid)?;
                check(
                    corridor.advance_to_visit(skip) && corridor.surfaces().eq(keys.iter().copied()),
                )?;
                Ok(corridor)
            }
        }
    };
}
#[cfg(feature = "2d")]
dimension!(
    hodox::verim::DVec2,
    2,
    planar,
    Planar,
    export_checkpoint_2d,
    restore_checkpoint_2d
);
#[cfg(feature = "3d")]
dimension!(
    hodox::verim::DVec3,
    3,
    spatial,
    Spatial,
    export_checkpoint_3d,
    restore_checkpoint_3d
);
