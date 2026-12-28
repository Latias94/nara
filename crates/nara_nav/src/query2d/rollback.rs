use nara_ecs::World;
use nara_input::replay::CanonicalDigest;

use crate::rollback::DigestResult;

use super::*;

impl NavMesh2dQuery {
    pub(crate) fn link_ordinal(&self, id: OffMeshLinkId) -> Option<usize> {
        self.declarations.keys().position(|&key| key == id)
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
            && Arc::ptr_eq(&self.publication, &other.publication)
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
        digest.push_bytes(&self.runtime.world.digest());
        self.filter.write_digest(digest)?;
        crate::rollback::dvec2(digest, self.origin_translation)?;
        digest.push_bool(self.ecs_carves);
        // The publication counter is history. Only plan validity affects replay.
        digest.push_u64(self.footprints.len() as u64);
        for bounds in &self.footprints {
            for &point in bounds {
                crate::rollback::dvec2(digest, point)?;
            }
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
    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.generation, &other.generation)
    }

    pub(crate) fn write_digest(
        &self,
        query: Option<&NavMesh2dQuery>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        digest.push_bool(query.is_some_and(|q| self.belongs_to(q)));
        digest.push_bool(query.is_some_and(|q| q.is_path_current(self)));
        digest.push_u64(self.corridor.len() as u64);
        for key in self.corridor.surfaces() {
            crate::rollback::surface_key(digest, key)?;
        }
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
