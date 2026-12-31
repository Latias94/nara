use super::*;
use std::{cell::Cell, collections::VecDeque, rc::Rc};
#[cfg(feature = "reference-codec")]
mod intra;
#[cfg(feature = "reference-codec")]
pub use intra::*;
#[derive(Debug)]
pub struct MockLease(Rc<Cell<usize>>);
impl Drop for MockLease {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1)
    }
}
#[derive(Default)]
pub struct MockVideoDecoder {
    pub delay: usize,
    pub wait: DecoderWait,
    pub lease_limit: Option<usize>,
    pub output_window: usize,
    pub input_window: usize,
    pub draining: bool,
    pub reorder: bool,
    pub backpressure: usize,
    pub stale_once: bool,
    pub fail_decode: bool,
    pub live: Rc<Cell<usize>>,
    pub pending: VecDeque<EncodedVideoPacket>,
    pub config: Option<VideoStreamConfig>,
    pub credit: usize,
}
impl VideoDecoder for MockVideoDecoder {
    type Lease = MockLease;
    fn capabilities(&self) -> DecoderCapabilities {
        DecoderCapabilities {
            codecs: &[VideoCodec::Vp9, VideoCodec::Av1, VideoCodec::Intra],
            formats: &[
                PixelFormat::Rgba8,
                PixelFormat::I420,
                PixelFormat::Nv12,
                PixelFormat::P010,
            ],
            external: true,
            max_size: 16384,
            max_frames: 3,
        }
    }
    fn configure(&mut self, c: &VideoStreamConfig) -> Result<(), VideoError> {
        self.config = Some(c.clone());
        Ok(())
    }
    fn wait_reason(&self) -> DecoderWait {
        if self
            .lease_limit
            .is_some_and(|limit| self.live.get() >= limit)
        {
            DecoderWait::ExternalLease
        } else {
            self.wait
        }
    }
    fn minimum_output_window(&self) -> usize {
        self.output_window.max(1)
    }
    fn minimum_input_window(&self) -> usize {
        self.input_window.max(1)
    }
    fn set_output_credit(&mut self, n: usize) {
        self.credit = n.min(3)
    }
    fn pending_packets(&self) -> (usize, usize) {
        (
            self.pending.len(),
            self.pending.iter().map(|p| p.data.len()).sum(),
        )
    }
    fn enqueue(&mut self, p: EncodedVideoPacket) -> Result<EnqueueResult, VideoError> {
        if self
            .lease_limit
            .is_some_and(|limit| self.live.get() >= limit)
        {
            return Ok(EnqueueResult::Backpressure(p));
        }
        if self.backpressure > 0 || self.pending.len() >= self.credit.max(self.input_window) {
            self.backpressure = self.backpressure.saturating_sub(1);
            return Ok(EnqueueResult::Backpressure(p));
        }
        self.pending.push_back(p);
        Ok(EnqueueResult::Accepted)
    }
    fn enqueue_picture(
        &mut self,
        p: EncodedVideoPacket,
        invisible: bool,
    ) -> Result<EnqueueResult, VideoError> {
        if invisible {
            Ok(EnqueueResult::Accepted)
        } else {
            self.enqueue(p)
        }
    }
    fn poll_frame(&mut self) -> Result<Option<DecodedVideoFrame<MockLease>>, VideoError> {
        if self.fail_decode {
            return Err(VideoError::Decoder);
        }
        if self.credit == 0
            || self
                .lease_limit
                .is_some_and(|limit| self.live.get() >= limit)
            || (!self.draining && self.pending.len() < self.input_window)
        {
            return Ok(None);
        }
        if self.delay > 0 {
            self.delay -= 1;
            return Ok(None);
        }
        let Some(p) = (if self.reorder {
            self.pending.pop_back()
        } else {
            self.pending.pop_front()
        }) else {
            return Ok(None);
        };
        let c = self.config.as_ref().ok_or(VideoError::InvalidState)?;
        self.credit -= 1;
        self.live.set(self.live.get() + 1);
        Ok(Some(DecodedVideoFrame {
            stream_generation: if std::mem::take(&mut self.stale_once) {
                StreamGeneration(p.generation.0.saturating_sub(1))
            } else {
                p.generation
            },
            pts: p.pts,
            duration: p.duration,
            coded_size: c.coded_size,
            display_size: c.coded_size,
            visible_rect: VisibleRect::full(c.coded_size),
            rotation: Rotation::R0,
            pixel_format: c.format,
            color: c.color,
            storage: FrameStorage::External(MockLease(self.live.clone())),
        }))
    }
    fn drain_eos(&mut self) -> Result<bool, VideoError> {
        self.draining = true;
        Ok(self.pending.is_empty())
    }
    fn reset(&mut self, _: StreamGeneration) -> Result<(), VideoError> {
        self.credit = 0;
        self.draining = false;
        self.pending.clear();
        self.config = None;
        Ok(())
    }
}
