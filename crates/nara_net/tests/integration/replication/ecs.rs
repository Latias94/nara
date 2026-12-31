use super::*;
use nara_ecs::{Component, Entity, World};
use nara_net::schema::{
    EcsProjections, ProjectionChanges, ProjectionSource, QuarantinedReplica, ReplicaScope,
};
use reelback_core::{ScopeEpochTracker, ScopeId};
use std::sync::Arc;

#[derive(Component, Default, Debug, PartialEq)]
pub(super) struct Health {
    pub value: u32,
}
#[derive(Component, Debug, PartialEq)]
struct Position {
    x: f32,
    y: f32,
}
#[derive(Component, Debug, PartialEq)]
struct Label(String);
fn position() -> ComponentSchema {
    static F: [FieldDesc; 3] = [
        PRESENT,
        FieldDesc::new("x", FieldKind::SimF32),
        FieldDesc::new("y", FieldKind::SimF32),
    ];
    ComponentSchema::new("test.Position", 1, &F).unwrap()
}
pub(super) fn health_registry() -> EcsProjections {
    let mut registry = EcsProjections::default();
    registry
        .bind::<Health>(
            health(),
            |h, w| {
                w[0] = h.value;
                Ok(())
            },
            |w| Ok(Health { value: w[0] }),
        )
        .unwrap();
    registry
}
fn registry() -> EcsProjections {
    let mut r = health_registry();
    r.bind::<Position>(
        position(),
        |p, w| {
            for (word, v) in w.iter_mut().zip([p.x, p.y]) {
                *word = wire::encode_sim_f32(v).map_err(|_| NetError::NonFinite)?;
            }
            Ok(())
        },
        |w| {
            Ok(Position {
                x: f32::from_bits(w[0]),
                y: f32::from_bits(w[1]),
            })
        },
    )
    .unwrap();
    static F: [FieldDesc; 2] = [
        PRESENT,
        FieldDesc::new("name", FieldKind::InternedId { bits: 8 }),
    ];
    let mut table = InternedStringTable::new(2, 512);
    let label = "replicated character label";
    table.intern(label).unwrap();
    table.intern(&"a".repeat(256)).unwrap();
    let table = Arc::new(table);
    let labels = table.clone();
    r.bind::<Label>(
        ComponentSchema::new("test.Label", 1, &F).unwrap(),
        move |v, w| {
            w[0] = labels
                .lookup(&v.0)
                .ok_or(NetError::Malformed("unknown label"))?
                .0;
            Ok(())
        },
        move |w| {
            Ok(Label(
                table.resolve(nara_net::schema::InternedId(w[0]))?.into(),
            ))
        },
    )
    .unwrap();
    r
}

pub(super) struct Pair {
    pub world: World,
    pub source: ProjectionSource,
    pub registry: Arc<EcsProjections>,
    pub room: ServerRoom,
    pub client: ReplicaScope,
}
impl Pair {
    pub fn new(r: EcsProjections, retain: bool) -> Self {
        let registry = Arc::new(r);
        Self {
            room: ServerRoom::new(registry.table().clone(), Default::default()),
            world: World::new(),
            source: Default::default(),
            client: ReplicaScope::new(registry.clone(), ScopeId::DEFAULT, retain),
            registry,
        }
    }
    pub fn publish(
        &mut self,
        t: u64,
        rows: &[(EntityKey, Entity)],
        budget: usize,
    ) -> Result<(), NetError> {
        // This fixture uses a single unsharded scope and preflights it before
        // publishing. Multi-connection rooms plan only their individual AOIs.
        nara_net::rooms::RecoveryPlan::single(self.registry.table(), rows.len(), budget)?;
        self.source.publish(
            &self.world,
            &self.registry,
            &mut self.room,
            CompletedTick(t),
            rows.iter().copied(),
            budget,
        )
    }
    pub fn cut(&mut self, t: u64, rows: &[(EntityKey, Entity)]) -> AuthorityCutV1 {
        self.publish(t, rows, 256 * 1024).unwrap();
        self.visible(rows.iter().map(|&(k, _)| (k, 1)))
    }
    fn published_cut(
        &mut self,
        tick: u64,
        epoch: u32,
        rows: &[(EntityKey, Entity)],
    ) -> AuthorityCutV1 {
        self.source
            .publish(
                &self.world,
                &self.registry,
                &mut self.room,
                nara_net::schema::ProjectionTick {
                    tick: CompletedTick(tick),
                    epoch,
                },
                rows.iter().copied(),
                4096,
            )
            .unwrap();
        self.source
            .cut(
                &self.room,
                ScopeId::DEFAULT,
                epoch,
                rows.iter().map(|&(key, _)| (key, 1)),
            )
            .unwrap()
    }
    fn visible(&self, rows: impl IntoIterator<Item = (EntityKey, u64)>) -> AuthorityCutV1 {
        let c = self
            .source
            .cut(&self.room, ScopeId::DEFAULT, 0, rows)
            .unwrap();
        AuthorityCutV1::decode(&c.encode().unwrap()).unwrap()
    }
}
pub(super) fn apply(
    client: &mut ReplicaScope,
    world: &mut World,
    cut: &AuthorityCutV1,
) -> Result<ProjectionChanges, NetError> {
    client.apply(world, std::slice::from_ref(cut), &ScopeEpochTracker::new())
}
#[test]
fn ecs_replication_rejects_bad_packets_without_touching_entities_or_change_ticks() {
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;
    let mut net = Pair::new(registry(), false);
    let mut world = World::new();
    let unrelated = world.spawn(Position { x: 25., y: -1. }).id();
    let k = key(8, 1);
    let e = net
        .world
        .spawn((
            Position { x: 2., y: -0. },
            Health { value: 97 },
            Label("replicated character label".into()),
        ))
        .id();
    let first = net.cut(1, &[(k, e)]);
    assert_eq!(
        apply(&mut net.client, &mut world, &first).unwrap().spawned,
        [k]
    );
    let local = net.client.entity(k).unwrap();
    let stamp = |w: &World| {
        w.entity(local)
            .get_ref::<Position>()
            .unwrap()
            .last_changed()
    };
    let before = stamp(&world);
    world.increment_change_tick();
    net.world
        .entity_mut(e)
        .insert((Position { x: 7., y: 0. }, Health { value: 95 }))
        .remove::<Label>();
    let second = net.cut(2, &[(k, e)]);
    let mut invalid = second.clone();
    invalid
        .entries
        .iter_mut()
        .find(|e| e.component == position().id())
        .unwrap()
        .words[1] = f32::NAN.to_bits();
    let mut incomplete = second.clone();
    incomplete.entries.pop();
    let mut oversized = second.clone();
    oversized.entries[0].words.resize(4097, 0);
    let mut bad_label = second.clone();
    bad_label
        .entries
        .iter_mut()
        .find(|e| e.component != position().id() && e.component != health().id())
        .unwrap()
        .words = vec![1, 99];
    let mut corrupt = second.encode().unwrap();
    corrupt[3] = b'2';
    assert!(AuthorityCutV1::decode(&corrupt).is_err());
    assert!(AuthorityCutV1::decode(&vec![0; 256 * 1024 + 1]).is_err());
    for c in [invalid, incomplete, oversized, bad_label, first] {
        assert!(apply(&mut net.client, &mut world, &c).is_err());
        assert_eq!(net.client.tick(), Some(CompletedTick(1)));
        assert_eq!(net.client.iter().collect::<Vec<_>>(), [(k, local)]);
        assert_eq!(
            world.get::<Position>(local),
            Some(&Position { x: 2., y: 0. })
        );
        assert_eq!(world.get::<Position>(local).unwrap().y.to_bits(), 0);
        assert_eq!(stamp(&world), before);
        assert_eq!(world.get::<Health>(local).unwrap().value, 97);
        assert_eq!(
            world.get::<Label>(local).unwrap().0,
            "replicated character label"
        );
        assert_eq!(world.get::<Position>(unrelated).unwrap().x, 25.);
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.contains::<Position>())
                .count(),
            2
        );
    }
    assert_eq!(
        apply(&mut net.client, &mut world, &second).unwrap().updated,
        [k]
    );
    assert_eq!(world.get::<Position>(local).unwrap().x, 7.);
    assert!(world.get::<Label>(local).is_none());
    assert_eq!(net.client.key(local), Some(k));
}

#[test]
fn ecs_replication_prunes_required_components_on_spawn_delta_and_replacement() {
    #[derive(Component, Default)]
    struct ClientOnly;
    #[derive(Component)]
    #[require(Health, ClientOnly)]
    struct NeedsHealth(u32);
    static F: [FieldDesc; 2] = [
        PRESENT,
        FieldDesc::new("v", FieldKind::BoundedU32 { min: 0, max: 31 }),
    ];
    let mut r = health_registry();
    r.bind::<NeedsHealth>(
        ComponentSchema::new("test.NeedsHealth", 1, &F).unwrap(),
        |v, w| {
            w[0] = v.0;
            Ok(())
        },
        |w| Ok(NeedsHealth(w[0])),
    )
    .unwrap();
    let mut net = Pair::new(r, false);
    let mut world = World::new();
    let mut previous: Option<Entity> = None;
    let e = net.world.spawn_empty().id();
    for (tick, generation, has_a, has_b) in [
        (1, 1, true, false),
        (2, 1, false, false),
        (3, 1, true, false),
        (4, 1, true, true),
        (5, 1, true, false),
        (6, 2, true, false),
        (7, 2, true, false),
    ] {
        if has_a {
            net.world.entity_mut(e).insert(NeedsHealth(14));
        } else {
            net.world.entity_mut(e).remove::<NeedsHealth>();
        }
        if has_b {
            net.world.entity_mut(e).insert(Health { value: 27 });
        } else {
            net.world.entity_mut(e).remove::<Health>();
        }
        if tick == 7 {
            world
                .entity_mut(previous.unwrap())
                .insert(Health::default());
        }
        let k = key(8, generation);
        let c = net.cut(tick, &[(k, e)]);
        apply(&mut net.client, &mut world, &c).unwrap();
        let local = net.client.entity(k).unwrap();
        if let Some(old) = previous {
            assert_eq!(local == old, tick != 6);
            if tick == 6 {
                assert!(world.get_entity(old).is_err());
            }
        }
        assert_eq!(
            world.get::<NeedsHealth>(local).map(|a| a.0),
            has_a.then_some(14)
        );
        assert_eq!(
            world.get::<Health>(local).map(|b| b.value),
            has_b.then_some(27)
        );
        assert!(world.get::<ClientOnly>(local).is_some());
        previous = Some(local);
    }
}

#[test]
fn rejected_tick_preserves_previous_table_and_allows_retry() {
    let mut net = Pair::new(registry(), false);
    let e = net.world.spawn(Health { value: 10 }).id();
    let k = key(8, 2);
    let first = net.cut(1, &[(k, e)]);
    net.world.entity_mut(e).insert(Health { value: 9 });
    assert!(net.publish(2, &[(key(8, 1), e)], 4096).is_err());
    assert!(net.publish(2, &[(k, e), (key(8, 3), e)], 4096).is_err());
    net.world
        .entity_mut(e)
        .insert(Position { x: f32::NAN, y: 0. });
    assert!(net.publish(2, &[(k, e)], 4096).is_err());
    assert_eq!(net.visible([(k, 1)]), first);
    net.world.entity_mut(e).remove::<Position>();
    net.cut(2, &[(k, e)]);
    assert_eq!(
        net.room.shadow().latest_words(k, health().id()),
        Some(&[1, 9][..])
    );
    net.cut(3, &[]);
    assert!(net.publish(4, &[(k, e)], 4096).is_err());
    net.cut(4, &[(key(8, 3), e)]);
}

#[test]
fn a_delta_must_leave_a_recoverable_snapshot_after_loss_of_the_only_baseline() {
    let mut net = Pair::new(registry(), false);
    let mut world = World::new();
    let e = net
        .world
        .spawn((Health { value: 10 }, Label("a".repeat(256))))
        .id();
    let extra = net.world.spawn(Health { value: 20 }).id();
    let k = key(8, 1);
    let other = key(9, 1);
    let first = net.cut(1, &[(k, e)]);
    let budget = first.encode().unwrap().len();
    apply(&mut net.client, &mut world, &first).unwrap();
    let mut peer = PeerReplicationState::new(PeerId(7));
    let meta = encode(&peer, &net.room, k, health().id()).1;
    let batch = peer.record_sent_batch(vec![meta]).unwrap();
    assert_eq!(peer.on_state_ack(batch, 1), 1);
    let wide = [(k, e), (other, extra)];
    // The existing actor is unchanged, so an ACKed peer needs only the three
    // new records. Even their worst-case compact prefix batch fits.
    let mut roomy = ServerRoom::new(net.registry.table().clone(), Default::default());
    let mut publisher = ProjectionSource::default();
    publisher
        .publish(
            &net.world,
            &net.registry,
            &mut roomy,
            CompletedTick(2),
            wide,
            4096,
        )
        .unwrap();
    let delta_cost = reelback_core::wire_tags::STATE_BATCH_HEADER_BYTES
        + roomy
            .schemas()
            .schemas()
            .iter()
            .map(|schema| {
                let (bytes, meta) = encode(&peer, &roomy, other, schema.id());
                assert!(meta.is_full);
                reelback_core::wire_tags::COMPACT_STATE_RECORD_MAX_PREFIX_BYTES + bytes.len()
            })
            .sum::<usize>();
    assert!(delta_cost <= budget);
    let full = publisher
        .cut(&roomy, ScopeId::DEFAULT, 0, [(k, 1), (other, 1)])
        .unwrap();
    assert!(full.encode().unwrap().len() > budget);
    assert!(
        matches!(net.publish(2,&wide,budget),Err(NetError::BudgetExceeded { kind: "full recovery bytes", actual, limit }) if actual > limit)
    );
    assert_eq!(net.visible([(k, 1)]), first);
    assert!(
        net.room
            .shadow()
            .latest_words(other, health().id())
            .is_none()
    );
    // An explicit send of unchanged state uses a full record. Exercise a real
    // delta, then restore the value before recovering the lost baseline.
    net.world.entity_mut(e).insert(Health { value: 11 });
    net.publish(2, &[(k, e)], budget).unwrap();
    let (bytes, delta) = encode(&peer, &net.room, k, health().id());
    assert!(!delta.is_full);
    assert!(
        bytes.len()
            + reelback_core::wire_tags::COMPACT_STATE_RECORD_MAX_PREFIX_BYTES
            + reelback_core::wire_tags::STATE_BATCH_HEADER_BYTES
            <= budget
    );
    peer.on_baseline_missing(k, health().id());
    net.world.entity_mut(e).insert(Health { value: 10 });
    net.publish(3, &[(k, e)], budget).unwrap();
    assert!(encode(&peer, &net.room, k, health().id()).1.is_full);
    let recovery = net.visible([(k, 1)]);
    assert_eq!(
        apply(&mut net.client, &mut world, &recovery).unwrap(),
        ProjectionChanges::default()
    );
    assert_eq!(net.client.tick(), Some(CompletedTick(3)));
}

#[test]
fn client_summary_compares_with_current_view_including_generation_changes() {
    let mut net = Pair::new(health_registry(), false);
    let mut world = World::new();
    let a = net.world.spawn(Health { value: 10 }).id();
    let b = net.world.spawn(Health { value: 20 }).id();
    let k = key(8, 1);
    let temp = key(9, 1);
    let replacement = key(8, 2);
    let first = net.cut(1, &[(k, a)]);
    assert_eq!(
        apply(&mut net.client, &mut world, &first).unwrap().spawned,
        [k]
    );
    net.world.entity_mut(a).insert(Health { value: 11 });
    let second = net.cut(2, &[(temp, b), (k, a)]);
    let changes = apply(&mut net.client, &mut world, &second).unwrap();
    assert_eq!(changes.spawned, [temp]);
    assert_eq!(changes.updated, [k]);
    assert_eq!(
        net.client.iter().map(|(k, _)| k).collect::<Vec<_>>(),
        [k, temp]
    );
    net.world.entity_mut(a).insert(Health { value: 10 });
    let third = net.cut(3, &[(k, a)]);
    assert_eq!(third.entries[0].words, first.entries[0].words);
    assert_eq!(
        apply(&mut net.client, &mut world, &third).unwrap(),
        ProjectionChanges {
            spawned: vec![],
            updated: vec![k],
            despawned: vec![temp]
        }
    );
    let fourth = net.cut(4, &[(replacement, a)]);
    assert_eq!(
        apply(&mut net.client, &mut world, &fourth).unwrap(),
        ProjectionChanges {
            spawned: vec![replacement],
            updated: vec![],
            despawned: vec![k]
        }
    );
    assert!(net.client.entity(k).is_none());
}

#[test]
fn quarantine_preserves_reentry_and_reclaims_only_strictly_behind_commit() {
    let mut net = Pair::new(health_registry(), true);
    let mut world = World::new();
    let e = net.world.spawn(Health { value: 10 }).id();
    let k = key(8, 1);
    let first = net.cut(1, &[(k, e)]);
    apply(&mut net.client, &mut world, &first).unwrap();
    let local = net.client.entity(k).unwrap();
    for tick in [2, 4] {
        net.publish(tick, &[(k, e)], 4096).unwrap();
        let exit = net.visible([]);
        assert_eq!(
            apply(&mut net.client, &mut world, &exit).unwrap().despawned,
            [k]
        );
        assert!(world.get::<QuarantinedReplica>(local).is_some());
        assert!(net.client.entity(k).is_none());
        assert!(
            net.client
                .reclaim(&mut world, CompletedTick(tick))
                .unwrap()
                .is_empty()
        );
        if tick == 2 {
            net.publish(3, &[(k, e)], 4096).unwrap();
            let stale = net.visible([(k, 1)]);
            assert!(apply(&mut net.client, &mut world, &stale).is_err());
            let reentry = net.visible([(k, 2)]);
            apply(&mut net.client, &mut world, &reentry).unwrap();
            assert_eq!(net.client.entity(k), Some(local));
            assert!(world.get::<QuarantinedReplica>(local).is_none());
            assert!(
                net.client
                    .reclaim(&mut world, CompletedTick(3))
                    .unwrap()
                    .is_empty()
            );
        }
    }
    assert_eq!(
        net.client.reclaim(&mut world, CompletedTick(5)).unwrap(),
        [k]
    );
    assert!(world.get_entity(local).is_err());
}
#[test]
fn prepared_packets_match_individual_encodings_across_interest_and_ack_baselines() {
    use reelback_core::{SpatialGridConfig, SpatialGridInterest, SpatialPos};
    let mut shared = Pair::new(registry(), false);
    let mut grid = SpatialGridInterest::new(SpatialGridConfig {
        cell_size: 4,
        max_entities: 3,
        max_query_cells: 64,
    })
    .unwrap();
    let mut actors = vec![];
    for id in (1..=3).rev() {
        let k = key(id, 1);
        grid.upsert_entity(k, SpatialPos::xz(id as i64, 0)).unwrap();
        let e = shared
            .world
            .spawn((
                Health { value: 100 },
                Position {
                    x: id as f32,
                    y: -0.,
                },
            ))
            .id();
        actors.push((k, e));
    }
    let mut peers: Vec<_> = (1..=16)
        .map(|id| {
            (
                PeerReplicationState::new(PeerId(id)),
                PeerReplicationState::new(PeerId(id)),
                ServerRoom::new(shared.registry.table().clone(), Default::default()),
            )
        })
        .collect();
    for tick in 1..=4 {
        shared.world.get_mut::<Health>(actors[1].1).unwrap().value -= 1;
        shared.publish(tick, &actors, 4096).unwrap();
        for (prepared, independent, room) in &mut peers {
            let peer = prepared.peer().0;
            let radius = ((u64::from(peer) + tick) % 4) as i64;
            let mut hits = vec![];
            grid.query_radius_into(SpatialPos::default(), radius, &mut hits)
                .unwrap();
            let cut = shared.visible(hits.iter().map(|&(k, _)| (k, 1)));
            assert_eq!(cut.members.len(), radius as usize);
            for &(k, _) in &actors {
                let x = k.network_id.get() as u32;
                let words = [1, if x == 2 { 100 - tick as u32 } else { 100 }];
                room.upsert_component(k, health().id(), CompletedTick(tick), &words, false)
                    .unwrap();
                room.upsert_component(
                    k,
                    position().id(),
                    CompletedTick(tick),
                    &[1, (x as f32).to_bits(), 0],
                    false,
                )
                .unwrap();
                if !cut.members.contains(&k) {
                    prepared.clear_entity(k);
                    independent.clear_entity(k);
                    continue;
                }
                for component in [health().id(), position().id()] {
                    let (a, ma) = encode(prepared, &shared.room, k, component);
                    let (b, mb) = encode(independent, room, k, component);
                    assert_eq!(a, b);
                    assert_eq!(ma.is_full, mb.is_full);
                    let ba = prepared.record_sent_batch(vec![ma]).unwrap();
                    let bb = independent.record_sent_batch(vec![mb]).unwrap();
                    if tick == 1 || peer.is_multiple_of(2) {
                        assert_eq!(
                            prepared.on_state_ack(ba, 1),
                            independent.on_state_ack(bb, 1)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn correction_keeps_unaffected_predictions_and_local_children() {
    use nara_ecs::ChildOf;
    use nara_scene_data::spatial::Transform;
    let mut net = Pair::new(registry(), false);
    let mut world = World::new();
    let k = key(1, 1);
    let sibling = key(2, 1);
    let a = net.world.spawn(Position { x: 1., y: 0. }).id();
    let b = net.world.spawn(Position { x: 0., y: 0. }).id();
    let rows = [(k, a), (sibling, b)];
    let first = net.cut(1, &rows);
    apply(&mut net.client, &mut world, &first).unwrap();
    let parent = net.client.entity(k).unwrap();
    let other = net.client.entity(sibling).unwrap();
    world.entity_mut(other).insert(Health { value: 9 });
    world
        .entity_mut(parent)
        .insert(Transform::from_xy(100., 0.));
    let cosmetic = world
        .spawn((
            ChildOf(parent),
            Health { value: 7 },
            Transform::from_xy(2., 0.),
        ))
        .id();
    net.world.entity_mut(a).insert(Position { x: 2., y: 0. });
    let second = net.cut(2, &rows);
    apply(&mut net.client, &mut world, &second).unwrap();
    assert_eq!(world.get::<Position>(parent).unwrap().x, 2.);
    assert_eq!(world.get::<Health>(other).unwrap().value, 9);
    let third = net.cut(3, &[(sibling, b)]);
    apply(&mut net.client, &mut world, &third).unwrap();
    assert_eq!(world.get::<Health>(cosmetic).unwrap().value, 7);
    assert!(world.get::<ChildOf>(cosmetic).is_none());
    assert_eq!(
        world.get::<Transform>(cosmetic).unwrap().translation,
        nara_core::Vec3::X * 102.
    );
}
#[test]
fn split_cuts_wait_for_structure_and_reject_revision_conflicts_atomically() {
    let mut net = Pair::new(registry(), false);
    let mut world = World::new();
    let initial_entities = world.iter_entities().count();
    let k = key(8, 1);
    let e = net
        .world
        .spawn((Health { value: 10 }, Position { x: 1., y: 2. }))
        .id();
    let mut confirmed = ScopeEpochTracker::new();
    confirmed.advance_to(ScopeId::DEFAULT, 4);
    let barrier = net
        .source
        .settle_epoch(4, &[net.client.retirement_ack(&confirmed)])
        .unwrap();
    let mut first = net.published_cut(1, 4, &[(k, e)]);
    first.expected_parts = 2;
    let mut last = first.clone();
    last.entries = first.entries.split_off(1);
    last.part_index = 1;
    let mut epochs = ScopeEpochTracker::new();
    let parts = [last, first];
    assert!(net.client.apply(&mut world, &parts, &epochs).is_err());
    epochs.advance_to(ScopeId::DEFAULT, 4);
    assert!(net.client.apply(&mut world, &parts[1..], &epochs).is_err());
    assert_eq!(net.client.tick(), None);
    assert_eq!(world.iter_entities().count(), initial_entities);
    assert!(net.client.apply(&mut world, &parts, &epochs).is_err());
    net.client.settle_epoch(barrier, &epochs).unwrap();
    net.client.apply(&mut world, &parts, &epochs).unwrap();
    let local = net.client.entity(k).unwrap();
    let mut conflict = net.published_cut(2, 4, &[(k, e)]);
    conflict
        .entries
        .iter_mut()
        .find(|e| e.component == health().id())
        .unwrap()
        .words[1] = 11;
    assert!(net.client.apply(&mut world, &[conflict], &epochs).is_err());
    assert_eq!(world.get::<Health>(local).unwrap().value, 10);
    assert_eq!(net.client.tick(), Some(CompletedTick(1)));
}

#[test]
fn projection_must_represent_the_zero_removal_record() {
    static F: [FieldDesc; 2] = [
        PRESENT,
        FieldDesc::new(
            "cell",
            FieldKind::DyadicI64(reelback_core::wire::DyadicAxisConfig {
                frac_bits: 10,
                cell_bits: 18,
                cell_min: 1,
                cell_max: 10,
            }),
        ),
    ];
    let schema = ComponentSchema::new("test.NoRemoval", 1, &F).unwrap();
    let mut projections = EcsProjections::default();
    assert!(
        projections
            .bind::<Health>(schema, |_, _| Ok(()), |_| Ok(Health::default()))
            .is_err()
    );
    assert!(projections.table().schemas().is_empty());
}

#[test]
fn large_shadow_recovers_only_the_connection_visible_set() {
    let mut net = Pair::new(health_registry(), false);
    let rows: Vec<_> = (1..=4100)
        .map(|i| (key(i, 1), net.world.spawn(Health { value: i as u32 }).id()))
        .collect();
    net.source
        .publish(
            &net.world,
            &net.registry,
            &mut net.room,
            CompletedTick(1),
            rows,
            1200,
        )
        .unwrap();
    let visible = [(key(1, 1), 1), (key(4100, 1), 1)];
    let mut queue = nara_net::rooms::CutQueue::default();
    for (limit, count) in [(100, 2), (200, 1)] {
        let limits = reelback_core::PayloadLimits {
            max_reliable_message: limit,
            max_unreliable_payload: 0,
            preferred_bulk_chunk: 0,
            revision: 0,
        };
        let parts = net
            .source
            .recovery(&net.room, ScopeId::DEFAULT, 0, visible, limits)
            .unwrap();
        assert_eq!(parts.len(), count);
        for part in parts.into_iter().rev() {
            assert!(part.encode().unwrap().len() < limit);
            if count == 2 {
                queue.insert(part).unwrap();
            }
        }
    }
    let verified = queue
        .verified(
            CompletedTick(1),
            ScopeId::DEFAULT,
            &ScopeEpochTracker::new(),
        )
        .unwrap();
    assert_eq!(
        net.client
            .apply_verified(&mut World::new(), verified)
            .unwrap()
            .spawned
            .len(),
        2
    );
}

#[test]
fn settled_vacancies_cannot_replay_pre_epoch_inputs() {
    use nara_net::schema::ProjectionTick;
    let mut net = Pair::new(health_registry(), false);
    let mut world = World::new();
    let k = key(1, 1);
    let e = net.world.spawn(Health { value: 3 }).id();
    let mut stale = net.cut(1, &[(k, e)]);
    apply(&mut net.client, &mut world, &stale).unwrap();
    let empty = net.cut(2, &[]);
    apply(&mut net.client, &mut world, &empty).unwrap();
    let mut epochs = ScopeEpochTracker::new();
    let epoch = epochs.bump(ScopeId::DEFAULT);
    let scope = ScopeId::DEFAULT;
    assert!(net.source.cut(&net.room, scope, epoch, []).is_err());
    assert!(
        net.source
            .recovery(&net.room, scope, epoch, [], Default::default())
            .is_err()
    );
    let barrier = net
        .source
        .settle_epoch(epoch, &[net.client.retirement_ack(&epochs)])
        .unwrap();
    for stamp in [0, epoch] {
        assert!(net.source.cut(&net.room, scope, stamp, []).is_err());
        assert!(
            net.source
                .recovery(&net.room, scope, stamp, [], Default::default())
                .is_err()
        );
    }
    net.client.settle_epoch(barrier, &epochs).unwrap();
    stale.tick = CompletedTick(3);
    assert!(net.publish(3, &[(k, e)], 4096).is_err());
    assert!(net.client.apply(&mut world, &[stale], &epochs).is_err());
    assert_eq!(net.client.tick(), Some(CompletedTick(2)));
    net.source
        .publish(
            &net.world,
            &net.registry,
            &mut net.room,
            ProjectionTick {
                tick: CompletedTick(3),
                epoch,
            },
            [(k, e)],
            4096,
        )
        .unwrap();
    assert!(
        net.source
            .cut(&net.room, ScopeId::DEFAULT, 0, [(k, 1)])
            .is_err()
    );
    let current = net
        .source
        .cut(&net.room, ScopeId::DEFAULT, epoch, [(k, 1)])
        .unwrap();
    assert_eq!(
        net.client
            .apply(&mut world, &[current], &epochs)
            .unwrap()
            .spawned,
        [k]
    );
}

#[test]
fn settlement_cannot_forget_vacancies_created_in_the_same_epoch() {
    let mut net = Pair::new(health_registry(), false);
    let mut world = World::new();
    let k = key(7, 1);
    let e = net.world.spawn(Health { value: 3 }).id();
    let mut epochs = ScopeEpochTracker::new();
    let epoch = epochs.bump(ScopeId::DEFAULT);
    let barrier = net
        .source
        .settle_epoch(epoch, &[net.client.retirement_ack(&epochs)])
        .unwrap();
    net.client.settle_epoch(barrier, &epochs).unwrap();
    let mut part = net.published_cut(1, epoch, &[(k, e)]);
    net.client
        .apply(&mut world, std::slice::from_ref(&part), &epochs)
        .unwrap();
    let empty = net.published_cut(2, epoch, &[]);
    net.client.apply(&mut world, &[empty], &epochs).unwrap();
    assert!(net.client.settle_epoch(barrier, &epochs).is_err());
    part.tick = CompletedTick(3);
    assert!(net.client.apply(&mut world, &[part], &epochs).is_err());
    assert_eq!(net.client.tick(), Some(CompletedTick(2)));
    assert!(net.client.entity(k).is_none());
}

#[test]
fn shared_retirement_waits_for_delayed_replica_and_rollback_reclaim() {
    let mut net = Pair::new(health_registry(), false);
    let mut retained = ReplicaScope::new(net.registry.clone(), ScopeId::DEFAULT, true);
    let (mut fast, mut slow) = (World::new(), World::new());
    let k = key(9, 1);
    let e = net.world.spawn(Health { value: 7 }).id();
    let first = net.cut(1, &[(k, e)]);
    apply(&mut net.client, &mut fast, &first).unwrap();
    apply(&mut retained, &mut slow, &first).unwrap();
    let handle = retained.entity(k).unwrap();
    let exit = net.cut(2, &[]);
    apply(&mut net.client, &mut fast, &exit).unwrap();
    let mut epochs = ScopeEpochTracker::new();
    epochs.advance_to(ScopeId::DEFAULT, 9);
    let ack = net.client.retirement_ack(&epochs);
    assert!(
        net.source
            .settle_epoch(1, &[ack, retained.retirement_ack(&epochs)])
            .is_err()
    );
    apply(&mut retained, &mut slow, &exit).unwrap();
    assert!(
        retained
            .reclaim(&mut slow, CompletedTick(2))
            .unwrap()
            .is_empty()
    );
    assert!(slow.get::<QuarantinedReplica>(handle).is_some());
    assert!(
        net.source
            .settle_epoch(1, &[ack, retained.retirement_ack(&epochs)])
            .is_err()
    );
    assert!(net.publish(3, &[(k, e)], 4096).is_err());
    assert_eq!(retained.reclaim(&mut slow, CompletedTick(3)).unwrap(), [k]);
    let barrier = net
        .source
        .settle_epoch(1, &[ack, retained.retirement_ack(&epochs)])
        .unwrap();
    let next = net.published_cut(3, 1, &[(k, e)]);
    for (replica, world) in [(&mut net.client, &mut fast), (&mut retained, &mut slow)] {
        let verified =
            nara_net::rooms::VerifiedCut::verify(std::slice::from_ref(&next), &epochs).unwrap();
        assert!(replica.apply_verified(world, verified).is_err());
        assert_eq!(replica.tick(), Some(CompletedTick(2)));
        replica.settle_epoch(barrier, &epochs).unwrap();
        assert_eq!(
            replica.apply_verified(world, verified).unwrap().spawned,
            [k]
        );
    }
}
