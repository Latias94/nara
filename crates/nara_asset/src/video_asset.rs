use crate::{video::*, *};
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};
#[derive(Clone)]
pub struct VideoAsset {
    pub layout: Arc<CookedVideoLayout>,
    source: RuntimeAssetSource,
    primary: ProductSnapshot,
    offset: u64,
}
#[derive(Default)]
pub struct VideoAssetLoader;
fn range(p: &ProductSnapshot, at: u64, n: usize) -> Result<Vec<u8>, AssetLoadError> {
    let reference = p.reference();
    p.read_range(at, n)
        .map_err(|source| AssetLoadError::ReadProduct { reference, source })?
        .filter(|v| v.len() == n)
        .ok_or(AssetLoadError::StreamingRequired { reference })
}
impl AssetLoader for VideoAssetLoader {
    type Asset = VideoAsset;
    type Error = AssetLoadError;
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Video)
    }
    fn streaming_required(&self) -> bool {
        true
    }
    fn load(&self, _: &[u8], ctx: &mut AssetLoadContext<'_>) -> Result<VideoAsset, AssetLoadError> {
        Err(AssetLoadError::StreamingRequired {
            reference: ctx.reference(),
        })
    }
    fn try_load_streaming(
        &self,
        ctx: &mut AssetLoadContext<'_>,
    ) -> Result<Option<VideoAsset>, AssetLoadError> {
        let reference = ctx.reference();
        let primary = ctx
            .resolve_product_snapshot(reference, self.cooked_kind())?
            .ok_or(AssetLoadError::StreamingRequired { reference })?;
        ctx.record_snapshot(&primary)?;
        let invalid = |e: VideoFormatError| AssetLoadError::Decode {
            reference,
            source: Box::new(e),
        };
        let n = CookedVideoLayout::metadata_len(&range(&primary, 0, HEADER)?).map_err(invalid)?;
        if n as u64 > primary.byte_len() {
            return Err(invalid(VideoFormatError::Length));
        }
        let layout = CookedVideoLayout::inspect_prefix(&range(&primary, 0, n)?, primary.byte_len())
            .map_err(invalid)?;
        if let Some(p) = layout.audio {
            ctx.record_dependency(AssetDependencyEdge::new(
                p,
                Some(NpakEntryKind::Audio),
                AssetDependencyKind::Weak,
            ));
        }
        if let Some(p) = layout.poster {
            ctx.depend_on_product(p, NpakEntryKind::Image)
                .map_err(|e| AssetLoadError::Decode {
                    reference,
                    source: Box::new(e),
                })?;
        }
        for s in &layout.segments {
            if s.reference.source_id() != reference.source_id() {
                return Err(invalid(VideoFormatError::Reference));
            }
            ctx.record_dependency(AssetDependencyEdge::new(
                s.reference,
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Weak,
            ));
        }
        Ok(Some(VideoAsset {
            layout: Arc::new(layout),
            source: ctx.streaming_source(),
            primary,
            offset: n as u64,
        }))
    }
}
impl VideoAsset {
    pub fn source_revision(&self) -> u64 {
        self.primary.source_revision()
    }
    pub fn reader(&self) -> VideoReader {
        VideoReader {
            asset: self.clone(),
            at: 0,
            current: None,
            needed: None,
        }
    }
    pub fn segment(&self, s: &VideoSegment) -> Result<ProductSnapshot, AssetLoadError> {
        let reference = s.reference;
        let p = self
            .source
            .resolve_product_snapshot(reference, Some(NpakEntryKind::Raw))?
            .ok_or(AssetLoadError::StreamingRequired { reference })?;
        if p.source_revision() != self.source_revision() || p.byte_len() != s.length {
            return Err(AssetLoadError::Decode {
                reference,
                source: Box::new(VideoFormatError::Segment),
            });
        }
        Ok(p)
    }
}
/// Pins at most one media product. WouldBlock never advances the logical cursor.
pub struct VideoReader {
    asset: VideoAsset,
    at: u64,
    current: Option<ProductSnapshot>,
    needed: Option<AssetProductRef>,
}
impl VideoReader {
    pub fn need_segment(&self) -> Option<AssetProductRef> {
        self.needed
    }
}
impl Read for VideoReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let a = &self.asset;
        self.needed = None;
        if b.is_empty() || self.at >= a.layout.logical_webm_len {
            return Ok(0);
        }
        let (p, at) = if let Some(s) = a.layout.locate_segment(self.at) {
            if self
                .current
                .as_ref()
                .is_none_or(|p| p.reference() != s.reference)
            {
                self.current = None;
                self.current = Some(a.segment(s).map_err(|e| match e {
                    AssetLoadError::NotResident { reference } => {
                        self.needed = Some(reference);
                        io::ErrorKind::WouldBlock.into()
                    }
                    e => io::Error::other(e),
                })?)
            }
            (self.current.as_ref().unwrap(), self.at - s.logical_offset)
        } else {
            (&a.primary, a.offset + self.at)
        };
        let n = (p.byte_len() - at).min(b.len() as u64).min(CHUNK as u64) as usize;
        b[..n].copy_from_slice(&range(p, at, n).map_err(io::Error::other)?);
        self.at += n as u64;
        Ok(n)
    }
}
impl Seek for VideoReader {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        let at = match p {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.asset.layout.logical_webm_len.checked_add_signed(d),
            SeekFrom::Current(d) => self.at.checked_add_signed(d),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.at = at;
        Ok(at)
    }
}
