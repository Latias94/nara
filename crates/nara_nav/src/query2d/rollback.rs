use nara_ecs::World;
use nara_input::replay::CanonicalDigest;

use crate::rollback::DigestResult;

use super::*;

impl NavMesh2dQuery {
    pub(crate) fn link_ordinal(&self, id: OffMeshLinkId) -> Option<usize> {
        self.links.get(&id).copied()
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
        self.policies == other.policies
            && Arc::ptr_eq(&self.generation, &other.generation)
            && Arc::ptr_eq(&self.filter_revision, &other.filter_revision)
            && self.binding == other.binding
    }

    pub(crate) fn write_digest(&self, digest: &mut CanonicalDigest) -> DigestResult {
        self.filter.write_digest(digest)?;
        digest.push_bool(self.mesh.is_some());
        if let Some(mesh) = self.mesh() {
            let hash = self.rollback_digest.get_or_init(|| {
                let mut digest = CanonicalDigest::new("nara.nav.mesh2d.v1");
                digest.push_bytes(&mesh.encode_cooked());
                digest.finish()
            });
            digest.push_bytes(hash);
            let mut policies = vec![OffMeshLinkPolicy::Open; self.links.len()];
            for (id, &policy) in &self.policies {
                policies[self.links[id]] = policy;
            }
            for policy in policies {
                digest.push_u8(policy as u8);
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
        let current = query.filter(|query| query.is_path_current(self));
        digest.push_bool(current.is_some());
        digest.push_u64(self.points.len() as u64);
        for &point in &self.points {
            digest.push_vec2(point)?;
        }
        digest.push_u64(self.links.len() as u64);
        for link in &self.links {
            digest.push_u64(link.start_index as u64);
            digest.push_u32(link.tag);
            digest.push_u8(link.area.0);
            // IDs are assigned process-wide. Within a mesh, the authored link index is stable.
            if let Some(query) = current {
                digest.push_u64(query.links.get(&link.id).map_or(u64::MAX, |&id| id as u64));
            }
        }
        Ok(())
    }
}
