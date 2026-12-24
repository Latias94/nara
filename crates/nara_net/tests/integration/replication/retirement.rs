use nara_core::Vec3;
use nara_ecs::{ChildOf, World};
use nara_net::replication::{EcsClientReplicator, NetComponentPayload};
use nara_scene_data::spatial::{
    GlobalTransform, OriginExempt, RenderOrder2d, SpatialAffineOverride, Transform,
    effective_sub_order_2d, propagate_dirty_entities,
};

use super::*;

struct Replication {
    registry: Arc<ReplicationRegistry>,
    server: ServerReplicator,
    client: EcsClientReplicator,
}

impl Replication {
    fn new() -> Self {
        let mut registry = ReplicationRegistry::default();
        registry.register_ecs::<Health>().unwrap();
        #[cfg(feature = "spatial-replication-tests")]
        {
            registry.register_ecs::<Transform>().unwrap();
            registry.register_ecs::<RenderOrder2d>().unwrap();
            registry.register_ecs::<OriginExempt>().unwrap();
        }
        let registry = Arc::new(registry);
        let limits = NetDecodeLimits::default();
        let mut server = ServerReplicator::new(SESSION, registry.clone(), limits, history(4));
        let mut client = EcsClientReplicator::new(SESSION, registry.clone(), limits, history(4));
        server.connect(CLIENT, &client.handshake()).unwrap();
        client.accept_handshake(&server.handshake()).unwrap();
        Self {
            registry,
            server,
            client,
        }
    }

    fn packet(&mut self, tick: u64, rows: &[(u64, u32, u32)]) -> NetPacket {
        self.packet_with(tick, rows, &[])
    }

    fn packet_with(
        &mut self,
        tick: u64,
        rows: &[(u64, u32, u32)],
        extra: &[(u64, NetComponentPayload)],
    ) -> NetPacket {
        let rows: Vec<_> = rows
            .iter()
            .map(|&(id, generation, value)| {
                let mut components = vec![self.registry.encode(&Health { value }).unwrap()];
                components.extend(
                    extra
                        .iter()
                        .filter(|(owner, _)| *owner == id)
                        .map(|(_, payload)| payload.clone()),
                );
                ReplicationEntity {
                    state: NetEntitySnapshot {
                        entity: NetEntityKey {
                            id: NetEntityId(id),
                            generation: NetGeneration(generation),
                        },
                        components,
                    },
                    position: None,
                }
            })
            .collect();
        self.server
            .replicate(CLIENT, NetTick(tick), &rows, &InterestFilter::Always)
            .unwrap()
    }

    fn apply(&mut self, world: &mut World, packet: &NetPacket) {
        let ack = self.client.apply(world, packet).unwrap().ack;
        self.server.apply_ack(CLIENT, &ack).unwrap();
    }

    fn entity(&self, id: u64) -> nara_ecs::Entity {
        self.client.entities().get(NetEntityId(id)).unwrap().0
    }
}

#[test]
fn ecs_despawn_cascades_through_linked_children() {
    let mut world = World::new();
    let parent = world.spawn_empty().id();
    let relay = world.spawn(ChildOf(parent)).id();
    let grandchild = world.spawn((ChildOf(relay), Transform::IDENTITY)).id();
    assert!(world.despawn(parent));
    assert!(world.get_entity(relay).is_err());
    assert!(world.get_entity(grandchild).is_err());
}

#[test]
fn simultaneous_retirement_preserves_reflected_branches_and_surviving_replicas() {
    let mut net = Replication::new();
    let mut world = World::new();
    let packet = net.packet(1, &[(1, 1, 10), (2, 1, 20), (3, 1, 30)]);
    net.apply(&mut world, &packet);
    let [root, parent, survivor] = [1, 2, 3].map(|id| net.entity(id));
    world.entity_mut(root).insert((
        OriginExempt,
        Transform {
            scale: Vec3::new(-2.0, 3.0, 4.0),
            ..Transform::from_xyz(90.0, 10.0, 7.0)
        },
        RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        },
    ));
    world.entity_mut(parent).insert((
        ChildOf(root),
        Transform::from_xyz(3.0, 1.0, 2.0),
        RenderOrder2d {
            sub_order: 0.75,
            ..Default::default()
        },
    ));
    let order = RenderOrder2d {
        layer: 3,
        sub_order: 5.0,
        y_sort_offset: Some(0.25),
        sort_group: Some(7),
    };
    world.entity_mut(survivor).insert((
        ChildOf(parent),
        Transform::from_xyz(99.0, 99.0, 99.0),
        SpatialAffineOverride(Transform::from_xyz(2.0, 9.0, 1.0).affine().as_daffine3()),
        order,
    ));
    let relay = world.spawn(ChildOf(root)).id();
    let grandchild = world
        .spawn((ChildOf(relay), Transform::from_xy(12.0, 0.0)))
        .id();
    propagate_dirty_entities(&mut world, &[root]).unwrap();
    let expected_survivor = world.get::<GlobalTransform>(survivor).unwrap().affine();
    let expected_grandchild = *world.get::<GlobalTransform>(grandchild).unwrap();
    world.entity_mut(survivor).insert(GlobalTransform::IDENTITY);

    let packet = net.packet(2, &[(1, 2, 11), (3, 1, 31)]);
    net.apply(&mut world, &packet);
    assert!(world.get_entity(root).is_err());
    assert!(world.get_entity(parent).is_err());
    let replacement = net.client.entities().get(NetEntityId(1)).unwrap();
    assert_ne!(replacement.0, root);
    assert_eq!(replacement.1, NetGeneration(2));
    assert_eq!(
        net.client.entities().get(NetEntityId(3)),
        Some((survivor, NetGeneration(1)))
    );
    assert!(net.client.entities().get(NetEntityId(2)).is_none());
    assert!(net.client.entities().key(root).is_none());
    assert!(net.client.entities().key(parent).is_none());
    for entity in [relay, survivor] {
        assert!(world.get::<ChildOf>(entity).is_none());
        assert!(world.get::<OriginExempt>(entity).is_some());
    }
    assert_eq!(world.get::<ChildOf>(grandchild).unwrap().parent(), relay);
    assert!(world.get::<SpatialAffineOverride>(survivor).is_none());

    let packet = net.packet(3, &[(1, 2, 11), (3, 1, 32)]);
    net.apply(&mut world, &packet);
    assert_eq!(world.get::<Health>(survivor).unwrap().value, 32);
    assert!(world.get::<OriginExempt>(survivor).is_some());
    let promoted = world.get::<Transform>(survivor).unwrap().affine();
    assert!(promoted.abs_diff_eq(expected_survivor, 1e-5));
    assert!(promoted.matrix3.determinant() < 0.0);
    assert_eq!(
        *world.get::<RenderOrder2d>(survivor).unwrap(),
        RenderOrder2d {
            sub_order: 7.0,
            ..order
        }
    );
    propagate_dirty_entities(&mut world, &[relay, survivor]).unwrap();
    assert_eq!(
        *world.get::<GlobalTransform>(grandchild).unwrap(),
        expected_grandchild
    );
    assert_eq!(effective_sub_order_2d(&world, grandchild), 1.25);
}

#[test]
fn order_only_relay_inherits_depth_when_retired_parent_has_no_pose() {
    let mut net = Replication::new();
    let mut world = World::new();
    let packet = net.packet(1, &[(1, 1, 10)]);
    net.apply(&mut world, &packet);
    let parent = net.entity(1);
    world.entity_mut(parent).insert(RenderOrder2d {
        sub_order: 12.0,
        ..Default::default()
    });
    let relay = world.spawn(ChildOf(parent)).id();
    let grandchild = world
        .spawn((
            ChildOf(relay),
            RenderOrder2d {
                sub_order: -2.0,
                ..Default::default()
            },
        ))
        .id();
    let packet = net.packet(2, &[]);
    net.apply(&mut world, &packet);
    assert!(world.get::<ChildOf>(relay).is_none());
    assert!(world.get::<Transform>(relay).is_none());
    assert_eq!(world.get::<RenderOrder2d>(relay).unwrap().sub_order, 12.0);
    assert_eq!(world.get::<ChildOf>(grandchild).unwrap().parent(), relay);
    propagate_dirty_entities(&mut world, &[relay]).unwrap();
    assert_eq!(effective_sub_order_2d(&world, grandchild), 10.0);
}

#[test]
fn sheared_promotion_leaves_world_and_packet_baseline_unchanged() {
    let mut net = Replication::new();
    let mut world = World::new();
    let packet = net.packet(1, &[(1, 1, 10), (2, 1, 20)]);
    net.apply(&mut world, &packet);
    let [parent, survivor] = [1, 2].map(|id| net.entity(id));
    let map = net.client.entities().iter().collect::<Vec<_>>();
    world.entity_mut(parent).insert(Transform {
        scale: Vec3::new(2.0, 1.0, 1.0),
        ..Transform::IDENTITY
    });
    let valid = world
        .spawn((ChildOf(parent), Transform::from_xy(4.0, 0.0)))
        .id();
    let local = Transform::from_xy(4.0, 0.0).with_rotation_z(0.7);
    let invalid = world.spawn((ChildOf(parent), local)).id();
    let packet = net.packet(2, &[(2, 1, 21)]);
    assert!(
        matches!(&packet.message, NetMessage::Delta(delta) if delta.baseline_tick == NetTick(1))
    );
    assert!(
        matches!(net.client.apply(&mut world, &packet), Err(NetError::ReplicaPromotion { entity, .. }) if entity == invalid)
    );
    assert_eq!(net.client.entities().iter().collect::<Vec<_>>(), map);
    assert_eq!(net.client.server_tick(), Some(NetTick(1)));
    assert_eq!(world.get::<Health>(survivor).unwrap().value, 20);
    assert_eq!(world.get::<ChildOf>(valid).unwrap().parent(), parent);
    assert_eq!(world.get::<ChildOf>(invalid).unwrap().parent(), parent);
    assert_eq!(*world.get::<Transform>(invalid).unwrap(), local);
    assert_eq!(
        *world.get::<Transform>(valid).unwrap(),
        Transform::from_xy(4.0, 0.0)
    );

    world
        .entity_mut(invalid)
        .insert(Transform::from_xy(4.0, 0.0));
    net.apply(&mut world, &packet);
    assert_eq!(net.client.server_tick(), Some(NetTick(2)));
    assert_eq!(world.get::<Health>(survivor).unwrap().value, 21);
    for entity in [valid, invalid] {
        assert!(world.get::<ChildOf>(entity).is_none());
        assert_eq!(world.get::<Transform>(entity).unwrap().translation.x, 8.0);
    }
}

#[test]
fn promotion_rejects_low_bits_hidden_by_the_published_affine() {
    let mut net = Replication::new();
    let mut world = World::new();
    let packet = net.packet(1, &[(1, 1, 10)]);
    net.apply(&mut world, &packet);
    let parent = net.entity(1);
    let local = Transform::from_xyz(16_777_216.0, 0.0, 0.0);
    let mut exact = local.affine().as_daffine3();
    exact.translation.x += 0.25;
    let child = world
        .spawn((ChildOf(parent), local, SpatialAffineOverride(exact)))
        .id();
    propagate_dirty_entities(&mut world, &[parent]).unwrap();
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        local.translation
    );
    let packet = net.packet(2, &[]);
    assert!(
        matches!(net.client.apply(&mut world, &packet), Err(NetError::ReplicaPromotion { entity, .. }) if entity == child)
    );
    assert_eq!(net.client.server_tick(), Some(NetTick(1)));
    assert_eq!(net.entity(1), parent);
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), parent);
    assert_eq!(world.get::<SpatialAffineOverride>(child).unwrap().0, exact);
    world
        .entity_mut(child)
        .insert(SpatialAffineOverride(local.affine().as_daffine3()));
    net.apply(&mut world, &packet);
    assert!(world.get::<ChildOf>(child).is_none());
    assert_eq!(world.get::<Transform>(child), Some(&local));
}

#[cfg(feature = "spatial-replication-tests")]
#[test]
fn same_packet_exemption_under_a_promoted_movable_ancestor_is_atomic() {
    let mut net = Replication::new();
    let mut world = World::new();
    let packet = net.packet(1, &[(1, 1, 10), (2, 1, 20)]);
    net.apply(&mut world, &packet);
    let [parent, survivor] = [1, 2].map(|id| net.entity(id));
    world
        .entity_mut(parent)
        .insert(Transform::from_xy(10.0, 0.0));
    let attachment = world
        .spawn((ChildOf(parent), Transform::from_xy(1.0, 0.0)))
        .id();
    world.entity_mut(survivor).insert(ChildOf(attachment));
    let exemption = net.registry.encode(&OriginExempt).unwrap();
    let packet = net.packet_with(2, &[(2, 1, 21)], &[(2, exemption)]);
    let map = net.client.entities().iter().collect::<Vec<_>>();
    assert!(
        matches!(net.client.apply(&mut world, &packet), Err(NetError::ReplicaPromotion { entity, .. }) if entity == survivor)
    );
    assert_eq!(net.client.server_tick(), Some(NetTick(1)));
    assert_eq!(net.client.entities().iter().collect::<Vec<_>>(), map);
    assert_eq!(world.get::<Health>(survivor).unwrap().value, 20);
    assert!(world.get::<OriginExempt>(survivor).is_none());
    assert_eq!(world.get::<ChildOf>(attachment).unwrap().parent(), parent);
    assert_eq!(world.get::<ChildOf>(survivor).unwrap().parent(), attachment);
    world.entity_mut(survivor).remove::<ChildOf>();
    net.apply(&mut world, &packet);
    assert_eq!(
        world.get::<Transform>(attachment).unwrap().translation.x,
        11.0
    );
    assert!(world.get::<OriginExempt>(survivor).is_some());
    assert_eq!(world.get::<Health>(survivor).unwrap().value, 21);
}

#[cfg(feature = "spatial-replication-tests")]
#[test]
fn removing_a_movable_ancestor_transform_allows_same_packet_exemption() {
    let mut net = Replication::new();
    let mut world = World::new();
    let local = net.registry.encode(&Transform::IDENTITY).unwrap();
    let packet = net.packet_with(1, &[(1, 1, 10), (2, 1, 20)], &[(1, local)]);
    net.apply(&mut world, &packet);
    let [parent, child] = [1, 2].map(|id| net.entity(id));
    world.entity_mut(child).insert(ChildOf(parent));
    let exemption = net.registry.encode(&OriginExempt).unwrap();
    let packet = net.packet_with(2, &[(1, 1, 10), (2, 1, 20)], &[(2, exemption)]);
    net.apply(&mut world, &packet);
    assert!(world.get::<Transform>(parent).is_none());
    assert!(world.get::<OriginExempt>(child).is_some());
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), parent);
}
