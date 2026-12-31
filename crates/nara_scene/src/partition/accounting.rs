use std::mem::size_of_val;

use super::*;
use nara_asset::{
    AssetLease, AssetVersion,
    image::ImageAsset,
    model::{Indices, MeshAsset, MorphDelta3d},
};

pub type PartitionId = RegionId;
type Key = (AssetProductRef, AssetVersion);

/// One product revision. Owners are potential consumers on input and live owners on output.
/// For shared GPU pages report disjoint charges (assign slack once per page).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceAccountEntry {
    pub product_ref: AssetProductRef,
    pub version: AssetVersion,
    pub disk_payload_bytes: u64,
    pub cpu_decoded_bytes: u64,
    pub gpu_effective_bytes: u64,
    pub gpu_allocated_page_bytes: u64,
    pub gpu_staging_bytes: u64,
    pub in_flight_retirement_bytes: u64,
    pub owner_partitions: Vec<PartitionId>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamingTotals {
    pub disk_payload_bytes: u64,
    pub cpu_decoded_bytes: u64,
    pub gpu_effective_bytes: u64,
    pub gpu_allocated_page_bytes: u64,
    pub gpu_staging_bytes: u64,
    pub in_flight_retirement_bytes: u64,
}

impl StreamingTotals {
    fn include(&mut self, row: &ResourceAccountEntry) {
        let add = |total: &mut u64, bytes| *total = total.saturating_add(bytes);
        add(&mut self.disk_payload_bytes, row.disk_payload_bytes);
        add(&mut self.cpu_decoded_bytes, row.cpu_decoded_bytes);
        add(&mut self.gpu_effective_bytes, row.gpu_effective_bytes);
        add(
            &mut self.gpu_allocated_page_bytes,
            row.gpu_allocated_page_bytes,
        );
        add(&mut self.gpu_staging_bytes, row.gpu_staging_bytes);
        add(
            &mut self.in_flight_retirement_bytes,
            row.in_flight_retirement_bytes,
        );
    }

    fn pressure(self, limits: [Option<u64>; 3]) -> f64 {
        // Effective bytes describe utilization of the pages already charged here.
        let gpu = self
            .gpu_allocated_page_bytes
            .saturating_add(self.gpu_staging_bytes)
            .saturating_add(self.in_flight_retirement_bytes);
        [self.disk_payload_bytes, self.cpu_decoded_bytes, gpu]
            .into_iter()
            .zip(limits)
            .filter_map(|(bytes, limit)| Some((bytes, limit?)))
            .map(|(bytes, limit)| match (bytes, limit) {
                (0, _) => 0.0,
                (_, 0) => f64::INFINITY,
                _ => bytes as f64 / limit as f64,
            })
            .fold(0.0, f64::max)
    }
}

/// Active and preloading partitions only. Unowned cached scenes remain in residency_stats().
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamingBudgetReport {
    pub device_generation: u64,
    pub entries: Vec<ResourceAccountEntry>,
    pub totals: StreamingTotals,
    pub over_budget: bool,
}

#[derive(Default)]
pub(super) struct Accounting {
    limits: [Option<u64>; 3],
    generation: u64,
    catalog: BTreeMap<Key, ResourceAccountEntry>,
    by_owner: BTreeMap<PartitionId, BTreeSet<Key>>,
    // A single supplemental lease per product bridges same-frame owner changes.
    pins: BTreeMap<AssetProductRef, AssetLease>,
    report: StreamingBudgetReport,
    pub(super) dirty: bool,
}

impl WorldPartitionState {
    /// Configure independent byte ceilings. None leaves the dimension unrestricted.
    pub fn set_streaming_limits(&mut self, disk: Option<u64>, cpu: Option<u64>, gpu: Option<u64>) {
        self.accounting.limits = [disk, cpu, gpu];
        self.accounting.dirty = true;
    }

    #[must_use]
    pub fn resource_account(
        product_ref: AssetProductRef,
        version: AssetVersion,
    ) -> ResourceAccountEntry {
        ResourceAccountEntry {
            product_ref,
            version,
            disk_payload_bytes: 0,
            cpu_decoded_bytes: 0,
            gpu_effective_bytes: 0,
            gpu_allocated_page_bytes: 0,
            gpu_staging_bytes: 0,
            in_flight_retirement_bytes: 0,
            owner_partitions: Vec::new(),
        }
    }

    /// Replace the host's dependency estimates and measured allocator charges atomically.
    /// Repeated product revisions share one charge (last measurement wins) and union owners.
    /// Passing an empty inventory drops prior device measurements on the next update.
    pub fn set_streaming_resources(
        &mut self,
        device_generation: u64,
        entries: impl IntoIterator<Item = ResourceAccountEntry>,
    ) {
        let accounts = &mut self.accounting;
        accounts.generation = device_generation;
        accounts.catalog.clear();
        accounts.by_owner.clear();
        for mut row in entries {
            let key = (row.product_ref, row.version);
            for owner in row.owner_partitions.drain(..) {
                accounts.by_owner.entry(owner).or_default().insert(key);
            }
            row.gpu_allocated_page_bytes =
                row.gpu_allocated_page_bytes.max(row.gpu_effective_bytes);
            accounts.catalog.insert(key, row);
        }
        accounts.dirty = true;
    }

    #[must_use]
    pub fn streaming_budget_report(&self) -> &StreamingBudgetReport {
        &self.accounting.report
    }
}

impl Accounting {
    pub(super) fn reset_residency(&mut self) -> Self {
        Self {
            limits: self.limits,
            generation: self.generation,
            report: StreamingBudgetReport {
                device_generation: self.generation,
                ..Default::default()
            },
            catalog: std::mem::take(&mut self.catalog),
            by_owner: std::mem::take(&mut self.by_owner),
            dirty: true,
            ..Default::default()
        }
    }

    /// Re-evaluate marginal costs even when the spatial demand is cached. Reservations
    /// include earlier admissions in this tick, with each shared revision charged once.
    pub(super) fn plan(
        &self,
        ordered: &mut [(PartitionId, Demand)],
        chunks: &BTreeMap<PartitionId, Chunk>,
        level: MemoryPressureLevel,
        can_retry: impl Fn(&Chunk) -> bool,
    ) -> Option<BTreeSet<PartitionId>> {
        let mut limits = self.limits;
        if level == MemoryPressureLevel::Elevated {
            limits[1] = limits[1].map(|bytes| bytes / 2);
        }
        if limits == [None; 3] {
            if self.dirty {
                ordered
                    .sort_unstable_by(|(a, x), (b, y)| x.order(*y, level).then_with(|| a.cmp(b)));
            }
            return None;
        }
        let active = |id: &PartitionId| {
            chunks
                .get(id)
                .is_some_and(|c| !matches!(c.phase, ChunkPhase::Backoff { .. }))
        };
        let mut totals = StreamingTotals::default();
        let mut charged = BTreeSet::new();
        let mut costs = BTreeMap::<PartitionId, StreamingTotals>::new();
        for row in &self.report.entries {
            if row.owner_partitions.iter().any(active) {
                totals.include(row);
                charged.insert((row.product_ref, row.version));
                for &owner in &row.owner_partitions {
                    costs.entry(owner).or_default().include(row);
                }
            }
        }
        for (&scene, keys) in &self.by_owner {
            if !active(&scene) {
                for key in keys.difference(&charged) {
                    costs.entry(scene).or_default().include(&self.catalog[key]);
                }
            }
        }
        let pressure =
            |id: &PartitionId| costs.get(id).copied().unwrap_or_default().pressure(limits);
        ordered.sort_unstable_by(|(a, x), (b, y)| {
            x.order(*y, level)
                .then_with(|| pressure(a).total_cmp(&pressure(b)))
                .then_with(|| a.cmp(b))
        });
        let mut admitted = BTreeSet::new();
        for &(scene, demand) in ordered.iter() {
            if chunks.get(&scene).is_some_and(|chunk| !can_retry(chunk)) {
                continue;
            }
            let keys = self.by_owner.get(&scene);
            let mut next = totals;
            if let Some(keys) = keys {
                for key in keys.difference(&charged) {
                    next.include(&self.catalog[key]);
                }
            }
            if !demand.speculative() || next.pressure(limits) <= 1.0 {
                admitted.insert(scene);
                totals = next;
                if let Some(keys) = keys {
                    charged.extend(keys.iter().copied());
                }
            }
        }
        Some(admitted)
    }

    pub(super) fn sync(&mut self, world: &nara_ecs::World, chunks: &BTreeMap<PartitionId, Chunk>) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        let server = world.resource::<AssetServer>();
        let manager = world.resource::<SceneManager>();
        let states = world.resource::<AssetStates>();
        let mut owners = BTreeMap::<AssetProductRef, BTreeSet<PartitionId>>::new();
        let mut rows = BTreeMap::<Key, ResourceAccountEntry>::new();
        for (&scene, chunk) in chunks {
            let lease = match chunk.phase {
                ChunkPhase::Backoff { .. } => continue,
                ChunkPhase::Activating(id) => {
                    let lease = manager.asset_lease(id);
                    // A queued instance can commit without another asset publication.
                    self.dirty |= lease.is_none();
                    lease
                }
                ChunkPhase::Preloading(_) => None,
            };
            if let Some(lease) = lease {
                for &product in lease.products() {
                    owners.entry(product).or_default().insert(scene);
                }
            } else {
                // Before activation, follow required edges only. Weak links stay evictable.
                let mut pending = vec![AssetProductRef::primary(scene.scene)];
                while let Some(product) = pending.pop() {
                    if owners.entry(product).or_default().insert(scene) {
                        pending.extend(
                            server
                                .dependency_graph()
                                .dependencies_of(product)
                                .iter()
                                .filter(|edge| edge.kind.is_required())
                                .map(|edge| edge.target),
                        );
                    }
                }
            }
            for &key in self.by_owner.get(&scene).into_iter().flatten() {
                rows.entry(key)
                    .or_insert_with(|| self.catalog[&key].clone())
                    .owner_partitions
                    .push(scene);
            }
        }
        let mut versions = BTreeMap::new();
        if !owners.is_empty() {
            for (id, state) in states.iter() {
                if let Some(product) = server.product(id)
                    && owners.contains_key(&product)
                {
                    versions.insert(product, state.usable_version().unwrap_or(state.version()));
                }
            }
        }
        for (product, partitions) in owners {
            let version = versions
                .get(&product)
                .copied()
                .unwrap_or(AssetVersion::ZERO);
            let key = (product, version);
            // A zero-version estimate for an unpublished product follows its first
            // publication. Explicit old and new revisions remain separate charges.
            let estimate = (product, AssetVersion::ZERO);
            if version != AssetVersion::ZERO
                && let Some(mut pending) = rows.remove(&estimate)
            {
                pending.version = version;
                rows.entry(key)
                    .and_modify(|row| {
                        row.owner_partitions
                            .extend_from_slice(&pending.owner_partitions);
                    })
                    .or_insert(pending);
            }
            let row = rows.entry(key).or_insert_with(|| {
                self.catalog
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| WorldPartitionState::resource_account(product, version))
            });
            row.owner_partitions.extend(partitions);
            row.owner_partitions.sort_unstable();
            row.owner_partitions.dedup();
            measure_cpu(world, server, row);
        }
        let mut totals = StreamingTotals::default();
        let mut live = BTreeSet::new();
        for row in rows.values() {
            totals.include(row);
            if row
                .owner_partitions
                .iter()
                .any(|&scene| row.product_ref != AssetProductRef::primary(scene.scene))
            {
                live.insert(row.product_ref);
                self.pins
                    .entry(row.product_ref)
                    .or_insert_with(|| server.acquire_lease(row.product_ref));
            }
        }
        self.pins.retain(|product, _| live.contains(product));
        self.report = StreamingBudgetReport {
            device_generation: self.generation,
            entries: rows.into_values().collect(),
            totals,
            over_budget: totals.pressure(self.limits) > 1.0,
        };
    }
}

fn measure_cpu(world: &nara_ecs::World, server: &AssetServer, row: &mut ResourceAccountEntry) {
    let product = row.product_ref;
    if let Some(handle) = server.get_product_handle::<SceneAsset>(product)
        && let Some(scene) = world.resource::<Assets<SceneAsset>>().get(handle)
    {
        row.disk_payload_bytes = scene.bytes().len() as u64;
        row.cpu_decoded_bytes = row.disk_payload_bytes
            + size_of_val(scene.asset_dependencies()) as u64
            + size_of_val(scene.deferred_asset_dependencies()) as u64;
    } else if let Some(handle) = server.get_product_handle::<ImageAsset>(product)
        && let Some(image) = world
            .get_resource::<Assets<ImageAsset>>()
            .and_then(|a| a.get(handle))
    {
        row.cpu_decoded_bytes = image.mips().map(|mip| mip.bytes.len() as u64).sum();
    } else if let Some(handle) = server.get_product_handle::<MeshAsset>(product)
        && let Some(mesh) = world
            .get_resource::<Assets<MeshAsset>>()
            .and_then(|a| a.get(handle))
    {
        row.cpu_decoded_bytes = mesh_bytes(mesh);
    }
}

fn mesh_bytes(mesh: &MeshAsset) -> u64 {
    fn stream<T>(values: Option<&[T]>) -> u64 {
        values.map_or(0, |v| size_of_val(v) as u64)
    }
    let attrs = mesh.attributes();
    let indices = match mesh.indices() {
        Indices::U16(v) => stream(Some(v)),
        Indices::U32(v) => stream(Some(v)),
    };
    let mut bytes = indices
        + size_of_val(mesh.positions()) as u64
        + size_of_val(mesh.submeshes()) as u64
        + size_of_val(mesh.default_morph_weights()) as u64
        + stream(mesh.aux())
        + stream(attrs.normals.as_deref())
        + stream(attrs.tangents.as_deref())
        + stream(attrs.tex_coords_0.as_deref())
        + stream(attrs.tex_coords_1.as_deref())
        + stream(attrs.colors.as_deref())
        + stream(attrs.skin.as_deref());
    for target in mesh.morph_targets() {
        for delta in [&target.positions, &target.normals, &target.tangents]
            .into_iter()
            .flatten()
        {
            bytes += match delta {
                MorphDelta3d::Dense(v) => stream(Some(v)),
                MorphDelta3d::Sparse { indices, values } => {
                    stream(Some(indices)) + stream(Some(values))
                }
            };
        }
    }
    bytes
}
