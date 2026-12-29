use super::*;
use crate::runtime::{History, PolicyEdit, ProductSource, Recipe, RetainedRoot, Runtime};
use hodox::{NavSnapshot, NavWorld, PortalChange, PortalDelta, PortalId, SurfacePoint};
use hodox_cook::{
    CaptureScope, CookedBundle, PortableCapture, ProductBinding, RootProductSource, TileGridSpec,
};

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
// Intern the actual decision snapshots so a policy undo can recognize the
// cancellation root by identity after restore. The wire carries only one v2 frame.
impl<V: SurfacePoint, const D: usize> Catalog<V, D> {
    fn register_branches(
        &mut self,
        root: &Arc<NavSnapshot<V>>,
        cp: &PortableCheckpoint,
    ) -> Result<()> {
        if let Some(after) = &cp.provisional {
            let mut prior = fork(root);
            let mut next = fork(root);
            prior
                .cancel_provisional(&prior.provisional_token().ok_or(Invalid)?)
                .map_err(|_| Invalid)?;
            next.finalize_provisional(&next.provisional_token().ok_or(Invalid)?)
                .map_err(|_| Invalid)?;
            self.register(prior.capture(), binding_digest(cp.meta.binding));
            self.register(next.capture(), binding_digest(after.meta.binding));
        }
        Ok(())
    }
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
            Self::Link(k) => {
                w.put(&3u8)?;
                w.put(k)
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.get::<u8>()? {
            0 => Ok(Self::Seam(r.get()?, r.get()?)),
            1 => Ok(Self::IslandSeam(r.get()?, r.get()?, r.get()?)),
            2 => Ok(Self::Segment(r.get()?, r.get()?, r.get()?)),
            3 => Ok(Self::Link(r.get()?)),
            _ => Err(Invalid),
        }
    }
}
fn fork<V: SurfacePoint>(root: &Arc<NavSnapshot<V>>) -> NavWorld<V> {
    let mut world = NavWorld::new();
    world.restore(root);
    world
}
fn binding_digest(binding: ProductBinding) -> Option<[u8; 32]> {
    match binding {
        ProductBinding::Bundle { digest } => Some(digest),
        ProductBinding::Empty { .. } => None,
    }
}

// A staged replacement may reference an entirely different product at the same address.
fn digests(cp: &PortableCheckpoint) -> impl Iterator<Item = [u8; 32]> + '_ {
    std::iter::once(cp)
        .chain(cp.provisional.as_deref())
        .filter_map(|root| binding_digest(root.meta.binding))
}
macro_rules! dimension {
    ($v:ty,$d:literal,$field:ident,$kind:ident,$export:ident,$restore:ident) => {
        impl Catalog<$v, $d> {
            fn capture(
                &self,
                world: &NavWorld<$v>,
                scope: CaptureScope,
            ) -> Result<PortableCapture<$d>> {
                let installed = self.installed.as_deref();
                let grid = installed
                    .map(|b| b.grid)
                    .or(self.grid)
                    .unwrap_or(crate::asset::SURFACE_GRID);
                let source = |view: &hodox::NavView<$v>| {
                    if view.tiles().is_empty() {
                        return RootProductSource::Empty { grid };
                    }
                    if let Some(bundle) = installed
                        && view.tiles().keys().all(|&(island, coord)| {
                            bundle.tiles.contains_key(&id::TileProductKey {
                                island,
                                coord,
                                variant: Default::default(),
                            })
                        })
                    {
                        return RootProductSource::Installed(bundle);
                    }
                    RootProductSource::Runtime { grid }
                };
                let committed = world.view();
                let candidate = world.provisional_view().map(|view| {
                    if view
                        .tiles()
                        .keys()
                        .any(|&key| view.tile_package(key) != committed.tile_package(key))
                    {
                        RootProductSource::Runtime { grid }
                    } else {
                        source(&view)
                    }
                });
                Ok(hodox_cook::$export(
                    world,
                    source(&committed),
                    candidate,
                    scope,
                )?)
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
                let PortableCapture {
                    checkpoint,
                    bundles,
                } = w.tables.$field.capture(&fork(self), CaptureScope::Full)?;
                w.tables.$field.register_branches(self, &checkpoint)?;
                let bytes = checkpoint.encode()?;
                PortableCheckpoint::decode_with_budget(&bytes, &mut w.budget)?;
                w.blob(&bytes)?;
                for hash in digests(&checkpoint) {
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        w.tables.$field.bundles.entry(hash)
                    {
                        let mut bundle = bundles[&hash].clone();
                        Arc::make_mut(&mut bundle).debug_symbols = None;
                        let bytes = bundle.encode()?;
                        entry.insert(bundle);
                        w.bundle::<$d>(&bytes)?;
                    }
                }
                // Preflight reconstruction with the reader's exact cumulative budget.
                hodox_cook::$restore(&checkpoint, &w.tables.$field.bundles, &mut w.budget)?;
                Ok(())
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                let i = r.get::<usize>()?;
                let c = &r.tables.$field;
                if i < c.roots.len() {
                    return Ok(c.roots[i].clone());
                }
                check(i == c.roots.len())?;
                let bytes = r.blob()?;
                let cp = PortableCheckpoint::decode_with_budget(bytes, &mut r.budget)?;
                check(cp.encode()? == bytes)?;
                for hash in digests(&cp) {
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
                }
                let root =
                    hodox_cook::$restore(&cp, &r.tables.$field.bundles, &mut r.budget)?.capture();
                r.tables
                    .$field
                    .register(root.clone(), binding_digest(cp.meta.binding));
                r.tables.$field.register_branches(&root, &cp)?;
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
                Ok(c.capture(&self.world, CaptureScope::Committed)?.checkpoint)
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
                w.put(&self.policy_edit)?;
                let h = &self.history;
                w.put(&h.tick)?;
                w.put(&h.seq)?;
                w.put(&h.log.len())?;
                for ((tick, _, changes, delta), roots) in h.log.iter().zip(h.roots.iter()) {
                    w.put(tick)?;
                    w.put(changes)?;
                    w.put(&delta.link_policies)?;
                    w.put(roots)?;
                    let edits = delta
                        .portals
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
                // The checkpoint already contains all shape data. Only the stable host order is implicit.
                let obstacles = world
                    .logical_state()
                    .obstacles
                    .into_iter()
                    .enumerate()
                    .map(|(i, (key, shape))| {
                        check(key == id::ObstacleId(i as u64))?;
                        Ok(shape)
                    })
                    .collect::<Result<Vec<_>>>()?;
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
                                2 => PortalChange::Updated(Box::new(old()?), new()?),
                                _ => return Err(Invalid),
                            });
                        }
                    }
                    history.append((
                        tick,
                        history.seq,
                        changes,
                        PortalDelta {
                            link_policies: policies,
                            portals,
                        },
                    ));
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
    capture_portable_2d,
    restore_portable_2d
);
#[cfg(feature = "3d")]
dimension!(
    hodox::verim::DVec3,
    3,
    spatial,
    Spatial,
    capture_portable_3d,
    restore_portable_3d
);
