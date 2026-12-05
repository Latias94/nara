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
    BlobPropertyBag, Document, Event, EventTarget, MessageEvent, MessagePort, Url, VisibilityState,
    Window,
    js_sys::{
        Array, Float32Array, Reflect,
        futures::{JsFuture, spawn_local},
    },
};

use crate::AudioClockMode;

use super::web_state::{
    AudioEpoch, AudioLifecycle, AudioState, CHANNELS, CHUNK_FRAMES, CHUNK_SAMPLES, ContextState,
    PCM_CHUNKS, PcmCredits,
};

const PROCESSOR: &str = "nara-pcm-sink";
const SOURCE: &str = include_str!("worklet.js");
const UNLOCK_EVENTS: [&str; 3] = ["pointerdown", "pointerup", "keydown"];
const PROBE_MS: i32 = 250;

#[wasm_bindgen(
    inline_js = "export function ignore_rejection(promise) { promise.catch(() => {}); }"
)]
extern "C" {
    fn ignore_rejection(promise: JsValue);
}

pub(crate) struct WebAudioBackend {
    output: SendWrapper<Rc<RefCell<Output>>>,
    hooks: SendWrapper<Option<Hooks>>,
    initial: SendWrapper<Option<Context>>,
    startup_error: Arc<OnceLock<String>>,
}

struct Output {
    lifecycle: AudioLifecycle,
    rate: u32,
    renderer: Option<Renderer>,
    credits: PcmCredits,
    sink: Option<EpochSink>,
    startup_error: Arc<OnceLock<String>>,
    silent_clock: super::SilentClock,
}

impl WebAudioBackend {
    pub(super) fn startup_error(&self) -> Arc<OnceLock<String>> {
        Arc::clone(&self.startup_error)
    }

    pub(super) fn advance_mock(&mut self, elapsed: Duration, clock: AudioClockMode) {
        let mut output = self.output.borrow_mut();
        let Output {
            renderer,
            rate,
            silent_clock,
            ..
        } = &mut *output;
        if let Some(renderer) = renderer {
            silent_clock.advance(renderer, *rate, elapsed, clock);
        }
    }
}

impl Backend for WebAudioBackend {
    type Settings = ();
    type Error = String;

    fn setup(_: Self::Settings, _: usize) -> Result<(Self, u32), Self::Error> {
        let initial = Context::new(None)?;
        let rate = initial.0.sample_rate().round();
        if !(1.0..=f64::from(u32::MAX)).contains(&f64::from(rate)) {
            return Err(format!("WebAudio reported an invalid sample rate ({rate})"));
        }
        initial
            .0
            .audio_worklet()
            .map_err(|error| web_error("accessing AudioWorklet", error))?;
        let rate = rate as u32;
        let startup_error = Arc::new(OnceLock::new());
        Ok((
            Self {
                output: SendWrapper::new(Rc::new(RefCell::new(Output {
                    lifecycle: AudioLifecycle::new(),
                    rate,
                    renderer: None,
                    credits: PcmCredits::new(),
                    sink: None,
                    startup_error: Arc::clone(&startup_error),
                    silent_clock: super::SilentClock::default(),
                }))),
                initial: SendWrapper::new(Some(initial)),
                hooks: SendWrapper::new(None),
                startup_error,
            },
            rate,
        ))
    }

    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        let initial =
            Option::take(&mut self.initial).ok_or("WebAudio output is already started")?;
        let hooks = Hooks::install(&self.output)?;
        let mut output = self.output.borrow_mut();
        output.renderer = Some(renderer);
        let epoch = output.lifecycle.epoch();
        output.attach(&self.output, epoch, initial)?;
        *self.hooks = Some(hooks);
        Ok(())
    }
}

impl Drop for WebAudioBackend {
    fn drop(&mut self) {
        Option::take(&mut self.hooks);
        let mut output = self.output.borrow_mut();
        output.lifecycle.close();
        output.sink = None;
    }
}

type Owner = Rc<RefCell<Output>>;

impl Output {
    fn attach(&mut self, owner: &Owner, epoch: AudioEpoch, context: Context) -> Result<(), String> {
        let url = ModuleUrl::new()?;
        let worklet = context
            .0
            .audio_worklet()
            .map_err(|error| web_error("accessing AudioWorklet", error))?;
        let loaded = worklet
            .add_module(&url.0)
            .map_err(|error| web_error("loading the worklet module", error))?;
        let state_owner = Rc::downgrade(owner);
        let listener = Listener::new(context.0.as_ref(), "statechange", move |_| {
            with_output(&state_owner, |output, _| output.refresh_state(epoch));
        })?;
        if !self.lifecycle.attach(epoch, context.state()) {
            return Err("WebAudio rejected a stale context".into());
        }
        self.credits.begin_epoch();
        self.sink = Some(EpochSink {
            node: None,
            _state_listener: listener,
            _url: url,
            context,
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
                    output.fail_start(error);
                }
            });
        });
        Ok(())
    }

    fn connect(&mut self, owner: &Owner, epoch: AudioEpoch) -> Result<(), String> {
        let Some(sink) = self.sink.as_mut() else {
            return Err("WebAudio has no context to connect".into());
        };
        let node = SinkNode::new(owner, epoch, &sink.context.0, self.credits.consumed())?;
        sink.node = Some(node);
        self.lifecycle.ready(epoch);
        self.refresh_state(epoch);
        Ok(())
    }

    fn refresh_state(&mut self, epoch: AudioEpoch) {
        if !self.lifecycle.accepts(epoch) {
            return;
        }
        if let Some(sink) = &self.sink {
            self.lifecycle.context_changed(epoch, sink.context.state());
        }
        if self.lifecycle.state() == AudioState::Closed {
            self.fail_start("WebAudio context closed".into());
        } else {
            self.pump();
        }
    }

    fn resume_from_gesture(&mut self, owner: &Owner, now: f64) {
        let epoch = self.lifecycle.epoch();
        self.refresh_state(epoch);
        let rebuild = if self.sink.is_none() {
            self.lifecycle.retry()
        } else {
            self.lifecycle.gesture_rebuild(epoch, now)
        };
        if let Some(epoch) = rebuild {
            self.replace(owner, epoch, true);
        } else if self.lifecycle.gesture(epoch, true)
            && let Some(sink) = &self.sink
        {
            sink.context.resume();
        }
        self.refresh_state(self.lifecycle.epoch());
    }

    fn tick(&mut self, owner: &Owner, visible: bool, now: f64) {
        let epoch = self.lifecycle.epoch();
        self.refresh_state(epoch);
        let Some(sink) = &self.sink else { return };
        if let Some(next) = self.lifecycle.observe(
            epoch,
            visible,
            now,
            sink.context.0.current_time(),
            self.credits.consumed_frames(),
        ) {
            self.replace(owner, next, true);
        } else {
            self.pump();
        }
    }

    fn replace(&mut self, owner: &Owner, epoch: AudioEpoch, resume: bool) {
        self.sink = None;
        if let Err(error) =
            Context::new(Some(self.rate)).and_then(|context| self.attach(owner, epoch, context))
        {
            self.fail_start(error);
        } else if resume && let Some(sink) = &self.sink {
            sink.context.resume();
        }
    }

    fn fail(&mut self, epoch: AudioEpoch, message: &str) {
        if self.lifecycle.accepts(epoch) {
            if !self.lifecycle.can_retry() {
                self.fail_start(message.to_owned());
                return;
            }
            self.lifecycle.failed(epoch);
            self.sink = None;
            report(message);
        }
    }

    fn fail_start(&mut self, message: String) {
        self.lifecycle.close();
        self.sink = None;
        report(&message);
        let _ = self.startup_error.set(message);
    }

    fn returned(&mut self, epoch: AudioEpoch, event: MessageEvent) {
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
        if message.length() == 2 {
            if let Some(offset) = integer(1).filter(|&value| value < CHUNK_FRAMES as f64) {
                self.credits.progress(sequence, offset as usize);
            }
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
        self.refresh_state(epoch);
    }

    fn pump(&mut self) {
        let priming = self.lifecycle.state() != AudioState::Running;
        if priming && !(self.lifecycle.can_prime() && !self.credits.in_flight()) {
            return;
        }
        let Some(node) = self.sink.as_mut().and_then(|sink| sink.node.as_mut()) else {
            return;
        };
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        while let Some(buffer) = node.free.pop() {
            let Some((sequence, offset, samples)) = self.credits.next(|samples| {
                renderer.on_start_processing();
                renderer.process(samples, CHANNELS as u16);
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
                    self.lifecycle.epoch(),
                    &web_error("sending a PCM chunk", error),
                );
                break;
            }
            self.credits.mark_sent();
            if priming {
                break;
            }
        }
    }
}

struct Context(AudioContext);

impl Context {
    fn new(rate: Option<u32>) -> Result<Self, String> {
        let context = match rate {
            Some(rate) => {
                let options = AudioContextOptions::new();
                options.set_sample_rate(rate as f32);
                AudioContext::new_with_context_options(&options)
            }
            None => AudioContext::new(),
        }
        .map(Self)
        .map_err(|error| web_error("creating an audio context", error))?;
        if let Some(rate) = rate
            && context.0.sample_rate().round() as u32 != rate
        {
            return Err("WebAudio could not restore the original mixer sample rate".into());
        }
        Ok(context)
    }

    fn state(&self) -> ContextState {
        let state = Reflect::get(self.0.as_ref(), &JsValue::from_str("state")).ok();
        match state.as_ref().and_then(JsValue::as_string).as_deref() {
            Some("running") => ContextState::Running,
            Some("interrupted") => ContextState::Interrupted,
            Some("closed") => ContextState::Closed,
            _ => ContextState::Suspended,
        }
    }

    fn resume(&self) {
        if let Ok(promise) = self.0.resume() {
            ignore_rejection(promise.into());
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if self.state() != ContextState::Closed
            && let Ok(promise) = self.0.close()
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

struct EpochSink {
    node: Option<SinkNode>,
    _state_listener: Listener,
    _url: ModuleUrl,
    context: Context,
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
            with_output(&weak, |output, _| {
                output.fail(epoch, "WebAudio worklet processing failed")
            });
        })?;
        let port = node
            .port()
            .map_err(|error| web_error("opening the worklet port", error))?;
        let weak = Rc::downgrade(owner);
        let message = Closure::<dyn FnMut(MessageEvent)>::own_assert_unwind_safe(move |event| {
            with_output(&weak, |output, _| output.returned(epoch, event));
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
        let document: Document = window
            .document()
            .ok_or("WebAudio requires a browser document")?;
        let performance = window
            .performance()
            .ok_or("WebAudio requires a monotonic clock")?;
        let mut listeners = Vec::with_capacity(UNLOCK_EVENTS.len() + 1);
        for event in UNLOCK_EVENTS {
            let weak = Rc::downgrade(owner);
            let performance = performance.clone();
            listeners.push(Listener::new(window.as_ref(), event, move |event| {
                if event.is_trusted() {
                    with_output(&weak, |output, owner| {
                        output.resume_from_gesture(owner, performance.now())
                    });
                }
            })?);
        }
        let weak = Rc::downgrade(owner);
        listeners.push(Listener::new(
            document.as_ref(),
            "visibilitychange",
            move |_| {
                with_output(&weak, |output, _| output.lifecycle.reset_probe());
            },
        )?);
        let weak = Rc::downgrade(owner);
        let timer = Closure::<dyn FnMut()>::own_assert_unwind_safe(move || {
            with_output(&weak, |output, owner| {
                output.tick(
                    owner,
                    document.visibility_state() == VisibilityState::Visible,
                    performance.now(),
                );
            });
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

fn web_error(operation: &str, error: JsValue) -> String {
    format!("WebAudio {operation} failed ({error:?})")
}

fn report(error: &str) {
    web_sys::console::error_1(&JsValue::from_str(error));
}
