use super::*;
use nara_reflect::{PostcardLimits, PostcardReference, Schema};
#[cfg(feature = "scene-runtime")]
#[test]
fn scene_registry_restores_authored_cells_and_native_codec() {
    use nara_reflect::{ComponentRegistryPlugin, Schema};
    use nara_scene::{ScenePlugin, SceneRegistry};
    let mut app = nara_app::App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        ScenePlugin,
        GridMap3dPlugin,
    ))
    .unwrap();
    let schema = GridMap3d::type_schema().unwrap();
    assert_eq!(schema.id().as_str(), "nara.GridMap3d");
    assert!(
        nara_reflect::component_registry(app.world())
            .unwrap()
            .get(GridMap3d::COMPONENT_ID)
            .is_some()
    );
    let ops = app
        .world()
        .resource::<SceneRegistry>()
        .schema_properties(schema.id())
        .unwrap();
    let mut map = grid();
    put(&mut map, &[P::new(-1, 0, 1), P::new(3, 2, 0)], 3);
    let encoded = map.encode_component().unwrap();
    ops.validate_candidate(&encoded).unwrap();
    let decoded = GridMap3d::decode_postcard(&map.encode_postcard().unwrap()).unwrap();
    assert_eq!(
        decoded.cells().collect::<Vec<_>>(),
        map.cells().collect::<Vec<_>>()
    );
    assert_eq!(decoded.palette(), map.palette());
    let entity = app.world_mut().unwrap().spawn(map).id();
    let restore = ops.capture_restore(app.world(), entity).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).remove::<GridMap3d>();
    restore(world);
    let restored = world.get::<GridMap3d>(entity).unwrap();
    assert_eq!(restored.encode_component().unwrap(), encoded);
    assert_eq!(
        restored.chunk_authored_digest(C::default()),
        decoded.chunk_authored_digest(C::default())
    );
}

#[test]
fn million_cells_default_budget() {
    assert_eq!(GridMap3d::type_schema().unwrap().version().get(), 2);
    let mut m = grid();
    for i in 0..256 {
        let a = P::new(16 * (i - 128), 0, 0);
        GridMap3dPatch::new()
            .fill_box(&m, a, a.checked_add([15; 3]).unwrap(), value(1))
            .unwrap()
            .apply(&mut m)
            .unwrap();
    }
    let bytes = m
        .encode_postcard_with_limits(PostcardLimits::default())
        .unwrap();
    assert!(bytes.len() < 4_300_000);
    let decoded =
        GridMap3d::decode_postcard_with_limits(&bytes, PostcardLimits::default()).unwrap();
    assert_eq!(decoded.occupied_chunks().count(), 256);
    for c in m.occupied_chunks() {
        let ch = decoded.chunk(c).unwrap();
        assert_eq!(ch.occupied_count, 4096);
        assert_eq!(ch.occupancy(), &[u64::MAX; 64]);
        assert_eq!(ch.cells(), m.chunk(c).unwrap().cells())
    }
    assert_eq!(decoded.encode_postcard().unwrap(), bytes);
}
#[test]
fn all_references_and_bad_followers() {
    let mut m = grid();
    let mat = nara_asset::AssetProductRef::primary(
        "0193f100-9999-7000-8000-000000000077".parse().unwrap(),
    );
    let mesh = nara_asset::AssetProductRef::primary(
        "0193f100-9999-7000-8000-000000000088".parse().unwrap(),
    );
    let mut e = GridPaletteEntry::new(pid(10), "kit", Solid);
    e.visual = VisualRepr::KitMesh {
        mesh,
        pivot_offset: Vec3::ONE,
        visual_bounds_overshoot: Vec3::ZERO,
        double_sided: true,
    };
    m.insert_palette_entry(e).unwrap();
    m.bind_material(GridMaterialBinding {
        slot: GridMaterialSlotId(1),
        material: Some(mat),
        cast_shadow: true,
        vertex_alpha_as_ao: true,
    })
    .unwrap();
    GridMap3dPatch::new()
        .place_piece(&m, P::default(), value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let bytes = m.encode_postcard().unwrap();
    let decoded = GridMap3d::decode_postcard(&bytes).unwrap();
    let mut refs = vec![];
    decoded
        .visit_postcard_references(&mut |r| {
            if let PostcardReference::Asset { reference, .. } = r {
                refs.push(reference)
            }
        })
        .unwrap();
    assert_eq!(refs, [mat, mesh]);
    assert_eq!(m.palette(), decoded.palette());
    assert!(GridMap3d::decode_postcard(&bytes[..bytes.len() - 1]).is_err());
    let data = bytes.len() - CHUNK_VOLUME * 4;
    let follower = |dx| PackedCell::follower([dx, 0, 0], true).unwrap().raw();
    for (i, raw) in [
        (0, 0),
        (0, 0x10000),
        (0, 0x180008),
        (0, 77),
        (1, 0),
        (1, 1),
        (1, follower(1)),
        (1, follower(-2)),
        (1, 65535),
        (0, follower(1)),
        (3, follower(-3)),
        (1, follower(-1) ^ 0x80000000),
    ] {
        let mut bad = bytes.clone();
        let k = data + i * 4;
        bad[k..k + 4].copy_from_slice(&raw.to_le_bytes());
        assert!(GridMap3d::decode_postcard(&bad).is_err(), "{i} {raw}");
    }
}

#[test]
fn oversized_v2_chunk_rejected_even_with_complete_payload() {
    use nara_reflect::{Bytes, SchemaValue};
    let mut m = grid();
    put(&mut m, &[P::default()], 1);
    let mut encoded = m.encode_postcard().unwrap();
    let length = CHUNK_VOLUME * 4;
    let mut payload = Bytes(encoded[encoded.len() - length..].to_vec());
    let original = payload.encode_value_postcard().unwrap();
    assert!(encoded.ends_with(&original));
    encoded.truncate(encoded.len() - original.len());
    payload.0.push(0);
    encoded.extend(payload.encode_value_postcard().unwrap());
    assert!(GridMap3d::decode_postcard(&encoded).is_err());
}

#[test]
fn full_saves_require_all_suspended_pieces_and_preserve_the_live_stream() {
    use nara_reflect::ComponentCodecError;
    let mut map = grid();
    put(&mut map, &[P::new(-1, 0, 0), P::new(48, 0, 0)], 1);
    GridMap3dPatch::new()
        .place_piece(&map, P::new(15, 0, 0), value(8), Reject)
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let bytes = map.encode_postcard().unwrap();
    let expected = map.cells().collect::<Vec<_>>();
    let [a, b, c] = [0, 1, 3].map(|x| C::new(x, 0, 0));
    let mut groups = UnloadedChunkGroups::default();
    assert!(matches!(
        groups.sync(&mut map, &[vec![c], vec![a], vec![b]], &Default::default()),
        Err(E::ChunkPinned(_))
    ));
    assert_eq!(map.encode_postcard().unwrap(), bytes);
    groups
        .sync(&mut map, &[vec![a, b], vec![c]], &Default::default())
        .unwrap();
    assert!(map.has_unloaded_chunks());
    assert!(
        matches!(map.encode_postcard(), Err(ComponentCodecError::InvalidField { field, .. }) if field == "chunks")
    );
    assert!(
        matches!(map.encode_component(), Err(ComponentCodecError::InvalidField { field, .. }) if field == "chunks")
    );
    let complete = groups.materialize_complete_map(&map).unwrap();
    assert!(!complete.has_unloaded_chunks());
    let encoded = complete.encode_postcard().unwrap();
    assert_eq!(encoded, bytes);
    let decoded = GridMap3d::decode_postcard(&encoded).unwrap();
    assert_eq!(decoded.cells().collect::<Vec<_>>(), expected);
    assert_eq!(decoded.piece_spans().pins(b), 1);
    assert_eq!(map.cells().count(), 1);
    groups.sync(&mut map, &[], &[a, c].into()).unwrap();
    assert_eq!(map.encode_postcard().unwrap(), bytes);
}
