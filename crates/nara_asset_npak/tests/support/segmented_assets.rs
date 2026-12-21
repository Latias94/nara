use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
};

use nara_core::AssetId;

use super::super::{SegmentError, SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport};
use crate::cooked::{
    AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakCompression, NpakInput,
    SegmentId, encode_npak,
};
use nara_asset_core::{AssetProductRef, NpakEntryKind};

#[derive(Clone, Default)]
pub(super) struct Manual {
    pub(super) gets: Arc<Mutex<Vec<(SegmentGet, SegmentSink)>>>,
    pub(super) dropped: Arc<AtomicUsize>,
}

struct TransferHandle(Arc<AtomicUsize>);

impl Drop for TransferHandle {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl SegmentTransport for Manual {
    fn get(
        &self,
        request: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        self.gets.lock().unwrap().push((request, sink));
        Ok(Box::new(TransferHandle(self.dropped.clone())))
    }
}

impl Manual {
    pub(super) fn latest(&self) -> (SegmentGet, SegmentSink) {
        self.gets.lock().unwrap().last().unwrap().clone()
    }
}

pub(super) const LATER: SegmentId = SegmentId(1);
pub(super) const BOOT_BYTES: &[u8] = b"boot";
pub(super) const LATER_BYTES: &[u8] = b"on demand";

pub(super) fn key(id: u128) -> AssetProductRef {
    AssetProductRef::primary(AssetId::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap())
}

pub(super) fn pack(key: AssetProductRef, bytes: &[u8]) -> Vec<u8> {
    encode_npak(&[NpakInput::for_product(
        key,
        NpakEntryKind::Raw,
        bytes,
        NpakCompression::None,
    )])
    .unwrap()
}

pub(super) fn descriptor(bytes: &[u8]) -> AssetSegmentDescriptor {
    AssetSegmentDescriptor {
        byte_len: bytes.len() as u64,
        digest: blake3::hash(bytes),
        product_count: 1,
        dependencies: Vec::new(),
    }
}

pub(super) fn product(segment: SegmentId) -> AssetSegmentProduct {
    AssetSegmentProduct {
        segment,
        kind: NpakEntryKind::Raw,
    }
}

pub(super) fn manifest(boot: &[u8], later: &[u8]) -> AssetBuildManifest {
    AssetBuildManifest::new(
        descriptor(boot),
        vec![descriptor(later)],
        [(key(1), product(SegmentId::BOOT)), (key(2), product(LATER))].into(),
    )
    .unwrap()
}

pub(super) fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

pub(super) fn feed(manual: &Manual, bytes: &[u8], response: SegmentHttpResponse) {
    let (get, sink) = manual.latest();
    assert_eq!(get.relative_url, descriptor(bytes).relative_url());
    sink.response(response).unwrap();
    for chunk in bytes.chunks(get.max_chunk_bytes.min(11)) {
        sink.push(chunk).unwrap();
    }
    sink.complete(Ok(()));
}
