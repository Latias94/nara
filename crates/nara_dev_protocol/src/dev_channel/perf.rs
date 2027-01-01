use super::*;
use nara_telemetry::*;
use serde::{Deserialize, Serialize};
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
        let spec = PerfBudgetSpec::realtime();
        let r = evaluate_budget(c, &spec);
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
        base.with_summary(self)
    }
    pub fn decode(f: &DevChannelFrame) -> Option<Self> {
        let (_, summary) = DevTelemetrySample::split(f).ok()?;
        serde_json::from_slice(summary?).ok()
    }
}
#[derive(Default)]
pub struct PerfPublisher {
    next: Option<Instant>,
    paused: bool,
    dropped: u64,
    dropped_bytes: u64,
    pending: Option<DevChannelFrame>,
    detail: std::collections::VecDeque<DevChannelFrame>,
}
impl PerfPublisher {
    pub fn publish(
        &mut self,
        sender: &DevChannelSender,
        base: DevTelemetrySample,
        step: bool,
        capture: impl FnOnce() -> Option<PerfCapture>,
    ) -> io::Result<()> {
        self.publish_at(Instant::now(), sender, base, step, capture)
    }

    /// Use the host's monotonic frame clock to enforce the telemetry cadence.
    pub fn publish_at(
        &mut self,
        now: Instant,
        sender: &DevChannelSender,
        base: DevTelemetrySample,
        step: bool,
        capture: impl FnOnce() -> Option<PerfCapture>,
    ) -> io::Result<()> {
        // A new step supersedes an undelivered step. Ordinary paused polls must
        // retry the exact original frame even when no new capture is available.
        if step && let Some(frame) = self.pending.take() {
            self.dropped_bytes = self
                .dropped_bytes
                .saturating_add(frame.payload.len() as u64);
            self.dropped += 1;
        }
        if let Some(frame) = self.pending.take() {
            let paused = DevTelemetrySample::from_frame(&frame)?.paused;
            self.send(sender, frame, paused, true, now)?;
            if self.pending.is_some() || paused == base.paused {
                return Ok(());
            }
        }
        if !step
            && base.paused == self.paused
            && self.next.is_some_and(|next| now < next || base.paused)
        {
            return Ok(());
        }
        let frame =
            match capture().and_then(|c| PerfSummaryV2::sample(&c, base.paused, self.dropped)) {
                Some(v) => v.encode(base)?,
                None => base.into_frame(),
            };
        self.send(sender, frame, base.paused, step || base.paused, now)
    }
    fn send(
        &mut self,
        sender: &DevChannelSender,
        frame: DevChannelFrame,
        paused: bool,
        retry: bool,
        now: Instant,
    ) -> io::Result<()> {
        match sender.try_send_owned(frame)? {
            Ok(_) => {
                self.next = Some(now + Duration::from_millis(200));
                self.paused = paused;
                Ok(())
            }
            Err(frame) => {
                if retry {
                    self.pending = Some(frame);
                } else {
                    self.dropped_bytes = self
                        .dropped_bytes
                        .saturating_add(frame.payload.len() as u64);
                    self.dropped += 1;
                }
                Ok(())
            }
        }
    }
    pub fn dropped_telemetry(&self) -> (u64, u64) {
        (self.dropped, self.dropped_bytes)
    }
    pub fn has_details(&self) -> bool {
        !self.detail.is_empty()
    }
    pub fn detail_available(&self) -> bool {
        self.detail.len() < lanes::RPC_CAPACITY
    }
    pub fn request(
        &mut self,
        frame: &DevChannelFrame,
        capture: impl FnOnce() -> Option<PerfCapture>,
    ) {
        if self.detail.len() >= lanes::RPC_CAPACITY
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
                self.detail.push_back(DevChannelFrame::ack(
                    frame.sequence,
                    DETAIL_TOPIC,
                    DevFrameEncoding::Json,
                    payload,
                ));
                return;
            }
            if c.frames.is_empty() {
                break;
            }
            c.frames.remove(0);
        }
        self.detail.push_back(DevChannelFrame::ack(
            frame.sequence,
            DETAIL_TOPIC,
            DevFrameEncoding::Json,
            serde_json::to_vec(&PerfCapture::default()).unwrap_or_default(),
        ));
    }
    pub fn flush(&mut self, sender: &DevChannelSender) -> io::Result<()> {
        while let Some(frame) = self.detail.pop_front() {
            if let Err(frame) = sender.try_send_owned(frame)? {
                self.detail.push_front(frame);
                break;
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
    let mut malformed = wire;
    malformed.payload.pop();
    assert_eq!(DevTelemetrySample::from_frame(&malformed).unwrap(), base);
    assert!(PerfSummaryV2::decode(&malformed).is_none());
    malformed.payload[21] ^= 1;
    assert!(DevTelemetrySample::from_frame(&malformed).is_err());
    assert_eq!(base.into_frame().payload.len(), 21);
    let mut publisher = PerfPublisher::default();
    let mut req = DevChannelFrame::request(DETAIL_TOPIC, DevFrameEncoding::Binary, vec![]);
    req.sequence = 1;
    publisher.request(&req, || Some(c));
    req.sequence = 2;
    publisher.request(&req, || None);
    assert_eq!(publisher.detail.len(), 2);
    assert_eq!(publisher.detail[1].sequence, 2);
    let detail = publisher.detail.pop_front().unwrap();
    assert_eq!(detail.sequence, 1);
    assert_eq!(detail.encoding, DevFrameEncoding::Json);
    assert!(serde_json::from_slice::<PerfCapture>(&detail.payload).is_ok());
    assert!(detail.payload.len() <= 16384);
    let ack = DevControlEvent::ResumedPolicyPaused.into_frame(7);
    assert_eq!(
        DevControlEvent::from_frame(&ack).unwrap(),
        DevControlEvent::ResumedPolicyPaused
    );
}

#[test]
fn paused_and_step_retry_after_the_telemetry_lane_drains() {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (order, ordered) = mpsc::sync_channel(ORDER_CAPACITY + 1);
    let link = Arc::new(Link {
        wake_writer: order.clone(),
        stream,
        closed: AtomicBool::new(false),
        before_enqueue: Mutex::default(),
    });
    let (queue, incoming) = lanes::channels();
    let sender = DevChannelSender {
        outgoing: Arc::new(Mutex::new(SendQueue {
            credits: Credits::default(),
            sequence: 0,
            queue,
            order,
        })),
        link: Arc::downgrade(&link),
    };
    let drain = || {
        let lane = ordered.try_recv().unwrap().unwrap();
        let Outgoing::Frame(f) = incoming.get(lane).try_recv().unwrap() else {
            panic!()
        };
        DevTelemetrySample::from_frame(&f).unwrap()
    };
    let mut publisher = PerfPublisher::default();
    let base = DevTelemetrySample {
        frame_index: 1,
        fixed_tick: 1,
        paused: false,
        frame_dt_ms: 1.,
    };
    for step in [false, true] {
        sender.send_frame(base.into_frame()).unwrap();
        let sample = DevTelemetrySample {
            paused: true,
            frame_index: if step { 3 } else { 2 },
            ..base
        };
        let before = (publisher.next, publisher.paused);
        publisher.publish(&sender, sample, step, || None).unwrap();
        assert_eq!((publisher.next, publisher.paused), before);
        assert_eq!(drain(), base);
        let idle = DevTelemetrySample {
            frame_index: 4,
            ..sample
        };
        publisher
            .publish(&sender, idle, false, || panic!())
            .unwrap();
        assert_eq!(drain(), sample);
        publisher
            .publish(&sender, idle, false, || panic!())
            .unwrap();
        assert!(ordered.try_recv().is_err());
    }
}

#[test]
fn summary_hitch_reflects_rolling_capture_window() {
    let mut capture = PerfCapture::default();
    capture.frames.push(FrameSample {
        cpu_work_ns: Measurement::Measured(50_000_000),
        gpu_ns: Measurement::Measured(0),
        ..Default::default()
    });
    assert_eq!(
        PerfSummaryV2::sample(&capture, false, 0).unwrap().hitch,
        Some(HitchClass::CpuWork)
    );
    // A subsequent fast frame within the same rolling capture window keeps the
    // hitch visible so slow frames between 200 ms publications are not dropped.
    capture.frames.push(FrameSample::default());
    assert_eq!(
        PerfSummaryV2::sample(&capture, false, 0).unwrap().hitch,
        Some(HitchClass::CpuWork)
    );
    // Once the hitch ages out of the capture window, the summary clears it.
    capture.frames.remove(0);
    assert_eq!(
        PerfSummaryV2::sample(&capture, false, 0).unwrap().hitch,
        None
    );
}
