use nara::{
    net::reelback::wire::{ComponentSchema, DyadicAxisConfig, FieldDesc, FieldKind, SchemaTable},
    prelude::*,
};

// Half-open cells [-16, 0) and [0, 16) cover both arena axes at 1/1024 precision.
const AXIS: DyadicAxisConfig = DyadicAxisConfig {
    frac_bits: 10,
    cell_bits: 14,
    cell_min: -1,
    cell_max: 0,
};
static FIELDS: [FieldDesc; 3] = [
    FieldDesc::new("x", FieldKind::DyadicI64(AXIS)),
    FieldDesc::new("y", FieldKind::DyadicI64(AXIS)),
    FieldDesc::new("angle", FieldKind::SimF32),
];

#[derive(Clone, Copy, Debug, Default, PartialEq)]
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
    pub fn schema_table() -> SchemaTable {
        let mut table = SchemaTable::new();
        let schema =
            ComponentSchema::new("arena.NetPose2d", 1, &FIELDS).expect("static arena schema");
        table.register(schema).expect("unique arena component");
        table
    }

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
        reelback::wire::{
            BudgetTracker, ComponentId, DecodeBudget, StateEncoding, ViewMask, decode_sim_f32,
            encode_sim_f32, q_abs_from_f64, q_abs_to_f64,
        },
        reelback_core::{
            DecodedRecord, DecodedRecordAction, EntityKey, MtuStateDatagramPacker, PackRequest,
            PeerId, PeerReplicationState, PriorityAccumulator, PriorityCandidate,
            RecordApplyOutcome, SendPolicy, ShadowTable, StateBatchDecodeScratch, StateBatchSink,
            decode_compact_state_batch_datagram,
        },
        timeline::nara_tick_as_completed_tick,
    };
    struct Poses(Vec<(EntityKey, NetPose2d)>);
    impl StateBatchSink for Poses {
        fn load_baseline(
            &mut self,
            _: EntityKey,
            _: ComponentId,
            _: u64,
            _: &mut Vec<u32>,
        ) -> bool {
            false
        }
        fn on_record(&mut self, record: DecodedRecord<'_>) -> RecordApplyOutcome {
            assert_eq!(
                record.action,
                DecodedRecordAction::Applied(StateEncoding::Full)
            );
            assert_eq!(record.tick, nara_tick_as_completed_tick(113).unwrap());
            assert_eq!(record.spawn_gen, 1);
            assert_eq!(record.view, ViewMask::PUBLIC);
            let words = record.decoded_words;
            let axis = |i: usize| {
                let q = i64::from(words[i]) | (i64::from(words[i + 1]) << 32);
                q_abs_to_f64(q, AXIS.frac_bits).unwrap() as f32
            };
            self.0.push((
                record.entity,
                NetPose2d {
                    translation: Vec2::new(axis(0), axis(2)),
                    angle: decode_sim_f32(words[4]).unwrap(),
                },
            ));
            RecordApplyOutcome::Applied
        }
    }

    let native = Transform::from_xyz(12.0, -7.0, 19.0)
        .with_rotation_z(0.75)
        .with_scale(Vec3::new(-2.0, 3.0, 4.0));
    let pose = NetPose2d::from(native);
    let table = NetPose2d::schema_table();
    let schema = &table.schemas()[0];
    let component = schema.id();
    let full_bytes = schema.max_full_bits().div_ceil(8) as usize;
    assert_eq!(full_bytes, 8);
    assert!(full_bytes < native.encode_postcard().unwrap().len());
    let tick = nara_tick_as_completed_tick(113).unwrap();
    let mut shadow = ShadowTable::new();
    let mut candidates = Vec::new();
    for id in 1..=2 {
        let entity = EntityKey::try_from_raw(id, 1).unwrap();
        let x = q_abs_from_f64(f64::from(pose.translation.x), AXIS.frac_bits).unwrap();
        let y = q_abs_from_f64(f64::from(pose.translation.y), AXIS.frac_bits).unwrap();
        let words = [
            x as u32,
            (x >> 32) as u32,
            y as u32,
            (y >> 32) as u32,
            encode_sim_f32(pose.angle).unwrap(),
        ];
        shadow
            .upsert(&table, entity, component, tick, &words, false)
            .unwrap();
        candidates.push(PriorityCandidate {
            entity,
            component,
            view: ViewMask::PUBLIC,
            base_relevance: 1,
            spawn_gen: 1,
        });
    }
    let mut packet = [0; 1200];
    let mut packer = MtuStateDatagramPacker::new();
    let peer = PeerReplicationState::new(PeerId(1));
    let priority = PriorityAccumulator::new();
    let batch = packer
        .prepare(
            PackRequest {
                shadow: &shadow,
                schemas: &table,
                peer: &peer,
                priority: &priority,
                candidates: &candidates,
                tick,
                scoped: None,
                policy: &|_, _| SendPolicy::default(),
                pack_budget_bytes: packet.len(),
                mtu: packet.len(),
            },
            &mut packet,
        )
        .unwrap();
    assert_eq!(batch.record_count, 2);
    assert!(batch.bytes_written <= 1200);
    let mut poses = Poses(vec![]);
    let (header, applied) = decode_compact_state_batch_datagram(
        &table,
        &packet[..batch.bytes_written],
        &mut BudgetTracker::new(DecodeBudget::default()),
        &mut StateBatchDecodeScratch::with_capacity(5),
        |_| None,
        &mut poses,
    )
    .unwrap();
    assert_eq!(
        (header.tick, header.batch_id, applied),
        (tick, batch.batch_id, 0b11)
    );
    assert_eq!(poses.0.len(), 2);
    for candidate in candidates {
        assert!(poses.0.contains(&(candidate.entity, pose)));
    }
    let decoded = poses.0[0].1;
    let mut projected = Transform::from_xyz(0.0, 0.0, 31.0).with_scale(Vec3::new(2.0, -4.0, 6.0));
    decoded.apply_to(&mut projected);
    assert_eq!(projected.xy(), native.xy());
    assert!((projected.z_angle() - native.z_angle()).abs() < 1e-6);
    assert_eq!(projected.translation.z, 31.0);
    assert_eq!(projected.scale, Vec3::new(2.0, -4.0, 6.0));
}
