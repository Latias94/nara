use super::*;
use nara_asset::{
    AssetHandleId, AssetSlotRevision, AssetStates, AssetVersion, runtime_asset_slot_revision,
};

// A handle can stay resident while its slot or any transitive dependency is replaced.
pub(in crate::runtime::manager) struct TemplateVersion {
    pub(super) complete: bool,
    graph_revision: u64,
    edges: Vec<(AssetProductRef, Vec<nara_asset::AssetDependencyEdge>)>,
    generation: u64,
    slots: Vec<(
        AssetHandleId,
        Option<AssetSlotRevision>,
        Option<AssetVersion>,
    )>,
}
impl TemplateVersion {
    pub(super) fn capture(
        world: &World,
        handle: Handle<SceneAsset>,
        deps: &SceneDependencies,
        complete: bool,
    ) -> Arc<Self> {
        let states = world.resource::<AssetStates>();
        let graph = world.resource::<AssetServer>().dependency_graph();
        Arc::new(Self {
            complete,
            graph_revision: graph.revision(),
            edges: deps
                .expanded_products()
                .map(|product| {
                    (
                        product,
                        graph
                            .dependencies_of(product)
                            .iter()
                            .copied()
                            .filter(|edge| edge.kind.is_required())
                            .collect(),
                    )
                })
                .collect(),
            generation: world.resource::<AssetServer>().runtime_source_generation(),
            slots: std::iter::once(handle.id())
                .chain(deps.resident_handles())
                .map(|id| {
                    (
                        id,
                        runtime_asset_slot_revision(world, id),
                        states.version(id),
                    )
                })
                .collect(),
        })
    }
    pub(in crate::runtime::manager) fn current(&self, world: &World) -> bool {
        let states = world.resource::<AssetStates>();
        let server = world.resource::<AssetServer>();
        let graph = server.dependency_graph();
        self.generation == server.runtime_source_generation()
            && (self.graph_revision == graph.revision()
                || self.edges.iter().all(|(product, edges)| {
                    edges.iter().eq(graph
                        .dependencies_of(*product)
                        .iter()
                        .filter(|edge| edge.kind.is_required()))
                }))
            && self.slots.iter().all(|(id, revision, version)| {
                states.version(*id) == *version
                    && runtime_asset_slot_revision(world, *id) == *revision
            })
    }
}

#[derive(Default, PartialEq)]
pub(in crate::runtime::manager) struct RegionStructure {
    suppressed: BTreeMap<RegionId, BTreeSet<EntityUuid>>,
    inbound: Vec<(PersistentPlacementId, AssetId, EntityUuid)>,
}

impl RegionStructure {
    pub(super) fn capture(world: &World, region: Option<RegionId>) -> Self {
        let mut result = Self::default();
        if let Some(region) = region
            && let Some(ledger) = world.get_resource::<PartitionChunkLedger>()
        {
            result
                .suppressed
                .insert(region, ledger.suppressed_authored_for_region(region).0);
            for record in ledger
                .inbound_records(region)
                .filter(|r| ledger.active_placement(r.placement).is_none())
            {
                let home = record.placement.home_region;
                result
                    .suppressed
                    .entry(home)
                    .or_insert_with(|| ledger.suppressed_authored_for_region(home).0);
                result.inbound.push((
                    record.placement,
                    record.template_scene,
                    record.template_entity,
                ));
            }
        }
        result
    }
}
