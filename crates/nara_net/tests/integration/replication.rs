use nara_net::{
    NetError,
    rooms::AuthorityCutV1,
    schema::{HostManifest, InternedStringTable, NetMode},
};
use reelback::wire::{
    self, BitReader, BitWriter, BudgetTracker, ComponentId, ComponentSchema, FieldDesc, FieldKind,
    SchemaTable, StateEncoding, ViewMask,
};
use reelback_core::{
    CompletedTick, EntityKey, PeerId, PeerReplicationState, SentRecordMeta, ServerRoom,
};

#[cfg(feature = "ecs")]
mod ecs;
#[cfg(feature = "simnet")]
mod faults;
#[cfg(feature = "ecs")]
mod retirement;

fn key(id: u64, generation: u32) -> EntityKey {
    EntityKey::try_from_raw(id, generation).unwrap()
}
const PRESENT: FieldDesc = FieldDesc::new("present", FieldKind::Bool);
fn health() -> ComponentSchema {
    static FIELDS: [FieldDesc; 2] = [
        PRESENT,
        FieldDesc::new("value", FieldKind::BoundedU32 { min: 0, max: 65535 }).with_residual_bits(4),
    ];
    ComponentSchema::new("test.Health", 1, &FIELDS).unwrap()
}
fn manifest(table: &SchemaTable, dictionary: &InternedStringTable) -> HostManifest {
    HostManifest {
        mode: NetMode::Authoritative,
        fixed_dt_nanos: 16_666_667,
        seed: 42,
        input_layout_version: 1,
        max_seats: 2,
        schema_fingerprint: table.fingerprint(),
        content_digest: [2; 32],
        ai_nav_digest: [3; 32],
        dictionary_digest: dictionary.digest(),
        quantization_version: 1,
        physics_backend_tag: HostManifest::PHYSICS_BACKEND_NONE,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}
fn encode(
    peer: &PeerReplicationState,
    room: &ServerRoom,
    entity: EntityKey,
    id: ComponentId,
) -> (Vec<u8>, SentRecordMeta) {
    let mut buf = [0; 512];
    let mut writer = BitWriter::new(&mut buf);
    let (encoding, meta) = peer
        .encode_component_for_peer(
            room.shadow(),
            room.schemas(),
            entity,
            id,
            ViewMask::ALL,
            &mut writer,
        )
        .unwrap();
    assert_eq!(encoding == StateEncoding::Full, meta.is_full);
    let len = writer.finish().unwrap();
    (buf[..len].to_vec(), meta)
}
fn decode(table: &SchemaTable, id: ComponentId, bytes: &[u8], base: Option<&[u32]>) -> Vec<u32> {
    let mut reader = BitReader::new(bytes);
    let mut words = vec![0; table.get(id).unwrap().word_count()];
    reelback_core::decode_component_record(
        table,
        id,
        ViewMask::ALL,
        base.map(|words| (words, ViewMask::ALL)),
        &mut reader,
        &mut BudgetTracker::new(Default::default()),
        &mut words,
    )
    .unwrap();
    reader.finish().unwrap();
    words
}
#[test]
fn handshake_rejects_incompatible_schema_dictionary_and_version() {
    let mut table = SchemaTable::new();
    let mut dictionary = InternedStringTable::new(2, 256);
    let other = manifest(&table, &dictionary);
    table.register(health()).unwrap();
    let local = manifest(&table, &dictionary);
    assert!(local.verify_compatible(&other).is_err());
    assert!(other.verify_compatible(&local).is_err());
    let text = "a".repeat(256);
    let id = dictionary.intern(&text).unwrap();
    assert_eq!(dictionary.resolve(id).unwrap(), text);
    assert!(dictionary.intern("b").is_err());
    assert!(
        local
            .verify_compatible(&manifest(&table, &dictionary))
            .is_err()
    );
    let mut bytes = local.encode().unwrap();
    local
        .verify_compatible(&HostManifest::decode(&bytes).unwrap())
        .unwrap();
    bytes[3] = b'2';
    assert!(matches!(
        HostManifest::decode(&bytes),
        Err(NetError::ManifestMismatch(_))
    ));
    assert_eq!(wire::encode_sim_f32(-0.0), wire::encode_sim_f32(0.0));
    assert!(wire::encode_sim_f32(f32::NAN).is_err());
    assert!(wire::decode_sim_f32((-0.0f32).to_bits()).is_err());
}

#[test]
fn acknowledged_residuals_recover_after_eviction_and_ignore_delayed_acks() {
    let mut table = SchemaTable::new();
    let id = table.register(health()).unwrap();
    let mut room = ServerRoom::new(table, Default::default());
    let mut peer = PeerReplicationState::new(PeerId(7));
    let k = key(8, 1);
    let mut base = vec![];
    let mut full_size = 0;
    for tick in 1..=59 {
        let words = [1, 100 - tick as u32];
        room.upsert_component(k, id, CompletedTick(tick), &words, false)
            .unwrap();
        let (bytes, meta) = encode(&peer, &room, k, id);
        if tick == 1 || tick >= 25 {
            assert!(meta.is_full);
        } else {
            assert!(!meta.is_full);
        }
        if tick == 1 {
            full_size = bytes.len();
        }
        if tick == 2 {
            assert!(bytes.len() < full_size);
        }
        let decoded = decode(
            room.schemas(),
            id,
            &bytes,
            (!meta.is_full).then_some(base.as_slice()),
        );
        assert_eq!(decoded, words);
        let batch = peer.record_sent_batch(vec![meta]).unwrap();
        if tick == 1 || tick == 59 {
            assert_eq!(peer.on_state_ack(batch, 1), 1);
            assert_eq!(
                peer.baseline(k, id).unwrap().acked_tick,
                CompletedTick(tick)
            );
            base = decoded;
        }
    }
    let (_, late) = encode(&peer, &room, k, id);
    let batch = peer.record_sent_batch(vec![late]).unwrap();
    peer.on_baseline_missing(k, id);
    assert_eq!(peer.on_state_ack(batch, 1), 0);
    let (full, meta) = encode(&peer, &room, k, id);
    assert!(meta.is_full);
    assert_eq!(decode(room.schemas(), id, &full, None), [1, 41]);
    let batch = peer.record_sent_batch(vec![meta]).unwrap();
    peer.clear_entity(k);
    assert_eq!(peer.on_state_ack(batch, 1), 0);
    assert!(peer.baseline(k, id).is_none());
    assert!(encode(&peer, &room, k, id).1.is_full);
}

#[test]
fn reconnect_and_resync_require_fresh_client_baselines() {
    let mut table = SchemaTable::new();
    let id = table.register(health()).unwrap();
    let mut room = ServerRoom::new(table, Default::default());
    let k = key(8, 1);
    room.upsert_component(k, id, CompletedTick(100), &[1, 70], false)
        .unwrap();
    let mut old = PeerReplicationState::new(PeerId(7));
    let stale = old
        .record_sent_batch(vec![encode(&old, &room, k, id).1])
        .unwrap();
    let mut fresh = PeerReplicationState::new(PeerId(7));
    assert_eq!(fresh.on_state_ack(stale, 1), 0);
    for tick in 101..=104 {
        room.upsert_component(k, id, CompletedTick(tick), &[1, 171 - tick as u32], false)
            .unwrap();
        let (_, meta) = encode(&fresh, &room, k, id);
        assert_eq!(meta.is_full, tick != 103);
        let batch = fresh.record_sent_batch(vec![meta]).unwrap();
        match tick {
            102 => assert_eq!(fresh.on_state_ack(batch, 1), 1),
            103 => {
                fresh.on_baseline_missing(k, id);
                assert_eq!(fresh.on_state_ack(batch, 1), 0);
            }
            _ => {}
        }
    }
}

#[test]
fn recovery_reserves_fixed_width_ticks_across_size_boundaries() {
    use nara_net::rooms::AuthorityEntry;
    let k = key(8, 1);
    let mut cut = AuthorityCutV1 {
        scope: reelback_core::ScopeId::DEFAULT,
        tick: CompletedTick(1),
        required_structural_epoch: 0,
        part_index: 0,
        expected_parts: 1,
        members: vec![k],
        entries: vec![AuthorityEntry {
            entity: k,
            component: health().id(),
            spawn_gen: 1,
            revision: 1,
            view: ViewMask::ALL,
            words: vec![1, 30],
        }],
    };
    let size = cut.encode().unwrap().len();
    for t in [127, 128, 16_383, 16_384, u64::MAX - 1] {
        cut.tick = CompletedTick(t);
        let bytes = cut.encode().unwrap();
        assert_eq!(bytes.len(), size);
        assert_eq!(AuthorityCutV1::decode(&bytes).unwrap(), cut);
    }
    cut.tick = CompletedTick(u64::MAX);
    assert!(cut.encode().is_err());
}

#[cfg(feature = "verim")]
#[test]
fn quaternion_wire_quantization_is_canonical_and_bounded() {
    use nara_core::Quat;
    use wire::quant::verim_codec::{pack_quat62, unpack_quat62};
    let q = Quat::from_rotation_x(1.234) * Quat::from_rotation_y(2.2);
    let pack = |q: Quat| {
        let mut v = unpack_quat62(0).unwrap();
        (v.x, v.y, v.z, v.w) = (q.x, q.y, q.z, q.w);
        pack_quat62(v)
    };
    let bits = pack(q).unwrap();
    assert_eq!(bits, pack(-q).unwrap());
    let v = unpack_quat62(bits).unwrap();
    assert!(Quat::from_xyzw(v.x, v.y, v.z, v.w).dot(q).abs() > 0.999999);
    assert!(pack(Quat::from_array([0.; 4])).is_err());
    assert!(unpack_quat62(u64::MAX).is_err());
}
#[test]
fn wide_float_ranges_keep_exact_endpoints_and_reject_out_of_range_samples() {
    use nara_net::schema::{ScalarGrid, interpolate_scalar};
    let (min, max) = (-1e20_f32, 1.0_f32);
    static GRID: std::sync::LazyLock<ScalarGrid> =
        std::sync::LazyLock::new(|| ScalarGrid::new(-1e20, 1., 256).unwrap());
    let grid = &GRID;
    assert_eq!(grid.encode(min).unwrap(), 0);
    assert_eq!(grid.encode(max).unwrap(), 256);
    assert!(grid.encode(max.next_up()).is_err());
    assert!(grid.encode(min.next_down()).is_err());
    assert!(grid.encode(f32::NAN).is_err());
    assert_eq!(grid.decode(0).unwrap(), min);
    assert_eq!(grid.decode(256).unwrap(), max);
    assert!(grid.decode(257).is_err());
    static UNIT: std::sync::LazyLock<ScalarGrid> =
        std::sync::LazyLock::new(|| ScalarGrid::new(-1., 1., 256).unwrap());
    let unit = &UNIT;
    assert_ne!(grid.field("x"), unit.field("x"));
    assert_eq!(unit.decode(unit.encode(0.25).unwrap()).unwrap(), 0.25);
    assert!(unit.encode(1.01).is_err());
    assert_eq!(interpolate_scalar(-f64::MAX, f64::MAX, 0.5).unwrap(), 0.);
    let positions = [f64::from(min), f64::from(max)];
    assert_eq!(
        positions.map(|x| interpolate_scalar(x, 1., 1.).unwrap()),
        [1.; 2]
    );
    assert_eq!(
        interpolate_scalar(1., positions[0], 1.).unwrap(),
        positions[0]
    );
}

#[cfg(feature = "ecs")]
#[test]
fn presentation_sorts_duplicates_applies_delay_once_and_bounds_extrapolation() {
    use nara_net::presentation::{VisualEpoch, VisualSmoothing3d};
    use reelback_core::{InterpConfig, InterpTransformSample};
    let epoch = VisualEpoch {
        entity: key(8, 1),
        teleport_epoch: 0,
        resync_generation: 0,
    };
    let config = InterpConfig {
        ring_capacity: 3,
        interpolation_delay_ticks: 2,
        max_smoothing_distance_m: 50.,
        ..Default::default()
    };
    let mut track = VisualSmoothing3d::with_remote_config(epoch, config, 0.75).unwrap();
    for tick in [6, 2, 4, 5, 4] {
        assert!(track.push_remote(InterpTransformSample {
            tick: CompletedTick(tick),
            position_f64: [tick as f64 * 10.; 3],
            linear_velocity: [10.; 3],
            ..Default::default()
        }));
    }
    assert_eq!(track.remote(0, 0., 1.).unwrap().position_f64, [40.; 3]);
    for (tick, frac) in [(6, 0.99), (7, 0.), (7, 0.01), (7, 0.75), (8, 0.), (8, 0.5)] {
        let expected = (tick as f64 + f64::from(frac) - 2.) * 10.;
        assert!((track.remote(tick, frac, 1.).unwrap().position_f64[0] - expected).abs() < 1.0e-12);
    }
    assert_eq!(track.remote(900, 0., 1.).unwrap().position_f64, [67.5; 3]);
    assert!(track.remote(7, f32::NAN, 1.).is_none());
    track.snap(epoch);
    assert!(track.remote(7, 0., 1.).is_none());
    for (tick, x) in [(1, -1e20), (2, 1.)] {
        track.push_remote(InterpTransformSample {
            tick: CompletedTick(tick),
            position_f64: [x; 3],
            ..Default::default()
        });
    }
    assert_eq!(track.remote(3, 0., 1.).unwrap().position_f64, [-1e20; 3]);
    assert_eq!(track.remote(4, 0., 1.).unwrap().position_f64, [1.; 3]);
    assert_eq!(track.remote(5, 0., 1.).unwrap().position_f64, [1.; 3]);
}
