use nara_ecs::World;
use nara_input::replay::CanonicalDigest;

use crate::rollback::DigestResult;

use super::*;

impl NavMesh2dQuery {
    pub(crate) fn link_ordinal(&self, id: OffMeshLinkId) -> Option<usize> {
        self.runtime.ids.ordinal(id)
    }
    pub(crate) fn resolve_binding(world: &mut World) {
        if world.contains_resource::<Self>() {
            world.resource_scope(|world, mut query: nara_ecs::Mut<Self>| {
                if let (Some(server), Some(assets)) = (
                    world.get_resource::<AssetServer>(),
                    world.get_resource::<Assets<NavMesh2dAsset>>(),
                ) {
                    let _ = query.refresh_bound(server, assets);
                }
            });
        }
    }

    pub(crate) fn checkpoint_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(
            &self.runtime.world.capture(),
            &other.runtime.world.capture(),
        ) && self.origin_translation == other.origin_translation
            && self.ecs_carves == other.ecs_carves
            && self.footprints == other.footprints
            && Arc::ptr_eq(&self.carve_revision, &other.carve_revision)
            && Arc::ptr_eq(&self.publication, &other.publication)
            && self.motions == other.motions
            && self.policies == other.policies
            && Arc::ptr_eq(&self.generation, &other.generation)
            && Arc::ptr_eq(&self.filter_revision, &other.filter_revision)
            && self.binding == other.binding
    }

    pub(crate) fn write_digest(
        &self,
        digest: &mut CanonicalDigest,
        ordinal: &impl Fn(nara_ecs::Entity) -> Option<u64>,
    ) -> DigestResult {
        self.runtime.write_digest(digest, |w| w.digest())?;
        self.filter.write_digest(digest)?;
        crate::rollback::dvec2(digest, self.origin_translation)?;
        digest.push_bool(self.ecs_carves);
        digest.push_u64(self.footprints.len() as u64);
        for carve in &self.footprints {
            carve.write_digest(digest)?;
        }
        digest.push_bool(self.mesh.is_some());
        if let Some(mesh) = &self.mesh {
            digest.push_bytes(&mesh.digest());
            digest.push_u64(self.declarations.len() as u64);
            for (&id, declaration) in &self.declarations {
                let spec = declaration.spec;
                digest.push_u8(self.off_mesh_link_policy(id).unwrap() as u8);
                crate::rollback::write_motion(
                    digest,
                    self.motions.get(&id),
                    ordinal,
                    crate::rollback::dvec2,
                )?;
                for endpoint in declaration.source_endpoints {
                    crate::rollback::dvec2(digest, endpoint)?;
                }
                digest.push_u32(spec.tag);
                digest.push_bool(spec.bidirectional);
                digest.push_u8(spec.area.0);
                digest.push_f32(spec.cost_multiplier)?;
                digest.push_f32(spec.max_snap_distance)?;
            }
        }
        Ok(())
    }
}

impl NavPath2d {
    pub(crate) fn checkpoint_eq(&self, other: &Self) -> bool {
        self == other
            && self.corridor == other.corridor
            && self.poses == other.poses
            && self.sequence == other.sequence
            && self.recipe == other.recipe
            && Arc::ptr_eq(&self.carve_revision, &other.carve_revision)
            && Arc::ptr_eq(&self.generation, &other.generation)
    }

    pub(crate) fn write_digest(
        &self,
        query: Option<&NavMesh2dQuery>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        digest.push_bool(query.is_some_and(|q| self.belongs_to(q)));
        digest.push_bool(query.is_some_and(|q| q.is_path_current(self)));
        digest.push_bool(query.is_some_and(|q| self.carve_changed(q)));
        digest.push_u64(self.sequence);
        digest.push_u64(self.poses.len() as u64);
        for (id, revision) in &self.poses {
            digest.push_u64(id.0);
            digest.push_u64(revision.0);
        }
        crate::portable::digest_corridor(digest, &self.corridor.export_state())?;
        digest.push_u64(self.points.len() as u64);
        for &point in &self.precise {
            crate::rollback::dvec2(digest, point)?;
        }
        digest.push_u64(self.links.len() as u64);
        for link in &self.links {
            digest.push_u64(link.start_index as u64);
            digest.push_u64(link.revision);
            digest.push_bool(link.reverse);
            digest.push_u32(link.tag);
            digest.push_u8(link.area.0);
            // IDs are assigned process-wide. Within a mesh, the authored link index is stable.
            digest.push_u64(
                query
                    .and_then(|q| q.link_ordinal(link.id))
                    .map_or(u64::MAX, |id| id as u64),
            );
        }
        Ok(())
    }
}
use crate::portable::{
    PortableNavError::{Bundle, Invalid},
    Reader, Result as WireResult, Wire, Writer, check, record,
};
record!(LinkDeclaration, spec, source_endpoints);
record!(NavPathLink2d, id, tag, area, start_index, reverse, revision);
impl Wire for NavPath2d {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        w.put(self.recipe.as_ref().ok_or(Invalid)?)?;
        w.put(&self.corridor.export_state())?;
        w.put(&self.sequence)?;
        w.put(&self.poses)?;
        w.put(&self.precise)?;
        w.put(&self.links)?;
        w.put(&self.generation)?;
        w.put(&self.carve_revision)
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        let recipe = r.get::<crate::runtime::Recipe<hodox::verim::DVec2>>()?;
        let corridor = recipe.corridor(&r.get()?)?;
        let sequence = r.get()?;
        let poses = r.get()?;
        let precise = r.get::<Vec<DVec2>>()?;
        let links = r.get::<Vec<NavPathLink2d>>()?;
        check(!precise.is_empty() && links.iter().all(|l| l.start_index < precise.len() - 1))?;
        Ok(Self {
            recipe: Some(recipe),
            corridor,
            sequence,
            poses,
            points: precise.iter().map(|v| v.as_vec2()).collect(),
            precise,
            links,
            generation: r.get()?,
            carve_revision: r.get()?,
        })
    }
}
impl NavMesh2dQuery {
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
        w.put(&self.origin_translation)?;
        w.put(&self.filter)?;
        w.put(&self.footprints)?;
        w.put(&self.ecs_carves)?;
        w.put(&self.declarations)?;
        w.put(&self.motions)?;
        w.put(
            &self
                .policies
                .iter()
                .map(|(&k, &v)| (k, v))
                .collect::<BTreeMap<_, _>>(),
        )?;
        w.put(&self.topology)?;
        w.put(&self.publication)?;
        w.put(&self.generation)?;
        w.put(&self.carve_revision)?;
        w.put(&self.filter_revision)
    }
    pub(crate) fn read_host(r: &mut Reader<'_>, candidate: &Self) -> WireResult<Self> {
        if r.get::<Option<[u8; 32]>>()? != candidate.mesh().map(|a| a.digest()) {
            return Err(Bundle);
        }
        let mut q = candidate.clone();
        let runtime = crate::runtime::Runtime::<hodox::verim::DVec2>::read_root(r)?;
        if let Some(asset) = candidate.mesh() {
            let installed = asset.bundle();
            let product = runtime.bound_product(r)?.ok_or(Bundle)?;
            check(runtime.profile == asset.agent_profile())?;
            for (key, source) in &installed.tiles {
                let actual = product.tiles.get(key).ok_or(Bundle)?;
                let mut expected = source.clone();
                expected.profile_index = actual.profile_index;
                if *actual != expected
                    || product.profiles[actual.profile_index as usize]
                        != installed.profiles[source.profile_index as usize]
                {
                    return Err(Bundle);
                }
            }
        } else {
            runtime.verify_binding(r, None)?;
        }
        q.sync_origin(r.get()?);
        q.filter = r.get()?;
        check(*runtime.world.view().origin() == to_h(-q.origin_translation))?;
        q.footprints = r.get()?;
        q.ecs_carves = r.get()?;
        q.declarations = r.get()?;
        q.motions = r.get()?;
        q.policies = r.get::<BTreeMap<_, _>>()?.into_iter().collect();
        q.topology = r.get()?;
        check(q.topology < u64::MAX)?;
        q.publication = r.get()?;
        q.generation = r.get()?;
        q.carve_revision = r.get()?;
        q.filter_revision = r.get()?;
        check(
            q.declarations.keys().eq(runtime.ids.keys())
                && q.motions
                    .keys()
                    .chain(q.policies.keys())
                    .all(|k| runtime.ids.contains_key(k)),
        )?;
        check(q.declarations.values().all(|d| {
            crate::filter::valid_cost(d.spec.cost_multiplier) && d.spec.max_snap_distance >= 0.
        }))?;
        q.runtime = runtime;
        // Rebuild the host index through the live placement rules. A valid
        // portable root already has those placements and effective policies.
        let root = q.runtime.world.capture();
        q.reindex_batch(&[]).ok_or(Invalid)?;
        check(Arc::ptr_eq(&root, &q.runtime.world.capture()))?;
        if let Some(asset) = q.mesh() {
            q.runtime.history.source = crate::runtime::ProductSource::Planar(asset.shared_bundle());
        }
        Ok(q)
    }
}
