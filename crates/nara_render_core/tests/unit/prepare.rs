use nara_asset::{AssetVersion, Assets, allocate_anonymous_handle};

use crate::{
    RenderResourceContentHash, RenderResourceKey, RenderResourceKind, RenderResourceSnapshot,
};

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use crate as render_core;

// This existing test module is attached at the library root.
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
#[path = "../support/gpu.rs"]
pub(crate) mod gpu;

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub(crate) mod gpu_fixtures {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use crate::gpu::{GpuContext, wgpu};

    use super::gpu::{SharedGpu, instance_descriptor, request_shared_gpu};

    static NO_BC_GPU: OnceLock<SharedGpu> = OnceLock::new();
    static ERROR_SCOPE_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn no_bc_gpu() -> GpuContext {
        NO_BC_GPU
            .get_or_init(|| {
                request_shared_gpu(instance_descriptor(None), Some(wgpu::Features::empty()))
                    .unwrap()
            })
            .context()
    }

    pub(crate) fn lock_error_scopes() -> MutexGuard<'static, ()> {
        ERROR_SCOPE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

#[test]
fn prepared_content_hash_matches_blake3_and_accepts_precomputed_digest() {
    const DIGEST: [u8; 32] = [
        0x64, 0x37, 0xb3, 0xac, 0x38, 0x46, 0x51, 0x33, 0xff, 0xb6, 0x3b, 0x75, 0x27, 0x3a, 0x8d,
        0xb5, 0x48, 0xc5, 0x58, 0x46, 0x5d, 0x79, 0xdb, 0x03, 0xfd, 0x35, 0x9c, 0x6c, 0xd5, 0xbd,
        0x9d, 0x85,
    ];
    const PRECOMPUTED: RenderResourceContentHash = RenderResourceContentHash::from_digest(DIGEST);

    let content_hash = RenderResourceContentHash::from_bytes(b"abc");
    assert_eq!(content_hash, PRECOMPUTED);
    assert_eq!(content_hash.as_bytes(), DIGEST);
    assert_ne!(RenderResourceContentHash::from_bytes(b"abd"), content_hash);
}

#[test]
fn same_content_replacement_keeps_distinct_slot_identity() {
    let handle = allocate_anonymous_handle::<Vec<u8>>().unwrap();
    let mut assets = Assets::default();
    let content = b"prepared descriptor and data".to_vec();
    let content_hash = RenderResourceContentHash::from_bytes(&content);
    let key = RenderResourceKey::for_asset(handle, RenderResourceKind::new("test.prepared"));
    assert_eq!(key.asset_handle_id(), handle.id());
    let version = AssetVersion::from_raw(7);
    assets.insert(handle, content.clone());
    let first =
        RenderResourceSnapshot::new(key, version, assets.slot_revision(handle), content_hash);

    assets.insert(handle, content);
    let replacement =
        RenderResourceSnapshot::new(key, version, assets.slot_revision(handle), content_hash);

    assert_eq!(first.content_hash(), replacement.content_hash());
    assert_ne!(first.slot_revision(), replacement.slot_revision());
    assert_ne!(first, replacement);
}
