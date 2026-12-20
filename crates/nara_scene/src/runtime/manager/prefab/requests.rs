use super::*;
use nara_asset::{
    AssetPrefetches, AssetRequest, AssetRequestStatus, AssetRequests, AssetSlotRevision,
};
use nara_ecs::{Message, Resource};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy)]
pub struct PrefabSpawnRequest {
    pub prefab: AssetId,
    pub options: PrefabInstantiateOptions,
}

impl PrefabSpawnRequest {
    pub fn new(prefab: AssetId) -> Self {
        Self {
            prefab,
            options: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrefabSpawnTicket(u64);

#[derive(Debug, Message, thiserror::Error)]
#[error("prefab request {request:?} for {prefab} blocked by {blocking_product}: {source}")]
pub struct PrefabSpawnFailed {
    pub request: PrefabSpawnTicket,
    pub prefab: AssetId,
    pub blocking_product: AssetProductRef,
    pub source: SceneError,
}

/// Queue an additive spawn. Observe [PrefabReady] on success or read [PrefabSpawnFailed].
#[derive(Default, Resource)]
pub struct PrefabSpawnRequests {
    pending: BTreeMap<PrefabSpawnTicket, Pending>,
}

impl PrefabSpawnRequests {
    pub fn request_spawn(&mut self, request: PrefabSpawnRequest) -> PrefabSpawnTicket {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("prefab ticket IDs exhausted");
        let ticket = PrefabSpawnTicket(id);
        self.pending.insert(
            ticket,
            Pending {
                request,
                root: None,
                snapshot: None,
                prefetches: Default::default(),
                blocking: AssetProductRef::primary(request.prefab),
            },
        );
        ticket
    }

    pub fn is_pending(&self, ticket: PrefabSpawnTicket) -> bool {
        self.pending.contains_key(&ticket)
    }

    /// Releases outstanding subscriptions without emitting a failure or spawning entities.
    pub fn cancel(&mut self, ticket: PrefabSpawnTicket) -> bool {
        self.pending.remove(&ticket).is_some()
    }
}

struct Pending {
    request: PrefabSpawnRequest,
    root: Option<(u64, AssetRequest<PrefabAsset>)>,
    snapshot: Option<(AssetSlotRevision, SceneDependencies)>,
    prefetches: AssetPrefetches,
    blocking: AssetProductRef,
}

impl Pending {
    fn advance(
        &mut self,
        world: &mut World,
        ticket: PrefabSpawnTicket,
    ) -> Result<bool, SceneError> {
        self.request
            .options
            .instance_uuid
            .get_or_insert_with(|| world.resource_mut::<SceneManager>().next_prefab_uuid());
        let PrefabSpawnRequest { prefab, options } = self.request;
        let root = AssetProductRef::primary(prefab);
        self.blocking = root;
        validate_parent(world, prefab, options.parent)?;
        let generation = world.resource::<AssetServer>().runtime_source_generation();
        let (mount, request) = self.root.get_or_insert_with(|| {
            (
                generation,
                world.resource_mut::<AssetRequests>().request(prefab),
            )
        });
        let changed = || SceneError::DependencyChanged {
            scene_id: prefab,
            reference: root,
        };
        if *mount != generation {
            return Err(changed());
        }
        let handle = match request.status() {
            AssetRequestStatus::Pending(_) => return Ok(false),
            AssetRequestStatus::Ready(handle) => handle,
            AssetRequestStatus::Failed(error) => {
                self.blocking = error.blocking_product;
                return Err(SceneError::ManagedAsset(Box::new(error)));
            }
            AssetRequestStatus::Cancelled => {
                return Err(SceneError::ActivationCancelled { scene_id: prefab });
            }
        };
        let assets = world.resource::<Assets<PrefabAsset>>();
        let revision = assets.slot_revision(handle);
        let asset = assets.get(handle).ok_or_else(changed)?.clone();
        if self.snapshot.is_none() {
            let registry = world.resource::<SceneRegistry>().loader.native_registry()?;
            let cooked = CookedPrefab::parse(asset.bytes())?;
            let template = cooked.prepare_template(&registry, options.unknown_components)?;
            let deps = SceneDependencies::new(
                world,
                root,
                asset.asset_dependencies(),
                true,
                options.skip_unregistered_dependencies,
                world.resource::<AssetServer>().acquire_lease(root),
                optional_products(world, &template),
            )?;
            self.snapshot = Some((revision, deps));
        }
        let (original, deps) = self.snapshot.as_mut().expect("initialized prefab snapshot");
        if *original != revision {
            return Err(changed());
        }
        let (ready, total) = deps
            .advance(world, Some(&mut self.prefetches))
            .inspect_err(|_| {
                self.blocking = deps.blocking;
            })?;
        if ready < total {
            return Ok(false);
        }
        instantiate_prefab_asset(
            world,
            prefab,
            &asset,
            options,
            DependencyInput::Ready {
                ticket,
                dependencies: deps,
                handle,
                revision,
            },
            &mut None,
            Default::default(),
        )?;
        Ok(true)
    }
}

pub(in crate::runtime::manager) fn advance_requests(world: &mut World) {
    // Keep later tickets visible to activation hooks. New requests start next frame.
    let tickets: Vec<_> = world
        .resource::<PrefabSpawnRequests>()
        .pending
        .keys()
        .copied()
        .collect();
    for ticket in tickets {
        let Some(mut pending) = world
            .resource_mut::<PrefabSpawnRequests>()
            .pending
            .remove(&ticket)
        else {
            continue;
        };
        match pending.advance(world, ticket) {
            Ok(false) => {
                world
                    .resource_mut::<PrefabSpawnRequests>()
                    .pending
                    .insert(ticket, pending);
            }
            Ok(true) => {}
            Err(source) => {
                let blocking_product = match &source {
                    SceneError::AssetKindMismatch { reference, .. } => **reference,
                    SceneError::DependencyChanged { reference, .. }
                    | SceneError::DependencyNotResident { reference, .. }
                    | SceneError::ConflictingDependencyKinds { reference, .. }
                    | SceneError::DependencyLoad { reference, .. }
                    | SceneError::LoadFailed { reference, .. } => *reference,
                    _ => pending.blocking,
                };
                world
                    .resource_mut::<Messages<PrefabSpawnFailed>>()
                    .write(PrefabSpawnFailed {
                        request: ticket,
                        prefab: pending.request.prefab,
                        blocking_product,
                        source,
                    });
            }
        }
    }
}
