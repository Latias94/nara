use super::*;
use nara_telemetry::*;
use serde::{Deserialize, Serialize};
const MAGIC: &[u8] = b"NPF2";
pub const DETAIL_TOPIC: &str = "nara.perf.detail";
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PerfSummaryV2 {
    pub key: FrameKey,
    pub cpu: Measurement<u64>,
    pub gpu: Measurement<u64>,
    pub wait: Measurement<u64>,
    pub interval: Measurement<u64>,
    pub fixed: Measurement<u64>,
    pub fixed_tick: u64,
    pub paused: bool,
    pub active: Measurement<u64>,
    pub reserved: Measurement<u64>,
    pub tracked: Measurement<u64>,
    pub budget: Measurement<u64>,
    pub age: u32,
    pub source: BudgetSource,
    pub p95: Option<u64>,
    pub coverage: u16,
    pub verdict: BudgetVerdict,
    pub hitch: Option<HitchClass>,
    pub dropped: u64,
}
impl PerfSummaryV2 {
    pub fn sample(c: &PerfCapture, paused: bool, dropped: u64) -> Option<Self> {
        let f = c.frames.last()?;
        let r = evaluate_budget(c, &PerfBudgetSpec::realtime());
        let v = f.vram;
        Some(Self {
            key: f.key,
            cpu: f.cpu_work_ns,
            gpu: f.gpu_ns,
            wait: f.present_wait_ns,
            interval: f.present_interval_ns,
            fixed: f.fixed_sim_ns,
            fixed_tick: f.fixed_tick,
            paused,
            active: v.allocator_active,
            reserved: v.allocator_reserved,
            tracked: v.nara_tracked_bytes,
            budget: v.budget_bytes,
            age: v.sample_age_frames,
            source: v.budget_source,
            p95: r.checks[0].observed,
            coverage: r.gpu_coverage_bps,
            verdict: r.verdict,
            hitch: r.hitches.last().map(|h| h.primary),
            dropped,
        })
    }
    pub fn frame(&self) -> FrameSample {
        FrameSample {
            key: self.key,
            cpu_work_ns: self.cpu,
            gpu_ns: self.gpu,
            present_wait_ns: self.wait,
            present_interval_ns: self.interval,
            fixed_sim_ns: self.fixed,
            fixed_tick: self.fixed_tick,
            vram: VramLedgerSnapshot {
                allocator_active: self.active,
                allocator_reserved: self.reserved,
                nara_tracked_bytes: self.tracked,
                budget_bytes: self.budget,
                budget_source: self.source,
                sample_age_frames: self.age,
                ..Default::default()
            },
            ..Default::default()
        }
    }
    pub fn encode(&self, base: DevTelemetrySample) -> io::Result<DevChannelFrame> {
        let mut f = base.into_frame();
        f.payload.extend(MAGIC);
        serde_json::to_writer(&mut f.payload, self)?;
        if f.payload.len() > 1024 {
            return Err(io::Error::other("oversized telemetry"));
        }
        Ok(f)
    }
    pub fn decode(f: &DevChannelFrame) -> Option<Self> {
        if f.topic != TOPIC_TELEMETRY
            || f.kind != DevFrameKind::Event
            || f.encoding != DevFrameEncoding::Binary
            || f.payload.len() > 1024
            || f.payload.get(21..25)? != MAGIC
        {
            return None;
        }
        serde_json::from_slice(&f.payload[25..]).ok()
    }
}
#[derive(Default)]
pub struct PerfPublisher {
    next: Option<Instant>,
    paused: bool,
    dropped: u64,
    detail: Option<DevChannelFrame>,
}
impl PerfPublisher {
    pub fn publish(
        &mut self,
        sender: &DevChannelSender,
        base: DevTelemetrySample,
        step: bool,
        capture: impl FnOnce() -> Option<PerfCapture>,
    ) -> io::Result<()> {
        let now = Instant::now();
        if !step
            && self
                .next
                .is_some_and(|next| now < next || base.paused && self.paused)
        {
            return Ok(());
        }
        self.next = Some(now + Duration::from_millis(200));
        self.paused = base.paused;
        let frame =
            match capture().and_then(|c| PerfSummaryV2::sample(&c, base.paused, self.dropped)) {
                Some(v) => v.encode(base)?,
                None => base.into_frame(),
            };
        match sender.send_frame(frame) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.dropped += 1;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    pub fn request(
        &mut self,
        frame: &DevChannelFrame,
        capture: impl FnOnce() -> Option<PerfCapture>,
    ) {
        if self.detail.is_some()
            || frame.topic != DETAIL_TOPIC
            || frame.kind != DevFrameKind::Request
        {
            return;
        }
        let mut c = capture().unwrap_or_default();
        let skip = c.frames.len().saturating_sub(12);
        c.frames.drain(..skip);
        while let Ok(payload) = serde_json::to_vec(&c) {
            if payload.len() <= 16384 {
                self.detail = Some(DevChannelFrame::ack(
                    frame.sequence,
                    DETAIL_TOPIC,
                    DevFrameEncoding::Binary,
                    payload,
                ));
                break;
            }
            if c.frames.is_empty() {
                break;
            }
            c.frames.remove(0);
        }
    }
    pub fn flush(&mut self, sender: &DevChannelSender) -> io::Result<()> {
        if let Some(f) = &self.detail {
            match sender.send_frame(f.clone()) {
                Ok(_) => self.detail = None,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn bounded_summary_detail_and_resume_ack() {
    let mut f = FrameSample::default();
    f.key.session_epoch = u64::MAX;
    f.key.sequence = u64::MAX;
    f.key.source = FrameSource::EditorViewport(u64::MAX);
    f.gpu_ns = Measurement::Overflowed(ReasonCode::SlotExhausted);
    f.cpu_work_ns = Measurement::Measured(u64::MAX);
    let c = PerfCapture {
        frames: vec![f; 240],
        ..Default::default()
    };
    let sample = PerfSummaryV2::sample(&c, true, u64::MAX).unwrap();
    let base = DevTelemetrySample {
        frame_index: 9,
        fixed_tick: 2,
        paused: true,
        frame_dt_ms: 1.,
    };
    let wire = sample.encode(base).unwrap();
    assert!(wire.payload.len() <= 1024);
    assert_eq!(PerfSummaryV2::decode(&wire), Some(sample));
    assert_eq!(DevTelemetrySample::from_frame(&wire).unwrap(), base);
    assert_eq!(base.into_frame().payload.len(), 21);
    let mut publisher = PerfPublisher::default();
    let mut req = DevChannelFrame::request(DETAIL_TOPIC, DevFrameEncoding::Binary, vec![]);
    req.sequence = 1;
    publisher.request(&req, || Some(c));
    req.sequence = 2;
    publisher.request(&req, || panic!("second outstanding request"));
    let detail = publisher.detail.unwrap();
    assert_eq!(detail.sequence, 1);
    assert!(detail.payload.len() <= 16384);
    let ack = DevControlEvent::ResumedPolicyPaused.into_frame(7);
    assert_eq!(
        DevControlEvent::from_frame(&ack).unwrap(),
        DevControlEvent::ResumedPolicyPaused
    );
}
