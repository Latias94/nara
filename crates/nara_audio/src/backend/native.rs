//! Stream ownership is transient. Renderer ownership is linear and survives
//! every failed build, play and stream teardown. No stream handle crosses to ECS.
use super::{AudioBackendDiagnostics, KiraBackend, MOCK_SAMPLE_RATE, Renderer};
use kira::backend::cpal::cpal::{
    self, ErrorKind,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::*},
    },
    thread,
    time::Duration,
};

#[derive(Default)]
pub(crate) struct Monitor {
    stop: AtomicBool,
    retry_now: AtomicBool,
    running: AtomicBool,
    connected_once: AtomicBool,
    silent_ns: AtomicU64,
    reopens: AtomicU64,
    failures: AtomicU64,
    xruns: AtomicU64,
}
impl Monitor {
    pub fn snapshot(&self, mut d: AudioBackendDiagnostics) -> AudioBackendDiagnostics {
        d.native_connected = Some(self.running.load(Acquire));
        d.reopens = Some(self.reopens.load(Relaxed));
        d.reopen_failures = Some(self.failures.load(Relaxed));
        d.underrun_count = self.xruns.load(Relaxed);
        d
    }
    pub fn startup_mock(&self) -> bool {
        self.failures.load(Acquire) > 0 && !self.connected_once.load(Acquire)
    }
    pub fn advance_mock(&self, elapsed: Duration) {
        let nanos = elapsed.as_nanos().min(u128::from(u64::MAX)) as u64;
        let _ = self
            .silent_ns
            .try_update(Release, Relaxed, |v| Some(v.saturating_add(nanos)));
    }
    pub fn error(&self) -> Option<&'static str> {
        (!self.running.load(Acquire) && self.failures.load(Relaxed) > 0)
            .then_some("native audio output unavailable, retrying")
    }
}
fn increment(value: &AtomicU64) {
    let _ = value.try_update(Relaxed, Relaxed, |n| Some(n.saturating_add(1)));
}
#[derive(Default)]
pub(crate) struct NativeBackend {
    pub monitor: Arc<Monitor>,
    worker: Option<thread::JoinHandle<()>>,
}
impl NativeBackend {
    pub fn wake(&self) {
        self.monitor.retry_now.store(true, Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
}
impl Drop for NativeBackend {
    fn drop(&mut self) {
        // Runtime shutdown polls the existing renderer-return fence in AudioClose.
        // Never join a platform stream thread on the ECS thread.
        self.monitor.stop.store(true, Release);
        self.wake();
    }
}
impl KiraBackend for NativeBackend {
    type Settings = ();
    type Error = std::io::Error;
    fn setup(_: (), _: usize) -> Result<(Self, u32), Self::Error> {
        Ok((Self::default(), MOCK_SAMPLE_RATE))
    }
    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        let monitor = self.monitor.clone();
        self.worker = Some(
            thread::Builder::new()
                .name("audio-output".into())
                .spawn(move || run(renderer, &monitor, SystemOutput))?,
        );
        Ok(())
    }
}
// A single producer publishes exactly once, even if CPAL drops the closure
// during stream construction. Destruction happens outside the data callback.
struct Lease<T> {
    value: Option<T>,
    sender: rtrb::Producer<T>,
}
impl<T> Lease<T> {
    fn new(value: T) -> (Self, rtrb::Consumer<T>) {
        let (sender, rx) = rtrb::RingBuffer::new(1);
        (
            Self {
                value: Some(value),
                sender,
            },
            rx,
        )
    }
}
impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            let _ = self.sender.push(value);
        }
    }
}
impl Lease<Renderer> {
    fn change_rate(&mut self, rate: &mut u32, next: u32) -> Option<()> {
        if *rate != next {
            self.value.as_mut()?.on_change_sample_rate(next);
            *rate = next;
        }
        Some(())
    }
    fn render<T: cpal::SizedSample + cpal::FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: u16,
    ) {
        let Some(renderer) = &mut self.value else {
            return;
        };
        let width = usize::from(channels);
        let mut stereo = [0f32; super::BLOCK_FRAMES * 2];
        renderer.on_start_processing();
        for block in out.chunks_mut(super::BLOCK_FRAMES * width) {
            let frames = block.len() / width;
            renderer.process(&mut stereo[..frames * 2], 2);
            for (dst, src) in block.chunks_exact_mut(width).zip(stereo.as_chunks::<2>().0) {
                if width == 1 {
                    dst[0] = T::from_sample((src[0] + src[1]) * 0.5);
                } else {
                    dst[0] = T::from_sample(src[0]);
                    dst[1] = T::from_sample(src[1]);
                    dst[2..].fill(T::EQUILIBRIUM);
                }
            }
        }
    }
}
#[derive(Default)]
struct Signals {
    lost: AtomicBool,
    rerouted: AtomicBool,
    xruns: AtomicU64,
}
impl Signals {
    fn notify(&self, kind: ErrorKind) {
        match kind {
            ErrorKind::Xrun => increment(&self.xruns),
            ErrorKind::DeviceChanged => self.rerouted.store(true, Release),
            ErrorKind::DeviceNotAvailable
            | ErrorKind::StreamInvalidated
            | ErrorKind::HostUnavailable => self.lost.store(true, Release),
            _ => {}
        }
    }
    fn drain(&self, monitor: &Monitor) {
        let n = self.xruns.swap(0, Relaxed);
        if n != 0 {
            let _ = monitor
                .xruns
                .try_update(Relaxed, Relaxed, |v| Some(v.saturating_add(n)));
        }
    }
}
trait Output {
    type Stream;
    fn open(
        &mut self,
        lease: Lease<Renderer>,
        signals: Arc<Signals>,
        rate: &mut u32,
    ) -> Option<Self::Stream>;
    fn drain(&self, _stream: &mut Self::Stream) {}
    fn changed(&self, stream: &mut Self::Stream, rerouted: bool) -> bool;
    fn wait(&mut self, delay: Duration) {
        thread::park_timeout(delay);
    }
}
struct SystemOutput;
struct Live {
    _stream: cpal::Stream,
    id: Option<cpal::DeviceId>,
    rate: u32,
    errors: rtrb::Consumer<cpal::Error>,
}
impl Output for SystemOutput {
    type Stream = Live;
    fn open(
        &mut self,
        mut lease: Lease<Renderer>,
        signals: Arc<Signals>,
        rate: &mut u32,
    ) -> Option<Live> {
        let device = cpal::default_host().default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let config = supported.config();
        let channels = config.channels;
        if channels == 0 || config.sample_rate == 0 {
            return None;
        }
        let (mut tx, errors) = rtrb::RingBuffer::new(128);
        let on_error = move |error: cpal::Error| {
            signals.notify(error.kind());
            // Move CPAL-owned diagnostics off the driver thread.
            let _ = tx.push(error);
        };
        // Do not invalidate scheduled events when a candidate device refuses
        // build/play. Publish the renderer only after committing the new rate.
        let (mut start, mut pending) = rtrb::RingBuffer::<Lease<Renderer>>::new(1);
        let mut active = None;
        macro_rules! build {
            ($sample:ty) => {
                device
                    .build_output_stream(
                        config,
                        move |out: &mut [$sample], _| {
                            if active.is_none() {
                                active = pending.pop().ok();
                            }
                            if let Some(owner) = &mut active {
                                owner.render(out, channels);
                            } else {
                                out.fill(<$sample as cpal::Sample>::EQUILIBRIUM);
                            }
                        },
                        on_error,
                        Some(Duration::from_secs(1)),
                    )
                    .ok()?
            };
        }
        use cpal::SampleFormat::*;
        let next = config.sample_rate;
        let stream = match supported.sample_format() {
            F32 => build!(f32),
            F64 => build!(f64),
            I16 => build!(i16),
            U16 => build!(u16),
            I24 => build!(cpal::I24),
            I32 => build!(i32),
            _ => return None,
        };
        stream.play().ok()?;
        lease.change_rate(rate, next)?;
        start.push(lease).ok()?;
        Some(Live {
            _stream: stream,
            id: device.id().ok(),
            rate: *rate,
            errors,
        })
    }
    fn drain(&self, stream: &mut Live) {
        while stream.errors.pop().is_ok() {}
    }
    fn changed(&self, stream: &mut Live, rerouted: bool) -> bool {
        // DeviceChanged denotes an automatically rerouted live stream. On hosts
        // without that notification, follow default device changes ourselves.
        if !rerouted && cfg!(target_os = "macos") {
            return false;
        }
        let Some(device) = cpal::default_host().default_output_device() else {
            return true;
        };
        let id = device.id().ok();
        if rerouted {
            stream.id.clone_from(&id);
        }
        id.zip(stream.id.as_ref()).is_some_and(|(a, b)| a != *b)
            || device
                .default_output_config()
                .is_ok_and(|c| c.sample_rate() != stream.rate)
    }
}
#[derive(Default)]
struct Retry(u8);
impl Retry {
    fn next(&mut self) -> Duration {
        let delay = Duration::from_millis((100u64 << self.0).min(2000));
        self.0 = (self.0 + 1).min(5);
        delay
    }
}
fn run(mut renderer: Renderer, monitor: &Monitor, mut output: impl Output) {
    let mut rate = MOCK_SAMPLE_RATE;
    let mut silent = super::SilentClock::default();
    let mut retry = Retry::default();
    let mut first = true;
    while !monitor.stop.load(Acquire) {
        monitor.retry_now.store(false, Release);
        let (lease, mut returned) = Lease::new(renderer);
        let signals = Arc::new(Signals::default());
        let stream = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            output.open(lease, signals.clone(), &mut rate)
        }))
        .ok()
        .flatten();
        if let Some(mut stream) = stream {
            if !first {
                increment(&monitor.reopens);
            }
            first = false;
            monitor.connected_once.store(true, Release);
            monitor.running.store(true, Release);
            let mut polls = 0u32;
            while !monitor.stop.load(Acquire) && !signals.lost.load(Acquire) && returned.is_empty()
            {
                output.wait(Duration::from_millis(50));
                signals.drain(monitor);
                output.drain(&mut stream);
                polls = polls.wrapping_add(1);
                let rerouted = signals.rerouted.swap(false, AcqRel);
                if polls.is_multiple_of(20) {
                    retry = Retry::default();
                }
                if (rerouted || polls.is_multiple_of(20)) && output.changed(&mut stream, rerouted) {
                    break;
                }
            }
            monitor.running.store(false, Release);
            drop(stream);
        } else {
            increment(&monitor.failures);
            first = false;
        }
        signals.drain(monitor);
        loop {
            if let Ok(r) = returned.pop() {
                renderer = r;
                break;
            }
            // An asynchronous closure can publish and disconnect between pop
            // and the abandonment check. Re-read before declaring it gone.
            if returned.is_abandoned() && returned.is_empty() {
                return;
            }
            if monitor.stop.load(Acquire) {
                return;
            }
            output.wait(Duration::from_millis(2));
        }
        if !monitor.stop.load(Acquire) {
            let delay = retry.next();
            if monitor.startup_mock() {
                // Host time drives the startup mock. Once an actual stream has
                // played, unplug freezes its graph until the next route opens.
                let mut remaining = delay;
                while !remaining.is_zero()
                    && !monitor.stop.load(Acquire)
                    && !monitor.retry_now.load(Acquire)
                {
                    let slice = remaining.min(Duration::from_millis(20));
                    output.wait(slice);
                    remaining -= slice;
                    let elapsed = Duration::from_nanos(monitor.silent_ns.swap(0, Acquire));
                    silent.advance(&mut renderer, rate, elapsed.min(Duration::from_millis(250)));
                }
            } else {
                output.wait(delay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AudioMixer,
        backend::OutputBackend,
        test_allocations::{CallbackCounts, measure_callback},
    };
    fn detach(mixer: &mut AudioMixer) -> Renderer {
        let OutputBackend::Mock(manager) = &mut mixer.backend else {
            unreachable!()
        };
        manager
            .backend_mut()
            .renderer
            .take()
            .unwrap()
            .into_inner()
            .unwrap()
    }
    struct Script<'a> {
        monitor: &'a Monitor,
        attempts: usize,
        failures: usize,
        cycles: usize,
        route: ErrorKind,
    }
    impl Output for Script<'_> {
        type Stream = Lease<Renderer>;
        fn open(
            &mut self,
            mut lease: Self::Stream,
            signals: Arc<Signals>,
            rate: &mut u32,
        ) -> Option<Self::Stream> {
            self.attempts += 1;
            if self.attempts <= self.failures {
                return None;
            }
            let next = if self.attempts.is_multiple_of(2) {
                44100
            } else {
                48000
            };
            let mut pcm = [0f32; 256];
            assert_eq!(
                measure_callback(|| {
                    lease.change_rate(rate, next);
                    lease.render(&mut pcm, 2);
                }),
                CallbackCounts::default()
            );
            signals.notify(self.route);
            signals.notify(ErrorKind::Xrun);
            Some(lease)
        }
        fn changed(&self, _: &mut Self::Stream, _: bool) -> bool {
            false
        }
        fn wait(&mut self, _: Duration) {
            if self.attempts >= self.cycles {
                self.monitor.stop.store(true, Release);
            }
        }
    }
    fn simulate(failures: usize, cycles: usize, route: ErrorKind) -> (AudioMixer, Monitor) {
        let monitor = Monitor::default();
        let mut mixer = AudioMixer::mock().unwrap();
        let epoch = mixer.audio_epoch();
        run(
            detach(&mut mixer),
            &monitor,
            Script {
                monitor: &monitor,
                attempts: 0,
                failures,
                cycles,
                route,
            },
        );
        assert_eq!(mixer.audio_epoch(), epoch);
        assert!(!monitor.running.load(Relaxed));
        (mixer, monitor)
    }
    #[test]
    fn a01_startup_unavailable() {
        let (_, s) = simulate(1, 1, ErrorKind::DeviceNotAvailable);
        assert!(s.error().is_some());
        assert!(s.startup_mock());
    }
    #[test]
    fn a02_route_is_not_loss() {
        let s = Signals::default();
        s.notify(ErrorKind::DeviceChanged);
        assert!(s.rerouted.load(Relaxed));
        assert!(!s.lost.load(Relaxed));
        assert_eq!(s.xruns.load(Relaxed), 0);
    }
    #[test]
    fn a03_invalidated() {
        let (_, s) = simulate(0, 2, ErrorKind::StreamInvalidated);
        assert_eq!(s.reopens.load(Relaxed), 1);
        assert_eq!(s.xruns.load(Relaxed), 2);
    }
    #[test]
    fn a04_replug() {
        let (_, s) = simulate(6, 7, ErrorKind::DeviceNotAvailable);
        assert_eq!(s.failures.load(Relaxed), 6);
        assert_eq!(s.reopens.load(Relaxed), 1);
    }
    #[test]
    fn a05_bounded() {
        let mut r = Retry::default();
        for ms in [100, 200, 400, 800, 1600, 2000, 2000] {
            assert_eq!(r.next(), Duration::from_millis(ms));
        }
    }
    #[test]
    fn a06_rate_roundtrip() {
        let mut mixer = AudioMixer::mock().unwrap();
        let (mut lease, _rx) = Lease::new(detach(&mut mixer));
        let mut rate = 48000;
        for next in [44100, 48000] {
            lease.change_rate(&mut rate, next).unwrap();
            assert_eq!(mixer.backend_diagnostics().sample_rate, next);
        }
    }
    #[test]
    fn a07_no_activity_timeout() {
        let (_, s) = simulate(0, 1, ErrorKind::DeviceChanged);
        assert_eq!(s.reopens.load(Relaxed), 0);
        assert_eq!(s.failures.load(Relaxed), 0);
    }
    #[test]
    fn a09_xruns() {
        let s = Signals::default();
        let m = Monitor::default();
        s.notify(ErrorKind::Xrun);
        s.notify(ErrorKind::DeviceChanged);
        s.drain(&m);
        s.drain(&m);
        assert_eq!(m.xruns.load(Relaxed), 1);
    }
    #[test]
    fn a10_stop_during_backoff() {
        let (_, s) = simulate(100, 3, ErrorKind::DeviceNotAvailable);
        assert_eq!(s.failures.load(Relaxed), 3);
    }
    #[test]
    fn a11_a17_storm_one_renderer() {
        let (_, s) = simulate(0, 100, ErrorKind::DeviceNotAvailable);
        assert_eq!(s.reopens.load(Relaxed), 99);
        assert_eq!(s.xruns.load(Relaxed), 100);
        assert_eq!(s.failures.load(Relaxed), 0);
    }
}
