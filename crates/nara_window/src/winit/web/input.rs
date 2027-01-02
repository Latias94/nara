use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use js_sys::{
    Function, Promise, Reflect,
    futures::{JsFuture, spawn_local},
};
use nara_input::ImeEventKind;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use web_sys::{
    CompositionEvent, Document, Event, EventTarget, FocusEvent, FocusOptions, HtmlCanvasElement,
    HtmlElement, HtmlTextAreaElement, InputEvent, KeyboardEvent,
};
use winit::{
    event::{ElementState, RawKeyEvent},
    keyboard::PhysicalKey,
    window::CursorGrabMode,
};

use super::{
    AppRunError, EventLoopProxy, WindowId, WindowImeRect, WinitApp, WinitUserEvent,
    is_active_element,
};
use crate::winit::{ime_geometry::editor_bounds, pointer_lock::PointerLockState};
use crate::{ImeCompositionToken, ImeFocusToken, PointerCaptureToken, winit::convert_physical_key};

#[derive(Debug)]
pub(in crate::winit) enum WebInput {
    Activity(bool),
    Viewport,
    Focus(bool),
    PointerLockChanged(Option<PointerCaptureToken>),
    Key {
        key: PhysicalKey,
        state: ElementState,
        repeat: bool,
        alt_graph: bool,
    },
    Text {
        focus: ImeFocusToken,
        text: String,
        paired_key: Option<PhysicalKey>,
    },
    Ime(ImeCompositionToken, ImeEventKind),
    CaptureLost(PointerCaptureToken),
}

impl WinitApp {
    pub(in crate::winit) fn apply_web_input(
        &mut self,
        id: WindowId,
        input: WebInput,
    ) -> Result<(), AppRunError> {
        match input {
            WebInput::Viewport => self.refresh_web_viewport(id)?,
            WebInput::Focus(focused) if self.is_window_focused(id) != focused => {
                self.apply_focus_driver_event(id, focused)?;
            }
            WebInput::PointerLockChanged(lost_capture) => {
                if let Some(token) = lost_capture {
                    self.cancel_mouse_capture(id, token)?;
                }
                self.sync_cursor_grab_feedback()?;
            }
            WebInput::Key {
                key,
                state,
                repeat,
                alt_graph,
            } => {
                self.apply_window_keyboard_event(
                    id,
                    None,
                    RawKeyEvent {
                        physical_key: key,
                        state,
                    },
                    repeat,
                    false,
                    alt_graph,
                )?;
            }
            WebInput::Text {
                focus,
                text,
                paired_key,
            } => {
                self.apply_tagged_text(
                    id,
                    focus,
                    &text,
                    paired_key.and_then(convert_physical_key),
                )?;
            }
            WebInput::Ime(token, kind) => self.apply_tagged_ime(id, token, kind)?,
            WebInput::CaptureLost(token) if self.cancel_mouse_capture(id, token)? => {
                self.release_cursor_grab(id)?;
            }
            _ => (),
        }
        Ok(())
    }
}

#[derive(Clone)]
struct InputSender {
    id: WindowId,
    proxy: EventLoopProxy<WinitUserEvent>,
}

struct PointerLock {
    document: Document,
    canvas: HtmlCanvasElement,
    capture: Rc<Cell<Option<PointerCaptureToken>>>,
    state: RefCell<PointerLockState>,
    sender: InputSender,
}

impl PointerLock {
    fn owned(&self) -> bool {
        self.document.pointer_lock_element().as_ref() == Some(self.canvas.as_ref())
    }

    fn set(self: &Rc<Self>, mode: CursorGrabMode) -> bool {
        match mode {
            CursorGrabMode::None => {
                self.state.borrow_mut().release();
                self.release_if_unrequested()
            }
            CursorGrabMode::Confined => false,
            CursorGrabMode::Locked => {
                let owned = self.owned();
                let request = self.state.borrow_mut().request(owned);
                let Some(request) = request else {
                    return true;
                };
                let Ok(result) = call_method(self.canvas.as_ref(), "requestPointerLock") else {
                    self.settled(request, false);
                    return false;
                };
                // Older browsers return void and finish through the document events.
                if !result.is_undefined() {
                    let lock = Rc::clone(self);
                    spawn_local(async move {
                        let acquired = JsFuture::from(Promise::resolve(&result)).await.is_ok();
                        lock.settled(request, acquired);
                        lock.release_if_unrequested();
                        lock.sender.send(WebInput::PointerLockChanged(None));
                    });
                }
                true
            }
        }
    }

    fn settled(&self, request: u64, acquired: bool) {
        let lost = self.state.borrow_mut().settled(request, acquired);
        if let Some(token) = lost {
            self.sender.send(WebInput::CaptureLost(token));
        }
    }

    fn changed(self: &Rc<Self>) {
        let owned = self.owned();
        let (lost_capture, relock) = self
            .state
            .borrow_mut()
            .lock_changed(owned, self.capture.get());
        self.sender.send(WebInput::PointerLockChanged(lost_capture));
        if relock {
            self.set(CursorGrabMode::Locked);
        } else {
            self.release_if_unrequested();
        }
    }

    fn rejected(&self) {
        let pending = self.state.borrow().pending();
        if let Some(request) = pending {
            self.settled(request, false);
        }
    }

    fn release_if_unrequested(&self) -> bool {
        let owned = self.owned();
        let unlock = self
            .state
            .borrow_mut()
            .begin_unlock(owned, self.capture.get());
        if !unlock {
            return true;
        }
        // The host page can own a different lock. Release only this canvas's lock.
        if call_method(self.document.as_ref(), "exitPointerLock").is_err() {
            self.state.borrow_mut().unlock_failed();
            return false;
        }
        true
    }
}

fn call_method(target: &JsValue, name: &str) -> Result<JsValue, JsValue> {
    Reflect::get(target, &JsValue::from_str(name))?
        .dyn_into::<Function>()?
        .call0(target)
}

impl InputSender {
    fn send(&self, input: WebInput) {
        let _ = self
            .proxy
            .send_event(WinitUserEvent::WebInput(self.id, input));
    }
}

struct Listener {
    target: EventTarget,
    name: &'static str,
    capture: bool,
    callback: Closure<dyn FnMut(Event)>,
}

impl Listener {
    fn new<E: JsCast + 'static>(
        target: &EventTarget,
        name: &'static str,
        listener: impl FnMut(E) + 'static,
    ) -> Result<Self, AppRunError> {
        Self::register(target, name, false, listener)
    }

    fn register<E: JsCast + 'static>(
        target: &EventTarget,
        name: &'static str,
        capture: bool,
        mut listener: impl FnMut(E) + 'static,
    ) -> Result<Self, AppRunError> {
        let callback = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            if let Ok(event) = event.dyn_into() {
                listener(event);
            }
        });
        target
            .add_event_listener_with_callback_and_bool(
                name,
                callback.as_ref().unchecked_ref(),
                capture,
            )
            .map_err(|_| {
                AppRunError::runner(format!("could not listen for browser {name} events"))
            })?;
        Ok(Self {
            target: target.clone(),
            name,
            capture,
            callback,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            self.name,
            self.callback.as_ref().unchecked_ref(),
            self.capture,
        );
    }
}

#[derive(Default)]
struct Composition {
    focus: Cell<Option<ImeFocusToken>>,
    area: Cell<Option<WindowImeRect>>,
    active: Cell<Option<ImeCompositionToken>>,
    paired_key: Cell<Option<PhysicalKey>>,
}

pub(super) struct WebInputBridge {
    document: Document,
    canvas: HtmlCanvasElement,
    editor: HtmlTextAreaElement,
    composition: Rc<Composition>,
    pointer_lock: Rc<PointerLock>,
    listeners: Vec<Listener>,
}

impl WebInputBridge {
    pub(super) fn new(
        window: &web_sys::Window,
        document: &Document,
        canvas: &HtmlCanvasElement,
        id: WindowId,
        proxy: EventLoopProxy<WinitUserEvent>,
        capture: Rc<Cell<Option<PointerCaptureToken>>>,
    ) -> Result<Self, AppRunError> {
        // Winit 0.30's browser IME methods are no-ops. A real, focused text control lets
        // the browser manage composition and candidate UI while Fret draws the visible field.
        let editor = document
            .create_element("textarea")
            .and_then(|element| {
                element
                    .dyn_into::<HtmlTextAreaElement>()
                    .map_err(Into::into)
            })
            .map_err(|_| AppRunError::runner("could not create the browser IME text control"))?;
        editor.set_tab_index(-1);
        editor.set_spellcheck(false);
        editor.set_autocomplete("off");
        editor
            .set_attribute("aria-label", "Game text input")
            .map_err(|_| AppRunError::runner("could not label the browser IME text control"))?;
        editor.style().set_css_text(
            "position: fixed; left: 0; top: 0; width: 1px; height: 1px; padding: 0; \
             border: 0; opacity: 0; pointer-events: none; resize: none; font-size: 16px;",
        );

        let sender = InputSender { id, proxy };
        let pointer_lock = Rc::new(PointerLock {
            document: document.clone(),
            canvas: canvas.clone(),
            capture: capture.clone(),
            state: RefCell::default(),
            sender: sender.clone(),
        });
        let mut bridge = Self {
            document: document.clone(),
            canvas: canvas.clone(),
            editor,
            composition: Rc::new(Composition::default()),
            pointer_lock: pointer_lock.clone(),
            listeners: Vec::new(),
        };
        bridge.listen_for_lifecycle(window, &sender)?;
        bridge.listen_for_focus(window, &sender)?;
        bridge.listen_for_text(&sender)?;
        let (state, canvas_for_scroll, editor) = (
            bridge.composition.clone(),
            canvas.clone(),
            bridge.editor.clone(),
        );
        bridge.listeners.push(Listener::register(
            window,
            "scroll",
            true,
            move |_: Event| {
                if state.focus.get().is_some()
                    && let Err(error) =
                        position_editor(&canvas_for_scroll, &editor, state.area.get())
                {
                    super::report_web_error(&error.to_string());
                }
            },
        )?);
        let lock = pointer_lock.clone();
        bridge.listeners.push(Listener::new(
            document,
            "pointerlockchange",
            move |_: Event| lock.changed(),
        )?);
        let lock = pointer_lock.clone();
        bridge.listeners.push(Listener::new(
            document,
            "pointerlockerror",
            move |_: Event| lock.rejected(),
        )?);
        for name in ["pointercancel", "lostpointercapture"] {
            let capture = Rc::clone(&capture);
            let sender = sender.clone();
            let lock = pointer_lock.clone();
            bridge
                .listeners
                .push(Listener::new(canvas, name, move |event: Event| {
                    let pointer_type = js_sys::Reflect::get(event.as_ref(), &"pointerType".into())
                        .ok()
                        .and_then(|value| value.as_string());
                    if pointer_type.as_deref() == Some("mouse")
                        && let Some(token) = capture.get()
                    {
                        PointerLockState::dispatch_capture_loss(
                            &lock.state,
                            token,
                            name == "pointercancel",
                            lock.owned(),
                            |lost| sender.send(WebInput::CaptureLost(lost)),
                        );
                    }
                })?);
        }
        document
            .body()
            .ok_or_else(|| AppRunError::runner("browser document body is unavailable"))?
            .append_child(&bridge.editor)
            .map_err(|_| AppRunError::runner("could not mount the browser IME text control"))?;
        Ok(bridge)
    }

    pub(super) fn try_set_cursor_grab(&self, mode: CursorGrabMode) -> bool {
        self.pointer_lock.set(mode)
    }

    pub(super) fn is_focused(&self) -> bool {
        self.document.has_focus().unwrap_or(false)
            && (is_active_element(&self.document, &self.canvas)
                || is_active_element(&self.document, &self.editor))
    }

    fn listen_for_lifecycle(
        &mut self,
        window: &web_sys::Window,
        sender: &InputSender,
    ) -> Result<(), AppRunError> {
        let hidden = Rc::new(Cell::new(false));
        for (target, name) in [
            (self.document.as_ref(), "visibilitychange"),
            (window.as_ref(), "pagehide"),
            (window.as_ref(), "pageshow"),
        ] {
            let document = self.document.clone();
            let sender = sender.clone();
            let hidden = hidden.clone();
            self.listeners
                .push(Listener::new(target, name, move |_: Event| {
                    if name != "visibilitychange" {
                        hidden.set(name == "pagehide");
                    }
                    sender.send(WebInput::Activity(
                        !hidden.get()
                            && document.visibility_state() != web_sys::VisibilityState::Hidden,
                    ));
                })?);
        }
        let visual = window.visual_viewport();
        for target in std::iter::once(window.as_ref()).chain(visual.as_ref().map(AsRef::as_ref)) {
            for name in ["resize", "scroll"] {
                let sender = sender.clone();
                self.listeners
                    .push(Listener::register(target, name, true, move |_: Event| {
                        sender.send(WebInput::Viewport)
                    })?);
            }
        }
        Ok(())
    }

    fn listen_for_focus(
        &mut self,
        window: &web_sys::Window,
        sender: &InputSender,
    ) -> Result<(), AppRunError> {
        let canvas: &EventTarget = self.canvas.as_ref();
        let editor: &EventTarget = self.editor.as_ref();
        for (target, peer) in [(canvas, editor), (editor, canvas)] {
            for (name, focused) in [("focus", true), ("blur", false)] {
                let peer = peer.clone();
                let sender = sender.clone();
                let state = Rc::clone(&self.composition);
                self.listeners
                    .push(Listener::new(target, name, move |event: FocusEvent| {
                        if event.related_target().as_ref() != Some(&peer) {
                            if !focused {
                                state.focus.set(None);
                                state.active.set(None);
                            }
                            sender.send(WebInput::Focus(focused));
                        }
                    })?);
            }
        }
        let blur_sender = sender.clone();
        let state = Rc::clone(&self.composition);
        self.listeners
            .push(Listener::new(window, "blur", move |_: Event| {
                state.focus.set(None);
                state.active.set(None);
                blur_sender.send(WebInput::Focus(false));
            })?);
        let (document, canvas, editor, sender) = (
            self.document.clone(),
            self.canvas.clone(),
            self.editor.clone(),
            sender.clone(),
        );
        self.listeners
            .push(Listener::new(window, "focus", move |_: Event| {
                let focused =
                    is_active_element(&document, &canvas) || is_active_element(&document, &editor);
                sender.send(WebInput::Focus(focused));
            })?);
        Ok(())
    }

    fn listen_for_text(&mut self, sender: &InputSender) -> Result<(), AppRunError> {
        let editor = &self.editor;
        let composition = &self.composition;
        for (name, state) in [
            ("keydown", ElementState::Pressed),
            ("keyup", ElementState::Released),
        ] {
            let (composition, sender) = (Rc::clone(composition), sender.clone());
            self.listeners
                .push(Listener::new(editor, name, move |event: KeyboardEvent| {
                    let logical_key = event.key();
                    let composing = event.is_composing()
                        || composition.active.get().is_some()
                        || logical_key == "Process";
                    if composing && state == ElementState::Pressed {
                        composition.paired_key.set(None);
                        return;
                    }
                    let key = PhysicalKey::from_key_code_attribute_value(&event.code());
                    let repeat = event.repeat();
                    let alt_graph = logical_key == "AltGraph";
                    if logical_key == "Tab" && !composing {
                        event.prevent_default();
                    }
                    composition
                        .paired_key
                        .set((state == ElementState::Pressed && !repeat).then_some(key));
                    sender.send(WebInput::Key {
                        key,
                        state,
                        repeat,
                        alt_graph,
                    });
                })?);
        }
        let (state, events) = (Rc::clone(composition), sender.clone());
        self.listeners.push(Listener::new(
            editor,
            "compositionstart",
            move |_: CompositionEvent| {
                if let Some(token) = state.focus.get().and_then(ImeFocusToken::next_composition) {
                    state.active.set(Some(token));
                    state.paired_key.set(None);
                    events.send(WebInput::Ime(token, ImeEventKind::Enabled));
                }
            },
        )?);
        let (state, events) = (Rc::clone(composition), sender.clone());
        self.listeners.push(Listener::new(
            editor,
            "compositionupdate",
            move |event: CompositionEvent| {
                if let Some(token) = state.active.get() {
                    events.send(WebInput::Ime(
                        token,
                        ImeEventKind::Preedit {
                            text: event.data().unwrap_or_default(),
                            cursor: None,
                        },
                    ));
                }
            },
        )?);
        let (state, events, control) = (Rc::clone(composition), sender.clone(), editor.clone());
        self.listeners.push(Listener::new(
            editor,
            "compositionend",
            move |event: CompositionEvent| {
                if let Some(token) = state.active.take() {
                    let text = event.data().unwrap_or_default();
                    control.set_value("");
                    events.send(WebInput::Ime(token, ImeEventKind::Commit(text)));
                }
            },
        )?);
        let (state, events, control) = (Rc::clone(composition), sender.clone(), editor.clone());
        self.listeners
            .push(Listener::new(editor, "input", move |event: InputEvent| {
                let Some(focus) = state.focus.get() else {
                    return;
                };
                if state.active.get().is_some() || event.is_composing() {
                    return;
                }
                let paired_key = state.paired_key.take();
                let text = event.data().unwrap_or_else(|| control.value());
                control.set_value("");
                if !text.is_empty()
                    && !matches!(
                        event.input_type().as_str(),
                        "insertCompositionText" | "insertFromComposition"
                    )
                {
                    events.send(WebInput::Text {
                        focus,
                        text,
                        paired_key,
                    });
                }
            })?);
        Ok(())
    }

    pub(super) fn sync_ime(
        &self,
        focus: Option<ImeFocusToken>,
        area: Option<WindowImeRect>,
        geometry_changed: bool,
    ) -> Result<(), AppRunError> {
        let allowed = focus.is_some();
        let changed = self.composition.focus.replace(focus) != focus;
        self.composition.area.set(area);
        if changed {
            self.composition.active.set(None);
            self.composition.paired_key.set(None);
            self.editor.set_value("");
        }
        if allowed && (changed || geometry_changed) {
            position_editor(&self.canvas, &self.editor, area)?;
        }
        if !self.document.has_focus().unwrap_or(false) {
            return Ok(());
        }
        if allowed {
            if is_active_element(&self.document, &self.canvas) {
                focus_without_scroll(&self.editor)?;
            }
        } else if is_active_element(&self.document, &self.editor) {
            focus_without_scroll(&self.canvas)?;
        }
        Ok(())
    }
}

fn position_editor(
    canvas: &HtmlCanvasElement,
    editor: &HtmlTextAreaElement,
    area: Option<WindowImeRect>,
) -> Result<(), AppRunError> {
    let bounds = canvas.get_bounding_client_rect();
    let bounds = editor_bounds([bounds.left(), bounds.top()], area);
    let style = editor.style();
    for (property, value) in ["left", "top", "height"].into_iter().zip(bounds) {
        style
            .set_property(property, &format!("{value}px"))
            .map_err(|_| AppRunError::runner("could not position the browser IME text control"))?;
    }
    Ok(())
}

impl Drop for WebInputBridge {
    fn drop(&mut self) {
        self.pointer_lock.set(CursorGrabMode::None);
        self.listeners.clear();
        self.editor.remove();
    }
}

fn focus_without_scroll(element: &HtmlElement) -> Result<(), AppRunError> {
    let options = FocusOptions::new();
    options.set_prevent_scroll(true);
    element
        .focus_with_options(&options)
        .map_err(|_| AppRunError::runner("could not focus the browser input element"))
}
