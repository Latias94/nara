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
    time::{Duration, Instant},
};

#[test]
fn fallback_keeps_failures_without_claiming_xruns() {
    let m = Monitor::default();
    m.failures.store(2, Relaxed);
    let d = m.snapshot(AudioBackendDiagnostics::new(
        crate::AudioOutput::Mock,
        48000,
        0,
    ));
    assert_eq!(d.measured_underruns(), None);
    assert_eq!(d.reopen_failures, Some(2));
    m.running.store(true, Release);
    let d = m.snapshot(AudioBackendDiagnostics::new(
        crate::AudioOutput::Device,
        48000,
        0,
    ));
    assert_eq!(d.measured_underruns(), Some(0));
}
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
        d.underruns_measured =
            d.native_connected == Some(true) && d.output == crate::AudioOutput::Device;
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
    fn take_silent_slice(&self) -> Duration {
        const SLICE_NS: u64 = 250_000_000;
        let before = self
            .silent_ns
            .try_update(AcqRel, Acquire, |v| Some(v.saturating_sub(SLICE_NS)))
            .unwrap();
        Duration::from_nanos(before.min(SLICE_NS))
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
    started: AtomicBool,
    callbacks: AtomicU64,
    backend_errors: AtomicU64,
    dropped_errors: AtomicU64,
    lost: AtomicBool,
    rerouted: AtomicBool,
    xruns: AtomicU64,
}
impl Signals {
    fn data_callback(&self) {
        if self.callbacks.fetch_add(1, Relaxed) == 0 {
            self.started.store(true, Release);
        }
    }
    fn notify(&self, kind: ErrorKind) {
        match kind {
            ErrorKind::Xrun => increment(&self.xruns),
            ErrorKind::DeviceChanged => self.rerouted.store(true, Release),
            ErrorKind::DeviceNotAvailable
            | ErrorKind::StreamInvalidated
            | ErrorKind::HostUnavailable => self.lost.store(true, Release),
            _ => {
                increment(&self.backend_errors);
                // WASAPI can reject Start after play() has returned success.
                if !self.started.load(Acquire) {
                    self.lost.store(true, Release);
                }
            }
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
const ERROR_CAPACITY: usize = 256;
const START_TIMEOUT: Duration = Duration::from_secs(2);
fn error_callback(
    signals: Arc<Signals>,
) -> (
    impl FnMut(cpal::Error) + Send + 'static,
    rtrb::Consumer<cpal::Error>,
) {
    let (mut tx, errors) = rtrb::RingBuffer::new(ERROR_CAPACITY);
    let control = thread::current();
    (
        move |error: cpal::Error| {
            signals.notify(error.kind());
            // CPAL hands us an owned diagnostic, potentially with a heap string.
            // Normally the control thread drops it. Beyond 256 outstanding errors
            // the rejected value must drop here to keep memory and work bounded.
            if tx.push(error).is_err() {
                increment(&signals.dropped_errors);
            }
            control.unpark();
        },
        errors,
    )
}
fn drain_errors(errors: &mut rtrb::Consumer<cpal::Error>) -> usize {
    for count in 0..ERROR_CAPACITY {
        if errors.pop().is_err() {
            return count;
        }
    }
    ERROR_CAPACITY
}

// Require a burst without a single data callback. A paused device, isolated
// errors and an arbitrarily long interval of silence are all harmless.
struct Progress {
    callbacks: u64,
    errors: u64,
    since: Instant,
}
impl Progress {
    fn snapshot(signals: &Signals) -> Self {
        Self {
            callbacks: signals.callbacks.load(Acquire),
            errors: signals.backend_errors.load(Acquire),
            since: Instant::now(),
        }
    }
    fn check(&mut self, signals: &Signals) {
        let now = Self::snapshot(signals);
        if now.callbacks != self.callbacks
            || now.since.duration_since(self.since) >= Duration::from_secs(1)
        {
            *self = now;
        } else if now.errors.saturating_sub(self.errors) >= 8 {
            signals.lost.store(true, Release);
        }
    }
}
struct Starting<S> {
    stream: S,
    start: rtrb::Producer<Lease<Renderer>>,
    rate: u32,
}
trait Output {
    type Stream;
    fn open(&mut self, signals: Arc<Signals>) -> Option<Starting<Self::Stream>>;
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
    fn open(&mut self, signals: Arc<Signals>) -> Option<Starting<Live>> {
        let device = cpal::default_host().default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let config = supported.config();
        let channels = config.channels;
        if channels == 0 || config.sample_rate == 0 {
            return None;
        }
        let (on_error, errors) = error_callback(signals.clone());
        let (start, mut pending) = rtrb::RingBuffer::<Lease<Renderer>>::new(1);
        let mut active = None;
        macro_rules! build {
            ($sample:ty) => {
                device
                    .build_output_stream(
                        config,
                        move |out: &mut [$sample], _| {
                            signals.data_callback();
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
        Some(Starting {
            stream: Live {
                _stream: stream,
                id: device.id().ok(),
                rate: next,
                errors,
            },
            start,
            rate: next,
        })
    }
    fn drain(&self, stream: &mut Live) {
        drain_errors(&mut stream.errors);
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
fn confirm<O: Output>(
    output: &mut O,
    monitor: &Monitor,
    signals: Arc<Signals>,
    mut lease: Lease<Renderer>,
    rate: &mut u32,
) -> Option<O::Stream> {
    let mut candidate = output.open(signals.clone())?;
    let deadline = Instant::now() + START_TIMEOUT;
    while !monitor.stop.load(Acquire) && !signals.lost.load(Acquire) {
        if signals.started.load(Acquire) {
            if signals.lost.load(Acquire)
                || monitor.stop.load(Acquire)
                || candidate.start.is_abandoned()
            {
                return None;
            }
            lease.change_rate(rate, candidate.rate)?;
            candidate.start.push(lease).ok()?;
            return Some(candidate.stream);
        }
        if Instant::now() >= deadline {
            break;
        }
        output.drain(&mut candidate.stream);
        signals.drain(monitor);
        output.wait(Duration::from_millis(2));
    }
    None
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
            confirm(&mut output, monitor, signals.clone(), lease, &mut rate)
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
            let mut progress = Progress::snapshot(&signals);
            let mut probe = Instant::now();
            while !monitor.stop.load(Acquire) && !signals.lost.load(Acquire) && returned.is_empty()
            {
                progress.check(&signals);
                if signals.lost.load(Acquire) || monitor.stop.load(Acquire) {
                    break;
                }
                output.drain(&mut stream);
                signals.drain(monitor);
                let rerouted = signals.rerouted.swap(false, AcqRel);
                // Error wakes must not accelerate expensive device probes.
                let due = probe.elapsed() >= Duration::from_secs(1);
                if due {
                    probe = Instant::now();
                    retry = Retry::default();
                }
                if (rerouted || due) && output.changed(&mut stream, rerouted) {
                    break;
                }
                if !signals.lost.load(Acquire) && !monitor.stop.load(Acquire) {
                    output.wait(Duration::from_millis(50));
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
                    silent.advance(&mut renderer, rate, monitor.take_silent_slice());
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
        type Stream = (
            rtrb::Consumer<Lease<Renderer>>,
            Arc<Signals>,
            Option<Lease<Renderer>>,
        );
        fn open(&mut self, signals: Arc<Signals>) -> Option<Starting<Self::Stream>> {
            self.attempts += 1;
            if self.attempts <= self.failures {
                return None;
            }
            let rate = if self.attempts.is_multiple_of(2) {
                44100
            } else {
                48000
            };
            let (start, pending) = rtrb::RingBuffer::new(1);
            signals.data_callback();
            Some(Starting {
                stream: (pending, signals, None),
                rate,
                start,
            })
        }
        fn drain(&self, (pending, signals, active): &mut Self::Stream) {
            if active.is_none() {
                let mut lease = pending.pop().unwrap();
                let mut pcm = [0f32; 256];
                assert_eq!(
                    measure_callback(|| lease.render(&mut pcm, 2)),
                    CallbackCounts::default()
                );
                *active = Some(lease);
                signals.notify(ErrorKind::Xrun);
            }
            if self.route == ErrorKind::BackendError && self.attempts > 1 {
                signals.data_callback();
            } else {
                signals.notify(self.route);
            }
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

    #[test]
    fn stalled_backend_reopens_and_recovers() {
        let (mixer, m) = simulate(0, 2, ErrorKind::BackendError);
        assert_eq!(m.reopens.load(Acquire), 1);
        assert_eq!(m.failures.load(Acquire), 0);
        assert_eq!(mixer.backend_diagnostics().sample_rate, 44100);
        assert_eq!(m.xruns.load(Acquire), 2);
        let s = Signals::default();
        s.data_callback();
        let mut progress = Progress::snapshot(&s);
        for _ in 0..100 {
            s.notify(ErrorKind::BackendError);
            s.data_callback();
            progress.check(&s);
        }
        assert!(!s.lost.load(Acquire));
    }
    #[test]
    fn asynchronous_start_failure_keeps_mock_clock_and_rate() {
        struct FailedStart<'a>(&'a Monitor);
        impl Output for FailedStart<'_> {
            type Stream = (rtrb::Consumer<Lease<Renderer>>, Arc<Signals>);
            fn open(&mut self, signals: Arc<Signals>) -> Option<Starting<Self::Stream>> {
                let (start, rx) = rtrb::RingBuffer::new(1);
                // play() accepted, but the driver has not started yet.
                Some(Starting {
                    stream: (rx, signals),
                    start,
                    rate: 44100,
                })
            }
            fn drain(&self, stream: &mut Self::Stream) {
                stream.1.notify(ErrorKind::BackendError);
            }
            fn changed(&self, _: &mut Self::Stream, _: bool) -> bool {
                unreachable!()
            }
            fn wait(&mut self, _: Duration) {
                if self.0.startup_mock() && self.0.silent_ns.load(Acquire) == 0 {
                    self.0.stop.store(true, Release);
                }
            }
        }
        let m = Monitor::default();
        m.advance_mock(Duration::from_secs(1));
        let mut mixer = AudioMixer::mock().unwrap();
        let clip = crate::AudioClip::from_mono_f32(48000, &vec![0.5; 96000]).unwrap();
        let voice = mixer.play_one_shot(&clip, &crate::AudioBusId::SFX).unwrap();
        run(detach(&mut mixer), &m, FailedStart(&m));
        assert!(m.startup_mock());
        assert!(!m.connected_once.load(Acquire));
        assert_eq!(m.reopens.load(Acquire), 0);
        assert_eq!(m.failures.load(Acquire), 1);
        assert_eq!(mixer.backend_diagnostics().sample_rate, MOCK_SAMPLE_RATE);
        assert_eq!(m.silent_ns.load(Acquire), 0);
        assert!(voice.position() >= Duration::from_millis(990));
    }
    #[test]
    fn silent_debt_is_consumed_in_bounded_slices() {
        let m = Monitor::default();
        m.advance_mock(Duration::from_millis(1050));
        for ms in [250, 250, 250, 250, 50, 0] {
            assert_eq!(m.take_silent_slice(), Duration::from_millis(ms));
        }
    }
    #[test]
    fn error_burst_counts_overflow_and_bounds_each_drain() {
        let signals = Arc::new(Signals::default());
        let (mut send, mut rx) = error_callback(signals.clone());
        for _ in 0..ERROR_CAPACITY + 7 {
            send(cpal::Error::with_message(
                ErrorKind::Xrun,
                String::from("underrun"),
            ));
        }
        assert_eq!(signals.dropped_errors.load(Acquire), 7);
        assert_eq!(signals.xruns.load(Acquire), ERROR_CAPACITY as u64 + 7);
        assert_eq!(drain_errors(&mut rx), ERROR_CAPACITY);
        assert_eq!(drain_errors(&mut rx), 0);
    }
    #[test]
    fn shutdown_completes_while_driver_keeps_sending_errors() {
        struct Storm(std::sync::mpsc::Sender<Box<dyn FnMut(cpal::Error) + Send>>);
        impl Output for Storm {
            type Stream = (rtrb::Consumer<Lease<Renderer>>, rtrb::Consumer<cpal::Error>);
            fn open(&mut self, signals: Arc<Signals>) -> Option<Starting<Self::Stream>> {
                let (start, pending) = rtrb::RingBuffer::new(1);
                let (send, errors) = error_callback(signals.clone());
                signals.data_callback();
                self.0.send(Box::new(send)).unwrap();
                Some(Starting {
                    stream: (pending, errors),
                    start,
                    rate: MOCK_SAMPLE_RATE,
                })
            }
            fn drain(&self, stream: &mut Self::Stream) {
                drain_errors(&mut stream.1);
            }
            fn changed(&self, _: &mut Self::Stream, _: bool) -> bool {
                false
            }
        }
        let mut mixer = AudioMixer::mock().unwrap();
        let renderer = detach(&mut mixer);
        let m = Arc::new(Monitor::default());
        let worker = m.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let (done, completed) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            run(renderer, &worker, Storm(tx));
            done.send(()).unwrap();
        });
        let mut send = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            send(cpal::Error::new(ErrorKind::Xrun));
            if m.xruns.load(Acquire) >= 512 {
                m.stop.store(true, Release);
            }
            if completed.try_recv().is_ok() {
                break;
            }
            assert!(Instant::now() < deadline);
        }
        handle.join().unwrap();
        assert!(!m.running.load(Acquire));
    }
}
