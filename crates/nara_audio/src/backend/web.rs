use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    sync::{Arc, OnceLock},
    time::Duration,
};

use kira::backend::{Backend, Renderer};
use send_wrapper::SendWrapper;
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::{
    AudioContext, AudioContextOptions, AudioWorkletNode, AudioWorkletNodeOptions, Blob,
    BlobPropertyBag, Document, Event, EventTarget, MessageEvent, MessagePort, Performance, Url,
    VisibilityState, Window,
    js_sys::{
        Array, Float32Array, Promise, Reflect,
        futures::{JsFuture, spawn_local},
    },
};

use crate::stream::PcmPump;

use super::web_state::{
    AudioEpoch, AudioLifecycle, CHANNELS, CHUNK_SAMPLES, Command, ContextOp, ContextState,
    GestureAction, PCM_CHUNKS, PcmCredits, PendingTimeout, WorkletReport,
};

const PROCESSOR: &str = "nara-pcm-sink";
const SOURCE: &str = include_str!("worklet.js");
const UNLOCK_EVENTS: [&str; 5] = ["pointerdown", "pointerup", "keydown", "touchend", "click"];
const PROBE_MS: i32 = 250;

#[wasm_bindgen(
    inline_js = "export function ignore_rejection(promise) { promise.catch(() => {}); }"
)]
extern "C" {
    fn ignore_rejection(promise: JsValue);
}

pub(crate) struct WebAudioBackend {
    output: SendWrapper<Rc<RefCell<Output>>>,
    initial: SendWrapper<Option<Context>>,
    startup_error: Arc<OnceLock<String>>,
}

struct Output {
    epoch_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
    lifecycle: AudioLifecycle,
    rate: u32,
    renderer: Option<Renderer>,
    credits: PcmCredits,
    sink: Option<WorkletSink>,
    context: Option<Context>,
    hooks: Option<Hooks>,
    audio_session: Option<AudioSession>,
    document: Document,
    performance: Performance,
    startup_error: Arc<OnceLock<String>>,
    silent_clock: super::SilentClock,
}

pub(crate) struct WebMonitor(SendWrapper<Weak<RefCell<Output>>>);

impl WebMonitor {
    pub(super) fn now_ms(&self) -> u64 {
        if self.0.valid()
            && let Some(owner) = self.0.upgrade()
            && let Ok(out) = owner.try_borrow()
        {
            return out.performance.now() as u64;
        }
        0
    }
    pub(super) fn ready(&self) -> bool {
        self.0.valid()
            && self
                .0
                .upgrade()
                .is_some_and(|owner| owner.try_borrow().is_ok_and(|out| out.lifecycle.can_pump()))
    }
    pub(super) fn snapshot(
        &self,
        base: crate::AudioBackendDiagnostics,
    ) -> crate::AudioBackendDiagnostics {
        if !self.0.valid() {
            return base;
        }
        let Some(owner) = self.0.upgrade() else {
            return base;
        };
        let Ok(output) = owner.try_borrow() else {
            return base;
        };
        let context = output.context.as_ref();
        let state = context.map_or(ContextState::Closed, Context::state);
        let active = state != ContextState::Closed
            && output.sink.as_ref().is_some_and(|sink| sink.node.is_some());
        let latency = |name| {
            context
                .and_then(|c| property(c.audio.as_ref(), name))
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
        };
        let mut snapshot = output.credits.snapshot(
            base,
            state,
            active,
            latency("baseLatency").unwrap_or(0.) + latency("outputLatency").unwrap_or(0.),
        );
        if latency("outputLatency").is_none() {
            snapshot.estimated_output_latency_ms = None;
        }
        snapshot
    }
}

impl WebAudioBackend {
    pub(super) fn bind_epoch(&mut self, counter: Arc<std::sync::atomic::AtomicU64>) {
        self.output.borrow_mut().epoch_counter = Some(counter);
    }
    pub(super) fn recover(&mut self) {
        if self.output.valid()
            && let Ok(mut out) = self.output.try_borrow_mut()
        {
            let epoch = out.lifecycle.epoch();
            out.fail(&self.output, epoch, "WebAudio output recovery requested");
        }
    }
    pub(super) fn monitor(&self) -> WebMonitor {
        WebMonitor(SendWrapper::new(Rc::downgrade(&self.output)))
    }

    pub(super) fn set_target(&mut self, frames: usize) -> Option<usize> {
        if !self.output.valid() {
            return None;
        }
        let mut output = self.output.try_borrow_mut().ok()?;
        let effective = output.credits.set_target(frames);
        output.pump(&self.output);
        Some(effective)
    }

    pub(super) fn startup_error(&self) -> Arc<OnceLock<String>> {
        Arc::clone(&self.startup_error)
    }

    pub(super) fn attach_pump(&mut self, pump: PcmPump) {
        self.output.borrow_mut().silent_clock.pump = pump;
    }
    pub(super) fn graph_boundary(&mut self) {
        if self.output.valid()
            && let Ok(mut output) = self.output.try_borrow_mut()
            && let Some(renderer) = &mut output.renderer
        {
            renderer.on_start_processing();
        }
    }
    pub(super) fn advance_mock(&mut self, elapsed: Duration) {
        let mut output = self.output.borrow_mut();
        let Output {
            renderer,
            rate,
            silent_clock,
            ..
        } = &mut *output;
        if let Some(renderer) = renderer {
            silent_clock.advance(renderer, *rate, elapsed);
        }
    }
}

impl Backend for WebAudioBackend {
    type Settings = ();
    type Error = String;

    fn setup(_: Self::Settings, _: usize) -> Result<(Self, u32), Self::Error> {
        let window = web_sys::window().ok_or("WebAudio requires a browser window")?;
        let document = window
            .document()
            .ok_or("WebAudio requires a browser document")?;
        let performance = window
            .performance()
            .ok_or("WebAudio requires a monotonic clock")?;
        let audio_session = AudioSession::playback(&window);
        let initial = Context::new(None)?;
        let rate = initial.audio.sample_rate().round();
        if !(1.0..=f64::from(u32::MAX)).contains(&f64::from(rate)) {
            return Err(format!("WebAudio reported an invalid sample rate ({rate})"));
        }
        initial
            .audio
            .audio_worklet()
            .map_err(|error| web_error("accessing AudioWorklet", error))?;
        let rate = rate as u32;
        let startup_error = Arc::new(OnceLock::new());
        Ok((
            Self {
                output: SendWrapper::new(Rc::new(RefCell::new(Output {
                    epoch_counter: None,
                    lifecycle: AudioLifecycle::new(),
                    rate,
                    renderer: None,
                    credits: PcmCredits::new(),
                    sink: None,
                    context: None,
                    hooks: None,
                    audio_session,
                    document,
                    performance,
                    startup_error: Arc::clone(&startup_error),
                    silent_clock: super::SilentClock::default(),
                }))),
                initial: SendWrapper::new(Some(initial)),
                startup_error,
            },
            rate,
        ))
    }

    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        let initial =
            Option::take(&mut self.initial).ok_or("WebAudio output is already started")?;
        let hooks = match Hooks::install(&self.output) {
            Ok(hooks) => hooks,
            Err(error) => {
                self.output.borrow_mut().shutdown(&self.output);
                return Err(error);
            }
        };
        let mut output = self.output.borrow_mut();
        output.renderer = Some(renderer);
        let epoch = output.lifecycle.epoch();
        if let Err(error) = output.attach(&self.output, epoch, initial) {
            output.shutdown(&self.output);
            return Err(error);
        }
        output.hooks = Some(hooks);
        Ok(())
    }
}

impl Drop for WebAudioBackend {
    fn drop(&mut self) {
        self.output.borrow_mut().shutdown(&self.output);
    }
}

type Owner = Rc<RefCell<Output>>;

impl Output {
    fn attach(&mut self, owner: &Owner, epoch: AudioEpoch, context: Context) -> Result<(), String> {
        if !self.lifecycle.attach(epoch, context.state()) {
            return Err("WebAudio rejected a stale context".into());
        }
        if let Some(counter) = &self.epoch_counter {
            counter.store(epoch.get(), std::sync::atomic::Ordering::Release);
        }
        self.credits.begin_epoch();
        let context = &self.context.insert(context).audio;
        if context.sample_rate().round() as u32 != self.rate {
            return Err("WebAudio could not restore the original mixer sample rate".into());
        }
        let url = ModuleUrl::new()?;
        let state_owner = Rc::downgrade(owner);
        let listener = Listener::new(context.as_ref(), "statechange", move |_| {
            with_output(&state_owner, |output, owner| {
                output.refresh_state(owner, epoch)
            });
        })?;
        let worklet = context
            .audio_worklet()
            .map_err(|error| web_error("accessing AudioWorklet", error))?;
        let loaded = worklet
            .add_module(&url.0)
            .map_err(|error| web_error("loading the worklet module", error))?;
        self.sink = Some(WorkletSink {
            node: None,
            _state_listener: listener,
            _url: url,
        });
        let weak = Rc::downgrade(owner);
        spawn_local(async move {
            let loaded = JsFuture::from(loaded).await;
            with_output(&weak, |output, owner| {
                if !output.lifecycle.accepts(epoch) {
                    return;
                }
                let result = loaded
                    .map_err(|error| web_error("loading the worklet module", error))
                    .and_then(|_| output.connect(owner, epoch));
                if let Err(error) = result {
                    output.fail_start(owner, error);
                }
            });
        });
        Ok(())
    }

    fn connect(&mut self, owner: &Owner, epoch: AudioEpoch) -> Result<(), String> {
        let (Some(sink), Some(context)) = (&mut self.sink, &self.context) else {
            return Err("WebAudio has no context to connect".into());
        };
        let node = SinkNode::new(owner, epoch, &context.audio, self.credits.consumed())?;
        sink.node = Some(node);
        self.lifecycle.ready(
            epoch,
            self.performance.now(),
            self.credits.consumed_frames(),
        );
        self.refresh_state(owner, epoch);
        Ok(())
    }

    fn refresh_state(&mut self, owner: &Owner, epoch: AudioEpoch) {
        if !self.lifecycle.accepts(epoch) {
            return;
        }
        let state = self
            .context
            .as_ref()
            .map_or(ContextState::Closed, Context::state);
        if state == ContextState::Closed {
            self.fail_start(owner, "WebAudio context closed".into());
        } else {
            self.lifecycle.context_changed(
                epoch,
                state,
                self.performance.now(),
                self.credits.consumed_frames(),
            );
            self.pump(owner);
        }
    }

    fn resume_from_gesture(&mut self, owner: &Owner) {
        let epoch = self.lifecycle.epoch();
        if self.lifecycle.accepts(epoch) {
            self.refresh_state(owner, epoch);
            if !self.lifecycle.accepts(epoch) {
                return;
            }
        }
        let now = self.performance.now();
        let mut action = self.lifecycle.gesture(
            true,
            now,
            self.credits.consumed_frames(),
            self.credits.in_flight(),
        );
        if let Some(GestureAction::Open(epoch)) = action {
            if let Err(error) =
                Context::new(Some(self.rate)).and_then(|context| self.attach(owner, epoch, context))
            {
                self.fail_start(owner, error);
                return;
            }
            // Invoke resume in the same trusted event that created the new context.
            action = self.lifecycle.gesture(
                true,
                now,
                self.credits.consumed_frames(),
                self.credits.in_flight(),
            );
        }
        if let Some(GestureAction::Command(command)) = action {
            self.run_command(owner, command);
        }
    }

    fn tick(&mut self, owner: &Owner) {
        let epoch = self.lifecycle.epoch();
        let visible = self.document.visibility_state() == VisibilityState::Visible;
        let now = self.performance.now();
        if let Some(timeout) = self.lifecycle.pending_timeout(epoch, visible, now) {
            let message = match timeout {
                PendingTimeout::WorkletLoad => "WebAudio worklet module loading timed out",
                PendingTimeout::ContextClose => "WebAudio context closing timed out",
            };
            self.fail_start(owner, message.into());
            return;
        }
        self.refresh_state(owner, epoch);
        if let Some(command) = self.lifecycle.observe(
            epoch,
            visible,
            now,
            self.credits.consumed_frames(),
            self.credits.in_flight(),
        ) {
            self.run_command(owner, command);
        }
    }

    fn run_command(&mut self, owner: &Owner, command: Command) {
        let request = match (command.op, &self.context) {
            (ContextOp::Close, _) => {
                self.sink = None;
                self.context
                    .take()
                    .ok_or_else(|| JsValue::from_str("audio context is missing"))
                    .and_then(Context::close)
            }
            (ContextOp::Suspend, Some(context)) => context.audio.suspend().map(Some),
            (ContextOp::Resume, Some(context)) => context.audio.resume().map(Some),
            (_, None) => Err(JsValue::from_str("audio context is missing")),
        };
        match request {
            Ok(Some(promise)) => {
                let weak = Rc::downgrade(owner);
                spawn_local(async move {
                    let result = JsFuture::from(promise).await.map(|_| ());
                    with_output(&weak, |output, owner| {
                        output.command_finished(owner, command, result);
                    });
                });
            }
            result => self.command_finished(owner, command, result.map(|_| ())),
        }
    }

    fn command_finished(&mut self, owner: &Owner, command: Command, result: Result<(), JsValue>) {
        if command.op == ContextOp::Close {
            if self.lifecycle.close_finished(command.epoch, result.is_ok())
                && let Err(error) = result
            {
                self.fail_start(owner, web_error("closing the audio context", error));
            }
            return;
        }
        if let Some(next) = self.lifecycle.playback_finished(
            command,
            result.is_ok(),
            self.document.visibility_state() == VisibilityState::Visible,
            self.performance.now(),
            self.credits.consumed_frames(),
        ) {
            self.run_command(owner, next);
        }
        self.refresh_state(owner, command.epoch);
    }

    fn fail(&mut self, owner: &Owner, epoch: AudioEpoch, message: &str) {
        if !self.lifecycle.accepts(epoch) {
            return;
        }
        if !self.lifecycle.can_retry() {
            self.fail_start(owner, message.to_owned());
        } else if let Some(close) = self.lifecycle.failed(epoch, self.performance.now()) {
            report(message);
            self.run_command(owner, close);
        }
    }

    fn fail_start(&mut self, owner: &Owner, message: String) {
        report(&message);
        let _ = self.startup_error.set(message);
        self.shutdown(owner);
    }

    fn shutdown(&mut self, owner: &Owner) {
        self.hooks = None;
        if let Some(close) = self.lifecycle.shutdown() {
            self.run_command(owner, close);
        }
        self.audio_session = None;
    }

    fn returned(&mut self, owner: &Owner, epoch: AudioEpoch, event: MessageEvent) {
        if !self.lifecycle.accepts(epoch) {
            return;
        }
        let Ok(message) = event.data().dyn_into::<Array>() else {
            return;
        };
        let integer = |index| {
            message.get(index).as_f64().filter(|value| {
                (0.0..=9_007_199_254_740_991.0).contains(value) && value.fract() == 0.0
            })
        };
        let Some(sequence) = integer(0).map(|value| value as u64) else {
            return;
        };
        if message.length() == 5 {
            if let (Some(offset), Some(silent), Some(episodes), Some(fill)) =
                (integer(1), integer(2), integer(3), integer(4))
            {
                self.credits.observe_report(
                    &self.lifecycle,
                    epoch,
                    WorkletReport {
                        sequence,
                        offset: offset as usize,
                        underrun_frames: silent as u64,
                        underrun_count: episodes as u64,
                        buffered_frames: fill as usize,
                    },
                );
            }
            return;
        }
        if message.length() != 3 {
            return;
        }
        let Ok(buffer) = message.get(1).dyn_into::<Float32Array>() else {
            return;
        };
        if buffer.length() as usize != CHUNK_SAMPLES || !self.credits.acknowledge(sequence) {
            return;
        }
        if let Some(node) = self.sink.as_mut().and_then(|sink| sink.node.as_mut()) {
            node.free.push(buffer);
        }
        self.refresh_state(owner, epoch);
    }

    fn pump(&mut self, owner: &Owner) {
        if !self.lifecycle.can_pump() {
            return;
        }
        let Some(node) = self.sink.as_mut().and_then(|sink| sink.node.as_mut()) else {
            return;
        };
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let mut work = crate::stream::DecodeBudget::default();
        while let Some(buffer) = node.free.pop() {
            let Some((sequence, offset, samples)) = self.credits.next(|samples| {
                renderer.on_start_processing();
                for block in samples.chunks_mut(super::BLOCK_FRAMES * CHANNELS) {
                    self.silent_clock.pump.fill_with(&mut work);
                    renderer.process(block, CHANNELS as u16);
                }
            }) else {
                node.free.push(buffer);
                break;
            };
            buffer.copy_from(samples);
            let message = Array::of3(
                &JsValue::from_f64(sequence as f64),
                buffer.as_ref(),
                &JsValue::from_f64(offset as f64),
            );
            let transfer = Array::of1(buffer.buffer().as_ref());
            if let Err(error) = node
                .port
                .post_message_with_transferable(&message, &transfer)
            {
                self.fail(
                    owner,
                    self.lifecycle.epoch(),
                    &web_error("sending a PCM chunk", error),
                );
                break;
            }
            self.credits.mark_sent();
        }
    }
}

struct Context {
    audio: AudioContext,
    close_started: bool,
}

impl Context {
    fn new(rate: Option<u32>) -> Result<Self, String> {
        let audio = match rate {
            Some(rate) => {
                let options = AudioContextOptions::new();
                options.set_sample_rate(rate as f32);
                AudioContext::new_with_context_options(&options)
            }
            None => AudioContext::new(),
        }
        .map_err(|error| web_error("creating an audio context", error))?;
        Ok(Self {
            audio,
            close_started: false,
        })
    }

    fn state(&self) -> ContextState {
        let state = property(self.audio.as_ref(), "state");
        match state.as_ref().and_then(JsValue::as_string).as_deref() {
            Some("running") => ContextState::Running,
            Some("interrupted") => ContextState::Interrupted,
            Some("closed") => ContextState::Closed,
            _ => ContextState::Suspended,
        }
    }

    fn close(mut self) -> Result<Option<Promise>, JsValue> {
        self.close_started = true;
        self.close_if_open()
    }

    fn close_if_open(&self) -> Result<Option<Promise>, JsValue> {
        if self.state() == ContextState::Closed {
            Ok(None)
        } else {
            self.audio.close().map(Some)
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if !self.close_started
            && let Ok(Some(promise)) = self.close_if_open()
        {
            ignore_rejection(promise.into());
        }
    }
}

struct ModuleUrl(String);

impl ModuleUrl {
    fn new() -> Result<Self, String> {
        let parts = Array::of1(&JsValue::from_str(SOURCE));
        let options = BlobPropertyBag::new();
        options.set_type("text/javascript");
        let blob = Blob::new_with_str_sequence_and_options(&parts, &options)
            .map_err(|error| web_error("creating the worklet Blob", error))?;
        Url::create_object_url_with_blob(&blob)
            .map(Self)
            .map_err(|error| web_error("creating the worklet URL", error))
    }
}

impl Drop for ModuleUrl {
    fn drop(&mut self) {
        let _ = Url::revoke_object_url(&self.0);
    }
}

struct WorkletSink {
    node: Option<SinkNode>,
    _state_listener: Listener,
    _url: ModuleUrl,
}

struct SinkNode {
    node: AudioWorkletNode,
    port: MessagePort,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _error: Listener,
    free: Vec<Float32Array>,
}

impl SinkNode {
    fn new(
        owner: &Owner,
        epoch: AudioEpoch,
        context: &AudioContext,
        first: u64,
    ) -> Result<Self, String> {
        let options = AudioWorkletNodeOptions::new();
        options.set_number_of_inputs(0);
        options.set_number_of_outputs(1);
        options.set_output_channel_count(&Array::of1(&JsValue::from_f64(CHANNELS as f64)));
        let config = Array::of3(
            &JsValue::from_f64(PCM_CHUNKS as f64),
            &JsValue::from_f64(CHUNK_SAMPLES as f64),
            &JsValue::from_f64(first as f64),
        );
        options.set_processor_options(Some(config.as_ref()));
        let node = AudioWorkletNode::new_with_options(context, PROCESSOR, &options)
            .map_err(|error| web_error("creating the worklet node", error))?;
        let weak = Rc::downgrade(owner);
        let error = Listener::new(node.as_ref(), "processorerror", move |_| {
            with_output(&weak, |output, owner| {
                output.fail(owner, epoch, "WebAudio worklet processing failed")
            });
        })?;
        let port = node
            .port()
            .map_err(|error| web_error("opening the worklet port", error))?;
        let weak = Rc::downgrade(owner);
        let message = Closure::<dyn FnMut(MessageEvent)>::own_assert_unwind_safe(move |event| {
            with_output(&weak, |output, owner| output.returned(owner, epoch, event));
        });
        port.set_onmessage(Some(message.as_ref().unchecked_ref()));
        let result = Self {
            node,
            port,
            _message: message,
            _error: error,
            free: (0..PCM_CHUNKS)
                .map(|_| Float32Array::new_with_length(CHUNK_SAMPLES as u32))
                .collect(),
        };
        result
            .node
            .connect_with_audio_node(&context.destination())
            .map_err(|error| web_error("connecting the worklet node", error))?;
        Ok(result)
    }
}

impl Drop for SinkNode {
    fn drop(&mut self) {
        self.port.set_onmessage(None);
        self.port.close();
        let _ = self.node.disconnect();
    }
}

struct Listener {
    target: EventTarget,
    event: &'static str,
    callback: Closure<dyn FnMut(Event)>,
}

impl Listener {
    fn new(
        target: &EventTarget,
        event: &'static str,
        callback: impl FnMut(Event) + 'static,
    ) -> Result<Self, String> {
        let callback = Closure::<dyn FnMut(Event)>::own_assert_unwind_safe(callback);
        target
            .add_event_listener_with_callback_and_bool(
                event,
                callback.as_ref().unchecked_ref(),
                true,
            )
            .map_err(|error| web_error("registering an event listener", error))?;
        Ok(Self {
            target: target.clone(),
            event,
            callback,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            self.event,
            self.callback.as_ref().unchecked_ref(),
            true,
        );
    }
}

struct Hooks {
    window: Window,
    interval: i32,
    _timer: Closure<dyn FnMut()>,
    _listeners: Vec<Listener>,
}

impl Hooks {
    fn install(owner: &Owner) -> Result<Self, String> {
        let window = web_sys::window().ok_or("WebAudio requires a browser window")?;
        let document = owner.borrow().document.clone();
        let mut listeners = Vec::with_capacity(UNLOCK_EVENTS.len() + 1);
        for event in UNLOCK_EVENTS {
            let weak = Rc::downgrade(owner);
            let activation_window = window.clone();
            listeners.push(Listener::new(window.as_ref(), event, move |input| {
                if trusted_activation(&activation_window, event, &input) {
                    with_output(&weak, Output::resume_from_gesture);
                }
            })?);
        }
        let weak = Rc::downgrade(owner);
        listeners.push(Listener::new(
            document.as_ref(),
            "visibilitychange",
            move |_| {
                with_output(&weak, Output::tick);
            },
        )?);
        let weak = Rc::downgrade(owner);
        let timer = Closure::<dyn FnMut()>::own_assert_unwind_safe(move || {
            with_output(&weak, Output::tick);
        });
        let interval = window
            .set_interval_with_callback_and_timeout_and_arguments_0(
                timer.as_ref().unchecked_ref(),
                PROBE_MS,
            )
            .map_err(|error| web_error("registering the audio watchdog", error))?;
        Ok(Self {
            window,
            interval,
            _timer: timer,
            _listeners: listeners,
        })
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        self.window.clear_interval_with_handle(self.interval);
    }
}

fn with_output(weak: &Weak<RefCell<Output>>, callback: impl FnOnce(&mut Output, &Owner)) {
    if let Some(owner) = weak.upgrade() {
        callback(&mut owner.borrow_mut(), &owner);
    }
}

struct AudioSession {
    session: JsValue,
    previous_type: JsValue,
}

impl AudioSession {
    fn playback(window: &Window) -> Option<Self> {
        let navigator = property(window.as_ref(), "navigator")?;
        let session = property(&navigator, "audioSession").filter(JsValue::is_object)?;
        let key = JsValue::from_str("type");
        let previous_type = Reflect::get(&session, &key).ok()?;
        let playback = JsValue::from_str("playback");
        if previous_type == playback || !Reflect::set(&session, &key, &playback).ok()? {
            return None;
        }
        Some(Self {
            session,
            previous_type,
        })
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        let key = JsValue::from_str("type");
        if Reflect::get(&self.session, &key).is_ok_and(|current| current == "playback") {
            let _ = Reflect::set(&self.session, &key, &self.previous_type);
        }
    }
}

fn trusted_activation(window: &Window, name: &str, event: &Event) -> bool {
    if !event.is_trusted() {
        return false;
    }
    // Touch and pen pointerdown precede activation, so wait for their release event.
    if name == "pointerdown"
        && property(event.as_ref(), "pointerType")
            .and_then(|kind| kind.as_string())
            .is_some_and(|kind| kind != "mouse")
    {
        return false;
    }
    property(window.as_ref(), "navigator")
        .and_then(|navigator| property(&navigator, "userActivation"))
        .and_then(|activation| property(&activation, "isActive"))
        .and_then(|active| active.as_bool())
        .unwrap_or(true)
}

fn property(target: &JsValue, name: &str) -> Option<JsValue> {
    Reflect::get(target, &JsValue::from_str(name)).ok()
}

fn web_error(operation: &str, error: JsValue) -> String {
    format!("WebAudio {operation} failed ({error:?})")
}

fn report(error: &str) {
    web_sys::console::error_1(&JsValue::from_str(error));
}
