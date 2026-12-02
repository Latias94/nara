use kira::backend::{Backend, Renderer};
use send_wrapper::SendWrapper;
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::{
    AudioContext, AudioContextState, AudioProcessingEvent, Event, ScriptProcessorNode, Window,
};

const BUFFER_FRAMES: usize = 1024;
const CHANNELS: u16 = 2;
// Pointer release can be the activation event for touch and pen input.
const UNLOCK_EVENTS: [&str; 3] = ["pointerdown", "pointerup", "keydown"];

#[wasm_bindgen(
    inline_js = "export function ignore_rejection(promise) { promise.catch(() => {}); }"
)]
extern "C" {
    fn ignore_rejection(promise: JsValue);
}

pub(crate) struct WebAudioBackend {
    // The mixer is an ECS resource. Keep the browser handles and callbacks on their creating thread.
    output: SendWrapper<WebAudioOutput>,
    sample_rate: u32,
}

struct WebAudioOutput {
    window: Window,
    context: AudioContext,
    processor: Option<ScriptProcessor>,
    unlock: Option<Closure<dyn Fn(Event)>>,
}

struct ScriptProcessor {
    node: ScriptProcessorNode,
    _callback: Closure<dyn FnMut(AudioProcessingEvent)>,
}

impl Backend for WebAudioBackend {
    type Settings = ();
    type Error = String;

    fn setup(_: Self::Settings, _: usize) -> Result<(Self, u32), Self::Error> {
        let window = web_sys::window().ok_or("WebAudio requires a browser window")?;
        let context =
            AudioContext::new().map_err(|error| web_error("creating an audio context", error))?;
        let output = WebAudioOutput {
            window,
            context,
            processor: None,
            unlock: None,
        };
        let rate = output.context.sample_rate();
        let sample_rate = checked_sample_rate(rate)
            .ok_or_else(|| format!("WebAudio reported an invalid sample rate ({rate})"))?;
        Ok((
            Self {
                output: SendWrapper::new(output),
                sample_rate,
            },
            sample_rate,
        ))
    }

    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        let output = &mut *self.output;
        if output.processor.is_some() {
            return Err("WebAudio output is already started".to_owned());
        }
        let context = &output.context;
        let node = context
            .create_script_processor_with_buffer_size_and_number_of_input_channels_and_number_of_output_channels(
                BUFFER_FRAMES as u32,
                0,
                u32::from(CHANNELS),
            )
            .map_err(|error| web_error("creating a stereo processor", error))?;
        node.connect_with_audio_node(&context.destination())
            .map_err(|error| web_error("connecting audio output", error))?;

        let callback = process_audio(renderer, self.sample_rate);
        node.set_onaudioprocess(Some(callback.as_ref().unchecked_ref()));
        output.processor = Some(ScriptProcessor {
            node,
            _callback: callback,
        });

        let context = output.context.clone();
        let unlock = Closure::<dyn Fn(Event)>::new(move |event: Event| {
            if event.is_trusted()
                && !matches!(
                    context.state(),
                    AudioContextState::Running | AudioContextState::Closed
                )
                && let Ok(promise) = context.resume()
            {
                ignore_rejection(promise.into());
            }
        });
        // Retain the closure before registration so partial setup can use the same cleanup.
        let unlock = output.unlock.insert(unlock);
        let unlock = unlock.as_ref().unchecked_ref();
        for event in UNLOCK_EVENTS {
            output
                .window
                .add_event_listener_with_callback_and_bool(event, unlock, true)
                .map_err(|error| web_error("registering a gesture listener", error))?;
        }
        Ok(())
    }
}

impl Drop for WebAudioOutput {
    fn drop(&mut self) {
        if let Some(unlock) = &self.unlock {
            for event in UNLOCK_EVENTS {
                let _ = self.window.remove_event_listener_with_callback_and_bool(
                    event,
                    unlock.as_ref().unchecked_ref(),
                    true,
                );
            }
        }
        if let Some(processor) = &self.processor {
            processor.node.set_onaudioprocess(None);
            let _ = processor.node.disconnect();
        }
        if self.context.state() != AudioContextState::Closed
            && let Ok(promise) = self.context.close()
        {
            ignore_rejection(promise.into());
        }
    }
}

fn checked_sample_rate(rate: f32) -> Option<u32> {
    (1.0..=f64::from(u32::MAX))
        .contains(&f64::from(rate))
        .then_some(rate.round() as u32)
}

fn process_audio(
    renderer: Renderer,
    mut sample_rate: u32,
) -> Closure<dyn FnMut(AudioProcessingEvent)> {
    let mut renderer = Some(renderer);
    let mut interleaved = [0.0; BUFFER_FRAMES * CHANNELS as usize];
    let mut left = [0.0; BUFFER_FRAMES];
    let mut right = [0.0; BUFFER_FRAMES];

    Closure::<dyn FnMut(AudioProcessingEvent)>::own_assert_unwind_safe(
        move |event: AudioProcessingEvent| {
            let Ok(buffer) = event.output_buffer() else {
                return;
            };
            if buffer.length() as usize != BUFFER_FRAMES
                || buffer.number_of_channels() != u32::from(CHANNELS)
            {
                return;
            }
            // If a panic unwinds during rendering, future callbacks leave the output silent.
            let Some(mut active_renderer) = renderer.take() else {
                return;
            };
            if let Some(rate) = checked_sample_rate(buffer.sample_rate().round())
                && rate != sample_rate
            {
                active_renderer.on_change_sample_rate(rate);
                sample_rate = rate;
            }
            active_renderer.on_start_processing();
            active_renderer.process(&mut interleaved, CHANNELS);
            renderer = Some(active_renderer);

            let (frames, _) = interleaved.as_chunks::<2>();
            for (&[left_sample, right_sample], (left, right)) in
                frames.iter().zip(left.iter_mut().zip(&mut right))
            {
                *left = left_sample;
                *right = right_sample;
            }
            let _ = buffer.copy_to_channel(&left, 0);
            let _ = buffer.copy_to_channel(&right, 1);
        },
    )
}

fn web_error(operation: &str, error: JsValue) -> String {
    format!("WebAudio {operation} failed ({error:?})")
}
