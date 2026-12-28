#![cfg(feature = "runtime")]
use nara_asset::{video::*, *};
use std::{
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
fn layout() -> CookedVideoLayout {
    CookedVideoLayout {
        duration_us: 80000,
        logical_webm_len: 6,
        tracks: vec![VideoTrack {
            number: 1,
            codec: 1,
            depth: 8,
            coded: [641, 359],
            display: [640, 358],
            rect: [1, 1, 640, 358],
            private: vec![1, 2, 3],
            language: "en".into(),
            ..Default::default()
        }],
        cues: vec![
            VideoCue {
                pts_us: 0,
                cluster_offset: 0,
                relative_offset: 0,
                track_number: 1,
            },
            VideoCue {
                pts_us: 40000,
                cluster_offset: 4,
                relative_offset: 0,
                track_number: 1,
            },
        ],
        ..Default::default()
    }
}
struct Backend {
    primary: Option<ProductSnapshot>,
    resident: Arc<AtomicBool>,
}
impl RuntimeAssetBackend for Backend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }
    fn read_asset(&self, _: AssetId, _: Option<NpakEntryKind>) -> Result<Vec<u8>, AssetLoadError> {
        panic!("whole read")
    }
    fn resolve_product_snapshot(
        &self,
        r: AssetProductRef,
        k: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        if r.is_primary() {
            return Ok(self.primary.clone().map_or(
                ProductSnapshotResolution::WholeReadRequired,
                ProductSnapshotResolution::Resolved,
            ));
        }
        if !self.resident.load(Ordering::Acquire) {
            return Err(AssetLoadError::NotResident { reference: r });
        }
        Ok(ProductSnapshotResolution::Resolved(
            ProductSnapshot::from_shared_bytes(r, self.mode(), k, 7, Arc::from(*b"abcdef")),
        ))
    }
}
#[test]
fn no_whole_fallback_and_resume() {
    let id = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    let r = AssetProductRef::primary(id);
    let resident = Arc::new(AtomicBool::new(false));
    let source = |primary| {
        RuntimeAssetSource::new(Backend {
            primary,
            resident: resident.clone(),
        })
    };
    assert!(matches!(
        prepare_asset_product(&source(None), r, &VideoAssetLoader),
        Err(AssetLoadError::StreamingRequired { .. })
    ));
    let mut l = layout();
    let chunk = AssetProductRef::named(id, "video/chunk/0000").unwrap();
    l.segments.push(VideoSegment {
        logical_offset: 0,
        length: 6,
        reference: chunk,
    });
    let p = ProductSnapshot::from_shared_bytes(
        r,
        RuntimeAssetMode::Cooked,
        Some(NpakEntryKind::Video),
        7,
        l.encode(&[]).unwrap().into(),
    );
    let observed = AssetProductRef::named(id, "import/observed").unwrap();
    let p = p.with_import_edges(vec![AssetDependencyEdge::new(
        observed,
        None,
        AssetDependencyKind::Weak,
    )]);
    let prepared = prepare_asset_product(&source(Some(p)), r, &VideoAssetLoader).unwrap();
    assert_eq!(prepared.value().source_revision(), 7);
    assert_eq!(prepared.dependencies().len(), 2);
    assert!(prepared.dependencies().contains(&chunk));
    assert!(prepared.dependencies().contains(&observed));
    let mut reader = prepared.value().reader();
    let mut out = [0; 6];
    assert_eq!(
        reader.read_exact(&mut out).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(reader.need_segment(), Some(chunk));
    resident.store(true, Ordering::Release);
    reader.read_exact(&mut out).unwrap();
    assert_eq!(&out, b"abcdef")
}
