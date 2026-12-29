use nara_asset::{AssetServer, Assets};
use nara_ecs::{Mut, World};
use nara_input::replay::CanonicalDigest;

use crate::{
    TiledNavMesh3d,
    rollback::{DigestResult, dvec3, optional},
};

use super::*;

impl NavMesh3dQuery {
    pub(crate) fn link_ordinal(&self, id: OffMeshLinkId) -> Option<usize> {
        self.runtime.ids.ordinal(id)
    }
    pub(crate) fn resolve_binding(world: &mut World) {
        if world.contains_resource::<Self>() {
            world.resource_scope(|world, mut query: Mut<Self>| {
                if let (Some(server), Some(assets)) = (
                    world.get_resource::<AssetServer>(),
                    world.get_resource::<Assets<NavMesh3dAsset>>(),
                ) {
                    let _ = query.refresh_bound(server, assets);
                }
            });
        }
    }

    pub(crate) fn checkpoint_eq(&self, other: &Self) -> bool {
        // Snapshot and publication history are restored independently of the host.
        *self.runtime.ids == *other.runtime.ids
            && self.surface.as_ref().map(|s| &s.links.policies)
                == other.surface.as_ref().map(|s| &s.links.policies)
            && self.gangplanks == other.gangplanks
            && self.motions == other.motions
            && self.binding == other.binding
            && self.source_to_local == other.source_to_local
            && Arc::ptr_eq(&self.revision, &other.revision)
            && Arc::ptr_eq(&self.removal_revision.token, &other.removal_revision.token)
            && Arc::ptr_eq(&self.carve_revision, &other.carve_revision)
            && self.surface.as_ref().map(|s| &s.carves) == other.surface.as_ref().map(|s| &s.carves)
    }

    pub(crate) fn write_digest(
        &self,
        digest: &mut CanonicalDigest,
        ordinal: &impl Fn(nara_ecs::Entity) -> Option<u64>,
    ) -> DigestResult {
        self.runtime.write_digest(digest, |w| w.digest())?;
        digest.push_u64(self.gangplanks.len() as u64);
        for (id, plank) in &self.gangplanks {
            digest.push_u64(self.runtime.ids[id].0);
            digest.push_f64(plank.settings.engage)?;
            digest.push_f64(plank.settings.release)?;
            digest.push_u64(plank.settings.min_dwell_ticks);
            digest.push_u64(plank.since);
            digest.push_u8(plank.gate.policy() as u8);
            crate::rollback::write_motion(digest, self.motions.get(id), ordinal, dvec3)?;
        }
        dvec3(digest, self.source_to_local)?;
        self.filter.write_digest(digest)?;
        optional(digest, self.surface.as_ref(), |digest, surface| {
            digest.push_bytes(&surface.asset.digest());
            digest.push_u64(surface.areas.len() as u64);
            for area in &surface.areas {
                digest.push_u8(area.0);
            }
            digest.push_u64(surface.carves.len() as u64);
            for carve in &surface.carves {
                dvec3(digest, carve.base)?;
                digest.push_f64(carve.radius)?;
                digest.push_f64(carve.height)?;
            }
            let mut links: Vec<_> = surface.links.entries.iter().collect();
            links.sort_unstable_by_key(|row| *row.0);
            digest.push_u64(links.len() as u64);
            for (id, link) in links {
                digest.push_u64(self.runtime.ids[id].0);
                crate::rollback::write_motion(digest, self.motions.get(id), ordinal, dvec3)?;
                digest.push_u8(surface.links.policies.get(id).copied().unwrap_or_default() as u8);
                let declaration = link.declaration.link;
                digest.push_u32(declaration.tag);
                digest.push_u8(declaration.area.0);
                digest.push_bool(declaration.bidirectional);
                digest.push_f32(declaration.cost_multiplier)?;
                digest.push_f32(link.declaration.max_snap_distance)?;
                for point in link.endpoints {
                    dvec3(digest, point)?;
                }
                for anchor in [link.start, link.end] {
                    dvec3(digest, anchor.position)?;
                    digest.push_u32(anchor.triangle);
                }
            }
            Ok(())
        })
    }
}

impl NavPath3d {
    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.surface_generation, &other.surface_generation)
            && self
                .tiled
                .as_ref()
                .zip(other.tiled.as_ref())
                .is_none_or(|(left, right)| left.same_publication(right))
    }

    pub(crate) fn write_digest(
        &self,
        query: Option<&NavMesh3dQuery>,
        tiled: Option<&TiledNavMesh3d>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        let surface = query
            .and_then(|query| query.surface.as_ref())
            .filter(|surface| surface.owns_path(self));
        digest.push_bool(surface.is_some());
        let tiled = tiled.filter(|grid| self.belongs_to(grid.identity()));
        digest.push_bool(tiled.is_some());
        dvec3(digest, self.source_to_local)?;
        digest.push_u64(self.source_points.len() as u64);
        for &point in self.source_points.iter() {
            dvec3(digest, point)?;
        }
        digest.push_u64(self.sequence);
        digest.push_u64(self.corridor.len() as u64);
        for key in self.corridor.surfaces() {
            crate::rollback::surface_key(digest, key)?;
        }
        digest.push_u64(self.links.len() as u64);
        for link in &self.links {
            digest.push_u64(link.start_index as u64);
            digest.push_u64(link.revision);
            digest.push_bool(link.reverse);
            digest.push_u32(link.tag);
            digest.push_u8(link.area.0);
            let index = surface.and_then(|_| query?.link_ordinal(link.id));
            let index = index.or_else(|| tiled.and_then(|grid| grid.link_ordinal(link.id)));
            digest.push_u64(index.map_or(u64::MAX, |index| index as u64));
        }
        digest.push_u64(self.tile_corridor.len() as u64);
        for tile in &self.tile_corridor {
            tile.coord.write_digest(digest);
            digest.push_u64(tile.generation);
        }
        optional(digest, self.tiled.as_ref(), |digest, corridor| {
            corridor.write_digest(tiled, digest)
        })
    }
}
use crate::portable::{
    PortableNavError::{Bundle, Invalid},
    Reader, Result as WireResult, Wire, Writer, check, record,
};
use std::collections::BTreeMap;
record!(NavPathLink3d, id, tag, area, start_index, reverse, revision);
record!(RemovalRevision, token, depth);
record!(LinkDeclaration, link, max_snap_distance);
record!(Projection, position, triangle);
record!(ResolvedLink, declaration, endpoints, start, end);
record!(Carve, base, radius, height);
record!(GangplankSettings, engage, release, min_dwell_ticks);
impl Wire for NavPath3d {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        w.put(self.recipe.as_ref().ok_or(Invalid)?)?;
        w.put(&self.corridor.surfaces().collect::<Vec<_>>())?;
        w.put(&self.sequence)?;
        w.put(&self.source_points.to_vec())?;
        w.put(&self.source_to_local)?;
        w.put(&self.links)?;
        w.put(&self.surface_generation)?;
        w.put(&self.tile_corridor)?;
        w.put(&self.tiled)
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        let recipe = r.get::<crate::runtime::Recipe<hodox::verim::DVec3>>()?;
        let corridor = recipe.corridor(&r.get::<Vec<_>>()?)?;
        let sequence = r.get()?;
        let source_points = r.get::<Vec<DVec3>>()?;
        let source_to_local = r.get()?;
        let links = r.get::<Vec<NavPathLink3d>>()?;
        check(
            !source_points.is_empty()
                && links
                    .iter()
                    .all(|l| l.start_index < source_points.len() - 1),
        )?;
        Ok(Self {
            recipe: Some(recipe),
            corridor,
            sequence,
            points: local_waypoints(&source_points, source_to_local),
            suffix_lengths: suffix_lengths(&source_points),
            source_points: source_points.into(),
            source_to_local,
            links,
            surface_generation: r.get()?,
            tile_corridor: r.get()?,
            tiled: r.get()?,
        })
    }
}
impl NavMesh3dQuery {
    pub fn portable_checkpoint(&self) -> WireResult<hodox_cook::PortableCheckpoint> {
        self.runtime
            .portable_root(self.mesh().map(|a| a.bundle()), None)
    }
    pub fn world_digest(&self) -> [u8; 32] {
        self.runtime.world.digest()
    }
    pub(crate) fn write_host(&self, w: &mut Writer) -> WireResult<()> {
        w.put(&self.mesh().map(|a| a.digest()))?;
        self.runtime
            .write_root(w, self.mesh().map(|a| a.bundle()), None)?;
        w.put(&self.source_to_local)?;
        w.put(&self.filter)?;
        w.put(&self.revision)?;
        w.put(&self.removal_revision)?;
        w.put(&self.removal_ancestors)?;
        w.put(&self.carve_revision)?;
        w.put(&self.motions)?;
        w.count::<island::Gangplank>(self.gangplanks.len())?;
        for (id, p) in &self.gangplanks {
            w.put(id)?;
            w.put(&p.settings)?;
            w.put(&p.gate.policy())?;
            w.put(&p.since)?;
        }
        if let Some(s) = &self.surface {
            w.put(&s.generation)?;
            w.put(&s.areas)?;
            w.put(&s.carved)?;
            w.put(&s.carves)?;
            w.put(&s.authored)?;
            w.put(
                &s.links
                    .entries
                    .iter()
                    .map(|(&k, &v)| (k, v))
                    .collect::<BTreeMap<_, _>>(),
            )?;
            w.put(
                &s.links
                    .policies
                    .iter()
                    .map(|(&k, &v)| (k, v))
                    .collect::<BTreeMap<_, _>>(),
            )?;
            let mut unavailable = s.links.unavailable.iter().copied().collect::<Vec<_>>();
            unavailable.sort_unstable();
            w.put(&unavailable)?;
        }
        Ok(())
    }
    pub(crate) fn read_host(r: &mut Reader<'_>, candidate: &Self) -> WireResult<Self> {
        if r.get::<Option<[u8; 32]>>()? != candidate.mesh().map(|a| a.digest()) {
            return Err(Bundle);
        }
        let mut q = candidate.clone();
        let runtime = crate::runtime::Runtime::<hodox::verim::DVec3>::read_root(r)?;
        q.set_source_to_local(r.get()?);
        check(*runtime.world.view().origin() == to_h(-q.source_to_local))?;
        q.runtime = runtime;
        if let Some(asset) = q.mesh() {
            q.runtime.history.source =
                crate::runtime::ProductSource::Spatial(asset.shared_bundle());
        }
        q.filter = r.get()?;
        q.revision = r.get()?;
        q.removal_revision = r.get()?;
        q.removal_ancestors = r.get()?;
        check(q.removal_revision.depth == q.removal_ancestors.len())?;
        q.carve_revision = r.get()?;
        q.motions = r.get()?;
        q.gangplanks.clear();
        for _ in 0..r.count::<island::Gangplank>()? {
            let id = r.get()?;
            let settings = r.get::<GangplankSettings>()?;
            let mut gate = crate::OffMeshLinkController3d::new(id);
            gate.set_deck_policy(r.get()?);
            let since = r.get()?;
            check(
                settings.engage >= 0.
                    && settings.release > settings.engage
                    && settings.min_dwell_ticks > 0
                    && since <= q.runtime.history.tick
                    && q.motions.contains_key(&id)
                    && q.runtime.ids.get(&id).is_some_and(|&k| {
                        let ready = q.view().link(k).is_some();
                        q.motions[&id].ready == ready
                            && q.view().policy(k)
                                == Some(
                                    crate::traversal::effective_policy(gate.policy(), ready).into(),
                                )
                    }),
            )?;
            check(
                q.gangplanks
                    .insert(
                        id,
                        island::Gangplank {
                            settings,
                            gate,
                            since,
                        },
                    )
                    .is_none(),
            )?;
        }
        if let Some(s) = &mut q.surface {
            check(q.runtime.profile == s.asset.agent_profile())?;
            s.generation = r.get()?;
            s.areas = r.get()?;
            s.carved = r.get()?;
            s.carves = r.get()?;
            s.authored = r.get()?;
            check(s.areas.len() == s.asset.triangles().len() && s.carved.len() == s.areas.len())?;
            s.links = Default::default();
            for (id, l) in r.get::<BTreeMap<OffMeshLinkId, ResolvedLink>>()? {
                l.declaration.link.validate().map_err(|_| Invalid)?;
                check(
                    q.runtime.ids.contains_key(&id)
                        && [l.start, l.end]
                            .iter()
                            .all(|p| (p.triangle as usize) < s.areas.len()),
                )?;
                s.links.insert(id, l, &s.asset).map_err(|_| Invalid)?;
            }
            s.links.policies = r.get::<BTreeMap<_, _>>()?.into_iter().collect();
            s.links.unavailable = r.get::<Vec<_>>()?.into_iter().collect();
            check(
                s.links.entries.len() + q.gangplanks.len() == q.runtime.ids.len()
                    && q.gangplanks.iter().all(|(id, p)| {
                        !s.links.entries.contains_key(id)
                            && s.links.policies.get(id).copied().unwrap_or_default()
                                == p.gate.policy()
                            && s.links.unavailable.contains(id) != q.motions[id].ready
                    })
                    && s.links
                        .policies
                        .keys()
                        .chain(s.links.unavailable.iter())
                        .chain(q.motions.keys())
                        .all(|k| q.runtime.ids.contains_key(k)),
            )?;
            // The header binds the installed source. Verify its immutable geometry
            // separately from the per-root product and its runtime area overrides.
            let product = q.runtime.bound_product(r)?.ok_or(Bundle)?;
            let installed = s.asset.bundle();
            let mut areas = s.areas.iter();
            for (key, source) in &installed.tiles {
                let actual = product.tiles.get(key).ok_or(Bundle)?;
                let mut expected = source.clone();
                if key.variant.0 == 0 {
                    for face in 0..source.areas.len() {
                        let base = hodox::identity::BaseFaceRef {
                            product: *key,
                            face: face as u32,
                        };
                        check(
                            q.runtime
                                .world
                                .view()
                                .base_face_area(base)
                                .map(|a| a.index() as u8)
                                == Some(areas.next().ok_or(Invalid)?.0),
                        )?;
                    }
                }
                // Extra islands may have contributed profiles to the sorted table.
                expected.profile_index = actual.profile_index;
                if actual != &expected
                    || product.profiles[actual.profile_index as usize]
                        != installed.profiles[source.profile_index as usize]
                {
                    return Err(Bundle);
                }
            }
            check(areas.next().is_none())?;
        } else {
            q.runtime.verify_binding(r, None)?;
        }
        Ok(q)
    }
}
