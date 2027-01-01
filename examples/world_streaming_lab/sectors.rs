//! Runtime-only NSCN v1 with one Transform column, validated before mounting in memory.
use super::*;
use nara::asset::{
    RuntimeAssetMode, RuntimeAssetSource, cooked::NpakEntryKind, source::asset_id_path,
};
use nara::scene::{PersistentPlacementId, RegionId, WorldPartitionBounds3d};
use nara_core::EntityUuid;
use nara_core::vfs::MemoryAssetSource;
use nara_reflect::Schema;

pub const HOME: usize = 4;
pub const EAST: usize = 5;
pub const DECK: usize = 0;
pub const PAD: usize = 1;
pub const SOLAR: usize = 2;
pub const TOWER: usize = 3;
pub const CACHE: usize = 4;
pub const SIGNAL: usize = 5;
pub const ROVER: usize = 6;
pub const DRONE: usize = 7;
pub const WING: Vec3 = Vec3::new(5.4, 2.4, 1.3);

pub fn region(i: usize) -> RegionId {
    let id = 0x0193f900_118b_7000_8000_000000000000u128 | i as u128;
    let scene = nara_core::AssetId::try_from_bytes(id.to_be_bytes()).unwrap();
    RegionId::new(scene, [i as i32 % 3 - 1, 0, i as i32 / 3 - 1])
}
pub fn center(i: usize) -> Vec3 {
    let r = region(i);
    Vec3::new(r.x as f32, 0., r.z as f32) * 20.
}
pub fn sector(p: Vec3) -> usize {
    let axis = |v: f32| ((v + 30.) / 20.).floor().clamp(0., 2.) as usize;
    axis(p.x) + 3 * axis(p.z)
}
pub fn uuid(i: usize, slot: usize) -> EntityUuid {
    let id = 0x0193f900_118b_7001_8000_000000000000u128 | ((i as u128) << 8) | slot as u128;
    EntityUuid::try_from_bytes(id.to_be_bytes()).unwrap()
}
pub fn unit(slot: usize) -> PersistentPlacementId {
    PersistentPlacementId::new(region(HOME), uuid(HOME, slot))
}

pub fn proxy(i: usize) -> nara_core::AssetId {
    region(i + 16).scene
}

fn encode(i: usize, distant: bool) -> DemoResult<Vec<u8>> {
    let mirror = if i.is_multiple_of(3) { -1. } else { 1. };
    let layout = [
        Vec3::ZERO,
        Vec3::new(-5.6 * mirror, 0., 4.7),
        Vec3::new(5.8 * mirror, 0., -5.9),
        Vec3::new(-6.3 * mirror, 0., -5.8),
        Vec3::new(6.8 * mirror, 0., 5.8),
        Vec3::new(0., 0., -5.9),
        Vec3::ZERO,
        WING,
    ];
    let count = if distant {
        1
    } else if i == HOME {
        layout.len()
    } else {
        ROVER
    };
    let mut rows = Vec::new();
    for (index, offset) in layout.iter().take(count).enumerate() {
        let payload = Transform::from_translation(center(i) + *offset).encode_postcard()?;
        rows.extend((index as u32).to_le_bytes());
        rows.extend((payload.len() as u32).to_le_bytes());
        rows.extend(payload);
    }
    let schema = Transform::type_schema()?;
    let mut hash = blake3::Hasher::new();
    hash.update(b"nara.nscn.component-id.v1\0")
        .update(schema.id().as_str().as_bytes());
    let key = hash.finalize();
    let ty = &key.as_bytes()[..8];
    let abi = schema.postcard_schema_hash();
    let digest = blake3::Hasher::new()
        .update(b"nara.nscn.schema-set.v1\0")
        .update(ty)
        .update(abi.as_bytes())
        .finalize();
    let mut bytes = b"NSCN\x01\0\0\0".to_vec();
    bytes.extend((count as u32).to_le_bytes());
    bytes.extend(1u32.to_le_bytes());
    bytes.extend(&digest.as_bytes()[..16]);
    bytes.extend([0; 8]); // No immediate or deferred products.
    for slot in 0..count {
        bytes.extend(
            uuid(if distant { i + 16 } else { i }, slot)
                .as_uuid()
                .as_bytes(),
        );
        bytes.extend((-1i32).to_le_bytes());
    }
    bytes.extend(ty);
    bytes.extend(abi.as_bytes());
    bytes.extend((count as u32).to_le_bytes());
    bytes.extend((rows.len() as u32).to_le_bytes());
    bytes.extend(rows);
    bytes.extend([0; 8]); // Empty animation binding tables.
    assert_eq!(CookedScene::parse(&bytes)?.entity_count(), count);
    Ok(bytes)
}

pub fn source() -> DemoResult<RuntimeAssetSource> {
    let mut files = MemoryAssetSource::new();
    let mut kinds = Vec::new();
    for i in 0..9 {
        let id = region(i).scene;
        files.insert(&asset_id_path(id), encode(i, false)?)?;
        files.insert(&asset_id_path(proxy(i)), encode(i, true)?)?;
        kinds.push((proxy(i), NpakEntryKind::Scene));
        kinds.push((id, NpakEntryKind::Scene));
    }
    Ok(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        kinds,
    ))
}
pub fn grid() -> WorldPartitionGrid {
    WorldPartitionGrid {
        cell_size: 20.,
        load_radius: 10.6,
        unload_radius: 11.4,
        max_concurrent_preloads: 3,
        max_activations_per_frame: 1,
        cells: (0..9)
            .map(|i| {
                let r = region(i);
                let p = center(i);
                WorldPartitionCell {
                    coord: [r.x, 0, r.z],
                    scene: r.scene,
                    hlod_scene: Some(proxy(i)),
                    priority: i32::from(i == HOME),
                    bounds: WorldPartitionBounds3d::new(
                        (p - Vec3::splat(10.)).as_dvec3().to_array(),
                        (p + Vec3::splat(10.)).as_dvec3().to_array(),
                    ),
                }
            })
            .collect(),
    }
}
