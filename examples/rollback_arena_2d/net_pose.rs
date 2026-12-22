use nara::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Schema)]
#[schema(id = "arena.NetPose2d", version = 1)]
pub struct NetPose2d {
    pub translation: Vec2,
    pub angle: f32,
}

impl From<Transform> for NetPose2d {
    fn from(transform: Transform) -> Self {
        Self {
            translation: transform.xy(),
            angle: transform.z_angle(),
        }
    }
}

impl NetPose2d {
    pub fn apply_to(self, transform: &mut Transform) {
        transform.set_xy(self.translation);
        transform.rotation = Quat::from_rotation_z(self.angle);
    }
}

impl From<NetPose2d> for Transform {
    fn from(pose: NetPose2d) -> Self {
        let mut transform = Transform::IDENTITY;
        pose.apply_to(&mut transform);
        transform
    }
}

#[test]
fn compact_pose_replication_stays_within_the_udp_budget_and_preserves_local_z_and_scale() {
    use nara::net::{
        NetDecodeLimits, NetEntityId, NetGeneration, NetMessage, NetPacket, NetSessionId, NetTick,
        codec::{decode_packet, encode_packet},
        replication::{NetEntityKey, NetEntitySnapshot, NetSnapshot, ReplicationRegistry},
    };

    let native = Transform::from_xyz(12.0, -7.0, 19.0)
        .with_rotation_z(0.75)
        .with_scale(Vec3::new(-2.0, 3.0, 4.0));
    let pose = NetPose2d::from(native);
    let mut registry = ReplicationRegistry::default();
    registry.register::<NetPose2d>().unwrap();
    let payload = registry.encode(&pose).unwrap();
    assert_eq!(payload.bytes.len(), 3 * size_of::<f32>());
    assert!(payload.bytes.len() < native.encode_postcard().unwrap().len());
    let limits = NetDecodeLimits {
        max_packet_bytes: 1200,
        ..Default::default()
    };
    let packet = NetPacket {
        session_id: NetSessionId(1),
        message: NetMessage::Snapshot(NetSnapshot {
            server_tick: NetTick(113),
            entities: (1..=2)
                .map(|index| NetEntitySnapshot {
                    entity: NetEntityKey {
                        id: NetEntityId(index),
                        generation: NetGeneration(1),
                    },
                    components: vec![payload.clone()],
                })
                .collect(),
        }),
    };
    let bytes = encode_packet(&packet, &limits).unwrap();
    assert!(bytes.len() <= 1200);
    assert_eq!(decode_packet(&bytes, &limits).unwrap(), packet);
    let decoded = registry.decode::<NetPose2d>(&payload, &limits).unwrap();
    assert_eq!(decoded, pose);
    let mut projected = Transform::from_xyz(0.0, 0.0, 31.0).with_scale(Vec3::new(2.0, -4.0, 6.0));
    decoded.apply_to(&mut projected);
    assert_eq!(projected.xy(), native.xy());
    assert!((projected.z_angle() - native.z_angle()).abs() < 1e-6);
    assert_eq!(projected.translation.z, 31.0);
    assert_eq!(projected.scale, Vec3::new(2.0, -4.0, 6.0));
}
