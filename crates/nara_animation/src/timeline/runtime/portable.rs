//! Strict fixed-tick recovery. Only stable references cross this boundary. The host
//! owns the topology and catalog, including their mapping to local ECS and asset slots.
use super::*;
use activation::{ActivationSnapshot, ActiveTarget};
use nara_asset::{AssetServer, source::content_digest};
use nara_core::AssetId;
use nara_scene_data::EntityIdentity;
use std::collections::{HashMap, HashSet};

mod codec;
mod events;
use events::Event;

type Key = [u8; 17];
type Timeline = Handle<TimelineAsset>;
type Result<T> = std::result::Result<T, TimelinePortableError>;
use TimelinePortableError as Error;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TimelinePortableError {
    #[error("expected a strict timeline world at a committed fixed boundary")]
    NotStrict,
    #[error("missing, ambiguous or incompatible timeline entity identity")]
    Entity,
    #[error("missing, ambiguous or incompatible timeline asset")]
    Asset,
    #[error("invalid timeline snapshot state")]
    Invalid,
    #[error(transparent)]
    Wire(#[from] nara_core::wire::WireError),
}

/// A complete strict timeline checkpoint. Entity keys are opaque to animation.
/// Asset IDs are assigned by the host and verified against the immutable catalog.
/// Restore the simulation clock separately at the same fixed boundary.
pub struct TimelinePortableSnapshot {
    catalog: BTreeMap<AssetId, [u8; 32]>,
    players: BTreeMap<Key, Player>,
    // Standalone bindings can outlive a removed TimelinePlayer and resolve targets upon re-attach.
    bindings: BTreeMap<Key, Bindings>,
    // Cleanup may still own claims from a replaced or removed player.
    runtime: BTreeMap<Key, (AssetId, bool)>,
    // Tracks replaced/discarded players even after Once completion pruned runtime.players.
    discarded: BTreeSet<Key>,
    claims: BTreeMap<Key, Claims>,
    tick: u64,
    events: Vec<Event>,
}

struct Player {
    source: EntityUuid,
    timeline: AssetId,
    incarnation: u32,
    fixed: Option<FixedTimelineCursor>,
    rate: Option<(i32, u32)>,
    ordinals: BTreeMap<(u32, u32), u64>,
    state: TimelinePlaybackState,
    time_secs: f32,
    speed: f32,
    loop_mode: TimelineLoopMode,
    sampling: bool,
    revision: Option<AssetId>,
    cursor: Option<Cursor>,
    seek: Option<Seek>,
    error: Option<TimelinePlaybackError>,
}
struct Bindings {
    entities: BTreeMap<EntityUuid, Key>,
    named: BTreeMap<String, Key>,
}
struct Claims {
    original: bool,
    disabled: bool,
    owner: Option<Key>,
    owners: BTreeMap<Key, Activation>,
}

fn strict(world: &World) -> Result<&TimelineRuntime> {
    let runtime = world
        .get_resource::<TimelineRuntime>()
        .ok_or(Error::NotStrict)?;
    if !world.contains_resource::<output::Catalog>()
        || !world.contains_resource::<TimelineOutputs>()
        || !world.contains_resource::<DiscardedPlayers>()
        || !world.contains_resource::<ActivationDisables>()
        || world
            .get_resource::<output::Staged>()
            .is_none_or(|staged| !staged.0.is_empty())
        || !runtime.pending.is_empty()
    {
        return Err(Error::NotStrict);
    }
    Ok(runtime)
}

fn players(world: &World) -> impl Iterator<Item = (Entity, &TimelinePlayer)> {
    world
        .archetypes()
        .iter()
        .flat_map(|a| a.entities())
        .filter_map(|row| Some((row.id(), world.get::<TimelinePlayer>(row.id())?)))
}

fn bindings_entities(world: &World) -> impl Iterator<Item = (Entity, &TimelineBindings)> {
    world
        .archetypes()
        .iter()
        .flat_map(|a| a.entities())
        .filter_map(|row| Some((row.id(), world.get::<TimelineBindings>(row.id())?)))
}

fn source(world: &World, e: Entity) -> Result<EntityUuid> {
    world
        .get::<EntityIdentity>(e)
        .map(|id| id.0)
        .ok_or(Error::Entity)
}

fn fingerprint(world: &World, handle: Timeline) -> Result<[u8; 32]> {
    let mut bytes = assets(world)
        .get(handle)
        .ok_or(Error::Asset)?
        .encode_cooked()
        .map_err(|_| Error::Asset)?;
    // Match both inputs of FixedCheckpoint::encode, including a published product if present.
    if let Some(product) = world
        .get_resource::<AssetServer>()
        .and_then(|s| s.product(handle.id()))
    {
        bytes.extend(product.to_bytes());
    }
    Ok(content_digest(&bytes))
}

impl TimelinePortableSnapshot {
    /// Capture a committed strict world. Supply a unique key for each referenced entity
    /// (including disabled targets) and a stable ID for each distinct catalog handle.
    pub fn capture_world(
        world: &World,
        entity_key: impl Fn(&World, Entity) -> Result<[u8; 17]>,
        asset_key: impl Fn(&World, Handle<TimelineAsset>) -> Result<AssetId>,
    ) -> Result<Self> {
        let runtime = strict(world)?;
        let mut entities = HashMap::new();
        let mut keys = HashSet::new();
        let mut key = |e| {
            if let Some(&k) = entities.get(&e) {
                return Ok(k);
            }
            world.get_entity(e).map_err(|_| Error::Entity)?;
            let k = entity_key(world, e)?;
            if !keys.insert(k) {
                return Err(Error::Entity);
            }
            entities.insert(e, k);
            Ok(k)
        };
        let mut catalog = BTreeMap::new();
        let mut handles = HashMap::new();
        let mut asset = |h| {
            if let Some(&id) = handles.get(&h) {
                return Ok(id);
            }
            let id = asset_key(world, h)?;
            if catalog.insert(id, fingerprint(world, h)?).is_some() {
                return Err(Error::Asset);
            }
            handles.insert(h, id);
            Ok(id)
        };
        let mut saved = BTreeMap::new();
        for (e, p) in players(world) {
            if p.clock != SimClock::Fixed {
                return Err(Error::NotStrict);
            }
            saved.insert(
                key(e)?,
                Player {
                    source: source(world, e)?,
                    timeline: asset(p.timeline)?,
                    incarnation: p.incarnation,
                    fixed: p.fixed,
                    rate: p.rate,
                    ordinals: p.ordinals.clone(),
                    state: p.state,
                    time_secs: p.time_secs,
                    speed: p.speed,
                    loop_mode: p.loop_mode,
                    sampling: p.sampling,
                    revision: p.revision.as_ref().map(|&(h, _)| asset(h)).transpose()?,
                    cursor: p.cursor,
                    seek: p.seek,
                    error: p.error.clone(),
                },
            );
        }
        let mut saved_bindings = BTreeMap::new();
        for (e, b) in bindings_entities(world) {
            saved_bindings.insert(
                key(e)?,
                Bindings {
                    entities: b
                        .entities
                        .iter()
                        .map(|(&id, &target)| Ok((id, key(target)?)))
                        .collect::<Result<_>>()?,
                    named: b
                        .named
                        .iter()
                        .map(|(name, &target)| Ok((name.clone(), key(target)?)))
                        .collect::<Result<_>>()?,
                },
            );
        }
        let discarded_entities = &world.resource::<DiscardedPlayers>().0;
        let mut live = BTreeMap::new();
        for (&e, p) in &runtime.players {
            live.insert(
                key(e)?,
                (asset(p.timeline)?, discarded_entities.contains(&e)),
            );
        }
        let mut discarded = BTreeSet::new();
        for &e in discarded_entities {
            if world.get_entity(e).is_ok() {
                discarded.insert(key(e)?);
            }
        }
        let mut claims = BTreeMap::new();
        let fixed = runtime.players.keys().copied().collect();
        for (target, (state, disabled, owner)) in runtime.activations.snapshot(world, &fixed).0 {
            claims.insert(
                key(target)?,
                Claims {
                    original: state.original,
                    disabled,
                    owner: owner.map(&mut key).transpose()?,
                    owners: state
                        .owners
                        .into_iter()
                        .map(|(e, a)| Ok((key(e)?, a)))
                        .collect::<Result<_>>()?,
                },
            );
        }
        let outputs = world.resource::<TimelineOutputs>();
        let events = outputs
            .events()
            .iter()
            .map(|(id, event)| Event::capture(*id, event, &mut key, &mut asset))
            .collect::<Result<_>>()?;
        let snapshot = Self {
            catalog,
            players: saved,
            bindings: saved_bindings,
            runtime: live,
            discarded,
            claims,
            tick: outputs.tick(),
            events,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Resolve all references and build the complete replacement before touching the world.
    /// A resolver must return the candidate entity or catalog handle for the exact supplied ID.
    pub fn restore_world(
        &self,
        world: &mut World,
        resolve_entity: impl Fn(&World, [u8; 17]) -> Result<Entity>,
        resolve_asset: impl Fn(&World, AssetId) -> Result<Handle<TimelineAsset>>,
    ) -> Result<()> {
        let current = strict(world)?;
        let mut replaced: BTreeSet<_> = current.players.keys().copied().collect();
        let mut resolved = BTreeMap::new();
        let mut handles = HashSet::new();
        for (&id, &digest) in &self.catalog {
            let h = resolve_asset(world, id)?;
            if !handles.insert(h) || fingerprint(world, h)? != digest {
                return Err(Error::Asset);
            }
            resolved.insert(id, h);
        }
        let mut mapped = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut entity = |key| {
            if let Some(&e) = mapped.get(&key) {
                return Ok(e);
            }
            let e = resolve_entity(world, key)?;
            if world.get_entity(e).is_err() || !seen.insert(e) {
                return Err(Error::Entity);
            }
            mapped.insert(key, e);
            Ok(e)
        };
        let mut restored = BTreeMap::new();
        let mut grids = BTreeSet::new();
        for (&key, p) in &self.players {
            let e = entity(key)?;
            if source(world, e)? != p.source {
                return Err(Error::Entity);
            }
            let revision = p.revision.map(|id| {
                let h = resolved[&id];
                (h, assets(world).slot_revision(h))
            });
            if let (Some(c), Some((h, _))) = (p.fixed, &revision) {
                let a = assets(world).get(*h).ok_or(Error::Asset)?;
                if grids.insert((*h, c.step)) {
                    fixed::validate(a, c.step).map_err(|_| Error::Invalid)?;
                }
                if c.nanos > c.key(a.duration()) {
                    return Err(Error::Invalid);
                }
            }
            restored.insert(
                e,
                TimelinePlayer {
                    timeline: resolved[&p.timeline],
                    incarnation: p.incarnation,
                    clock: SimClock::Fixed,
                    fixed: p.fixed,
                    rate: p.rate,
                    ordinals: p.ordinals.clone(),
                    state: p.state,
                    time_secs: p.time_secs,
                    speed: p.speed,
                    loop_mode: p.loop_mode,
                    sampling: p.sampling,
                    revision,
                    cursor: p.cursor,
                    seek: p.seek,
                    error: p.error.clone(),
                },
            );
        }
        let mut restored_bindings = BTreeMap::new();
        for (&key, b) in &self.bindings {
            let e = entity(key)?;
            restored_bindings.insert(
                e,
                TimelineBindings {
                    entities: b
                        .entities
                        .iter()
                        .map(|(&id, &k)| Ok((id, entity(k)?)))
                        .collect::<Result<_>>()?,
                    named: b
                        .named
                        .iter()
                        .map(|(name, &k)| Ok((name.clone(), entity(k)?)))
                        .collect::<Result<_>>()?,
                },
            );
        }
        let mut runtime = BTreeMap::new();
        let mut discarded = BTreeSet::new();
        for (&key, &(id, removed)) in &self.runtime {
            let e = entity(key)?;
            replaced.insert(e);
            if removed {
                discarded.insert(e);
            }
            runtime.insert(
                e,
                RuntimePlayer {
                    clock: SimClock::Fixed,
                    timeline: resolved[&id],
                    pose: None,
                    activations: BTreeSet::new(),
                },
            );
        }
        for &key in &self.discarded {
            discarded.insert(entity(key)?);
        }
        let mut claims = ActivationSnapshot(BTreeMap::new());
        for (&key, c) in &self.claims {
            let target = entity(key)?;
            let mut owners = BTreeMap::new();
            for (&k, &claim) in &c.owners {
                let owner = entity(k)?;
                runtime
                    .get_mut(&owner)
                    .ok_or(Error::Invalid)?
                    .activations
                    .insert(target);
                owners.insert(owner, claim);
            }
            let owner = c.owner.map(&mut entity).transpose()?;
            let state = ActiveTarget {
                original: c.original,
                owners,
            };
            if owner.is_some() && owner != state.winner(world) {
                return Err(Error::Invalid);
            }
            claims.0.insert(target, (state, c.disabled, owner));
        }
        let mut budget = MAX_MESSAGE_BYTES_PER_UPDATE;
        let mut outputs = TimelineOutputs {
            tick: self.tick,
            events: Vec::new(),
        };
        for event in &self.events {
            let output =
                event.restore(world, resolved[&event.timeline], &mut entity, &mut budget)?;
            outputs.events.push((event.id, output));
        }
        let stale_players: Vec<_> = players(world)
            .map(|(e, _)| e)
            .filter(|e| !restored.contains_key(e))
            .collect();
        let stale_bindings: Vec<_> = bindings_entities(world)
            .map(|(e, _)| e)
            .filter(|e| !restored_bindings.contains_key(e))
            .collect();
        // Commit. Replacing components runs discard hooks, so restore the queue last.
        for e in stale_players {
            world.entity_mut(e).remove::<TimelinePlayer>();
        }
        for e in stale_bindings {
            world.entity_mut(e).remove::<TimelineBindings>();
        }
        for (e, p) in restored {
            world.entity_mut(e).insert(p);
        }
        for (e, b) in restored_bindings {
            world.entity_mut(e).insert(b);
        }
        world.resource_scope(|world, mut state: Mut<TimelineRuntime>| {
            state.players = runtime;
            state.activations.restore(world, &replaced, &claims);
            state.fixed_messages = MessageBudget::default();
        });
        world.resource_mut::<DiscardedPlayers>().0 = discarded;
        output::reset(world);
        world.insert_resource(outputs);
        Ok(())
    }
}
