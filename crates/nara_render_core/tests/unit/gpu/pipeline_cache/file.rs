use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use super::*;

const PAYLOAD: &[u8] = b"opaque wgpu pipeline cache";

fn adapter_info() -> wgpu::AdapterInfo {
    wgpu::AdapterInfo {
        name: "Test adapter".into(),
        vendor: 1,
        device: 2,
        device_type: wgpu::DeviceType::Other,
        device_pci_bus_id: String::new(),
        driver: "Test driver".into(),
        driver_info: "Version 1".into(),
        backend: wgpu::Backend::Vulkan,
        subgroup_min_size: 32,
        subgroup_max_size: 32,
        transient_saves_memory: None,
        limit_bucket: None,
    }
}

#[test]
fn round_trips_v1_header_and_payload() {
    let key = identity(&adapter_info(), blake3::hash(b"shaders"));
    let encoded = encode(key, PAYLOAD).unwrap();
    assert_eq!(&encoded[..8], b"NPLC\x01\0\0\0");
    assert_eq!(&encoded[8..40], key.as_bytes());
    assert_eq!(&encoded[40..48], &(PAYLOAD.len() as u64).to_le_bytes());
    assert_eq!(&encoded[48..80], blake3::hash(PAYLOAD).as_bytes());
    assert_eq!(
        read_payload(encoded.as_slice(), encoded.len() as u64, key).as_deref(),
        Some(PAYLOAD)
    );
}

#[test]
fn rejects_corruption_in_the_header_or_payload() {
    let key = blake3::hash(b"identity");
    let mut encoded = encode(key, PAYLOAD).unwrap();
    for offset in 0..encoded.len() {
        encoded[offset] ^= 1;
        assert!(
            read_payload(encoded.as_slice(), encoded.len() as u64, key).is_none(),
            "accepted a corrupt byte at offset {offset}"
        );
        encoded[offset] ^= 1;
    }
}

#[test]
fn rejects_truncated_extended_and_oversized_data() {
    let key = blake3::hash(b"identity");
    let mut encoded = encode(key, PAYLOAD).unwrap();
    let expected_len = encoded.len() as u64;
    for length in 0..encoded.len() {
        let truncated = &encoded[..length];
        assert!(read_payload(truncated, length as u64, key).is_none());
        assert!(read_payload(truncated, expected_len, key).is_none());
    }

    encoded.push(0);
    assert!(read_payload(encoded.as_slice(), encoded.len() as u64, key).is_none());
    assert!(read_payload(encoded.as_slice(), expected_len, key).is_none());

    let oversized = MAX_PAYLOAD_BYTES as u64 + 1;
    encoded[LENGTH_OFFSET..DIGEST_OFFSET].copy_from_slice(&oversized.to_le_bytes());
    assert!(read_payload(encoded.as_slice(), HEADER_BYTES as u64 + oversized, key).is_none());
}

#[test]
fn rejects_each_adapter_or_shader_identity_mismatch() {
    let adapter = adapter_info();
    let shader = blake3::hash(b"shaders");
    let key = identity(&adapter, shader);
    let encoded = encode(key, PAYLOAD).unwrap();
    let other_adapters = [
        wgpu::AdapterInfo {
            vendor: 3,
            ..adapter.clone()
        },
        wgpu::AdapterInfo {
            device: 3,
            ..adapter.clone()
        },
        wgpu::AdapterInfo {
            backend: wgpu::Backend::Dx12,
            ..adapter.clone()
        },
        wgpu::AdapterInfo {
            driver: "Test driver 2".into(),
            ..adapter.clone()
        },
        wgpu::AdapterInfo {
            driver_info: "Version 2".into(),
            ..adapter.clone()
        },
    ];
    let wrong_keys = other_adapters
        .iter()
        .map(|info| identity(info, shader))
        .chain([identity(&adapter, blake3::hash(b"updated shaders"))]);
    for wrong_key in wrong_keys {
        assert!(read_payload(encoded.as_slice(), encoded.len() as u64, wrong_key).is_none());
    }
}

#[test]
fn missing_cache_and_atomic_replacement() {
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let path = std::env::temp_dir().join(format!(
        "nara-pipeline-cache-{}-{}",
        std::process::id(),
        timestamp.as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    let directory = CacheTestDirectory(path);
    let path = directory.0.join("pipeline.nplc");
    let key = blake3::hash(b"identity");
    assert!(read(&path, key).is_none());
    write(&path, key, PAYLOAD).unwrap();
    assert_eq!(read(&path, key).as_deref(), Some(PAYLOAD));

    let updated: &[u8] = b"a different cache payload";
    write(&path, key, updated).unwrap();
    assert_eq!(read(&path, key).as_deref(), Some(updated));

    let occupied = directory.0.join("occupied");
    fs::create_dir(&occupied).unwrap();
    assert!(write(&occupied, key, PAYLOAD).is_err());
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 2);
}

struct CacheTestDirectory(PathBuf);

impl Drop for CacheTestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
