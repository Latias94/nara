use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use crate::{WindowImeRect, WindowImeState, WindowMode};
use nara_app::CoreStage;
use nara_ecs::{Entity, Res, ResMut, Resource, World};
use nara_input::{
    ActionBinding, ActionId, ActionMap, ActionMaps, ActionState, ButtonTransitionPhase,
    InputCapture, InputEdgeKind, InputFrame, InputPlugin, InputWindowId, KeyCode,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::{
        Input::{
            Ime::{
                CANDIDATEFORM, CFS_EXCLUDE, HIMC, ImmGetCandidateWindow, ImmGetContext,
                ImmReleaseContext,
            },
            KeyboardAndMouse::{VK_OEM_1, VK_OEM_102, VK_RETURN, VK_TAB},
        },
        WindowsAndMessaging::{
            GetSystemMetrics, PostMessageW, SM_IMMENABLED, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
            WM_NCACTIVATE, WM_SETFOCUS,
        },
    },
};
use winit::{
    dpi::{LogicalPosition, LogicalSize},
    window::Fullscreen,
};

use super::*;

#[derive(Default, Resource)]
struct KeyEdges(Vec<(KeyCode, ButtonTransitionPhase)>);

#[test]
#[ignore = "requires a Windows message pump with a hidden HWND; run in its own test process"]
fn native_posted_keys_and_focus_loss_publish_balanced_edges() {
    use ButtonTransitionPhase::{Pressed, Released};
    let keys = [
        (VK_TAB, 0x0f, KeyCode::Tab, "tab"),
        (VK_RETURN, 0x1c, KeyCode::Enter, "enter"),
        (VK_OEM_1, 0x27, KeyCode::Semicolon, "semicolon"),
        (VK_OEM_102, 0x56, KeyCode::IntlBackslash, "iso"),
    ];
    let mut builder = EventLoop::<WinitUserEvent>::with_user_event();
    builder.with_any_thread(true);
    let event_loop = WinitEventLoop::from_native(builder.build().unwrap());
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(ActionMaps::new(
        ActionMap::from_bindings(
            keys.map(|(_, _, key, name)| ActionBinding::key(ActionId::new(name).unwrap(), key)),
        )
        .unwrap(),
    ))
    .unwrap();
    app.init_resource::<KeyEdges>().unwrap();
    app.add_systems(
        CoreStage::Last,
        |input: Res<InputFrame>, mut keys: ResMut<KeyEdges>| {
            for edge in input.edges() {
                if let InputEdgeKind::Key { key, phase } = edge.kind {
                    assert_eq!(edge.window, InputWindowId::PRIMARY);
                    keys.0.push((key, phase));
                }
            }
        },
    )
    .unwrap();

    let mut session = WinitRunner::new(WinitControlFlow::Wait)
        .with_initial_visibility(false)
        .start_with_presentation_on(
            RuntimeInstance::start(app).unwrap(),
            Box::new(NoPresentationDriver),
            Duration::from_secs(1),
            Some(event_loop),
        );
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        poll_until(&mut session, |session| {
            session
                .app
                .as_ref()
                .unwrap()
                .platform_windows
                .contains_key(&WindowId::PRIMARY)
        });
        let window = &session.app.as_ref().unwrap().platform_windows[&WindowId::PRIMARY];
        assert_eq!(window.is_visible(), Some(false));
        let RawWindowHandle::Win32(handle) = window.window_handle().unwrap().as_raw() else {
            panic!("expected a Windows window handle");
        };
        let hwnd = handle.hwnd.get() as _;
        let post = |message, wparam, lparam| {
            assert_ne!(
                unsafe { PostMessageW(hwnd, message, wparam, lparam) },
                0,
                "{}",
                std::io::Error::last_os_error()
            );
        };
        post(WM_NCACTIVATE, 1, -1);
        post(WM_SETFOCUS, 0, 0);
        poll_until(&mut session, |session| {
            session
                .app
                .as_ref()
                .unwrap()
                .is_window_focused(WindowId::PRIMARY)
        });
        let mut expected = Vec::new();
        for (virtual_key, scan, key, action) in keys {
            post(
                WM_KEYDOWN,
                usize::from(virtual_key),
                ((scan << 16) | 1) as isize,
            );
            expected.push((key, Pressed));
            poll_until(&mut session, |session| actions(session).button(action));
            if key == KeyCode::IntlBackslash {
                post(WM_KILLFOCUS, 0, 0);
            } else {
                post(
                    WM_KEYUP,
                    usize::from(virtual_key),
                    ((scan << 16) | 0xc000_0001_u32) as i32 as isize,
                );
            }
            expected.push((key, Released));
            poll_until(&mut session, |session| !actions(session).button(action));
        }
        assert_eq!(session.runtime().world().resource::<KeyEdges>().0, expected);
    }));
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    outcome.unwrap_or_else(|payload| resume_unwind(payload));
}

#[test]
#[ignore = "requires an interactive Windows desktop; run in its own nextest process"]
fn native_live_window_mode_round_trip_preserves_queued_geometry() {
    with_live_window(|session, entity| {
        let initial = native_window(session);
        assert!(initial.fullscreen().is_none());
        let original = initial.id();
        let original_hwnd = hwnd(initial);
        let windowed_extent = initial.inner_size();

        for mode in [
            WindowMode::BorderlessFullscreen,
            WindowMode::Windowed,
            WindowMode::Fullscreen,
            WindowMode::Windowed,
        ] {
            session
                .apply_command(move |world: &mut World| {
                    let mut window = world.get_mut::<Window>(entity).unwrap();
                    window.mode = mode;
                    if mode == WindowMode::Fullscreen {
                        // Request a width unavailable in the monitor's advertised mode list.
                        window.resolution.physical_width = u32::MAX;
                    }
                })
                .unwrap();
            poll_until(session, |session| {
                let native = native_window(session);
                assert_eq!(native.id(), original);
                assert_eq!(hwnd(native), original_hwnd);
                let expected_extent = if mode == WindowMode::Windowed {
                    if native.fullscreen().is_some() {
                        return false;
                    }
                    windowed_extent
                } else {
                    if !matches!(native.fullscreen(), Some(Fullscreen::Borderless(_))) {
                        return false;
                    }
                    native.current_monitor().unwrap().size()
                };
                let window = session.runtime().world().get::<Window>(entity).unwrap();
                let resolution = window.resolution;
                window.mode == mode
                    && native.inner_size() == expected_extent
                    && resolution.physical_width == expected_extent.width
                    && resolution.physical_height == expected_extent.height
                    && resolution.scale_factor == native.scale_factor()
            });
        }
    });
}

#[test]
#[ignore = "requires an interactive Windows desktop with exclusive video modes; run in its own nextest process"]
fn native_fullscreen_mode_switches_restore_windowed_bounds() {
    use WindowMode::{BorderlessFullscreen, Fullscreen as Exclusive, Windowed};

    with_live_window(|session, entity| {
        let window = native_window(session);
        let initial_position = window.outer_position().unwrap();
        let initial_extent = window.inner_size();
        let monitor = window.current_monitor().unwrap();
        let extent = monitor.size();
        assert!(monitor.video_modes().any(|mode| mode.size() == extent));

        for mode in [
            BorderlessFullscreen,
            Exclusive,
            Windowed,
            Exclusive,
            BorderlessFullscreen,
            Windowed,
        ] {
            session
                .apply_command(move |world: &mut World| {
                    let mut window = world.get_mut::<Window>(entity).unwrap();
                    window.mode = mode;
                    if mode == Exclusive {
                        window.resolution.physical_width = extent.width;
                        window.resolution.physical_height = extent.height;
                    }
                })
                .unwrap();
            poll_until(session, |session| {
                let native = native_window(session);
                match mode {
                    Windowed => {
                        native.fullscreen().is_none()
                            && native.inner_size() == initial_extent
                            && native.outer_position().ok() == Some(initial_position)
                    }
                    BorderlessFullscreen => {
                        matches!(native.fullscreen(), Some(Fullscreen::Borderless(_)))
                            && native.inner_size() == extent
                    }
                    Exclusive => {
                        matches!(native.fullscreen(), Some(Fullscreen::Exclusive(_)))
                            && native.inner_size() == extent
                    }
                }
            });
        }
    });
}

#[test]
#[ignore = "requires an interactive Windows desktop; run in its own nextest process"]
fn native_minimized_mode_request_applies_after_restore() {
    with_live_window(|session, entity| {
        let window = native_window(session);
        let initial_position = window.outer_position().unwrap();
        let initial_extent = window.inner_size();
        session
            .apply_command(move |world: &mut World| {
                world.get_mut::<Window>(entity).unwrap().mode = WindowMode::BorderlessFullscreen;
            })
            .unwrap();
        poll_until(session, |session| {
            let native = native_window(session);
            matches!(native.fullscreen(), Some(Fullscreen::Borderless(_)))
                && native.inner_size() == native.current_monitor().unwrap().size()
        });

        native_window(session).set_minimized(true);
        poll_until(session, |session| {
            native_window(session).is_minimized() == Some(true)
        });
        session
            .apply_command(move |world: &mut World| {
                world.get_mut::<Window>(entity).unwrap().mode = WindowMode::Windowed;
            })
            .unwrap();
        assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Running);
        let window = native_window(session);
        assert_eq!(window.is_minimized(), Some(true));
        assert!(matches!(
            window.fullscreen(),
            Some(Fullscreen::Borderless(_))
        ));

        window.set_minimized(false);
        poll_until(session, |session| {
            let native = native_window(session);
            let window = session.runtime().world().get::<Window>(entity).unwrap();
            native.is_minimized() == Some(false)
                && native.fullscreen().is_none()
                && native.inner_size() == initial_extent
                && native.outer_position().ok() == Some(initial_position)
                && window.resolution.physical_width == initial_extent.width
                && window.resolution.physical_height == initial_extent.height
        });
    });
}

#[test]
#[ignore = "requires an interactive Windows desktop and an available native IME; run in its own nextest process"]
fn native_ime_candidate_area_follows_live_intent_and_capture() {
    assert_ne!(
        unsafe { GetSystemMetrics(SM_IMMENABLED) },
        0,
        "Windows IME unavailable"
    );
    with_live_window(|session, entity| {
        native_window(session).focus_window();
        poll_until(session, |session| native_window(session).has_focus());
        let first = WindowImeRect::new([34.25, 47.5], [3.0, 19.0]);
        let second = WindowImeRect::new([218.75, 123.25], [3.0, 19.0]);
        session
            .apply_command(move |world: &mut World| {
                *world.get_mut::<WindowImeState>(entity).unwrap() = WindowImeState {
                    enabled: true,
                    candidate_rect: Some(first),
                };
            })
            .unwrap();
        poll_until(session, |session| {
            observed_ime_area(native_window(session), first)
        });

        session
            .apply_command(move |world: &mut World| {
                world
                    .get_mut::<WindowImeState>(entity)
                    .unwrap()
                    .candidate_rect = Some(second);
            })
            .unwrap();
        poll_until(session, |session| {
            observed_ime_area(native_window(session), second)
        });

        session
            .apply_command(move |world: &mut World| {
                world
                    .resource_mut::<InputCapture>()
                    .begin_button_capture(InputWindowId::PRIMARY, InputSeatId::PRIMARY);
                world
                    .get_mut::<WindowImeState>(entity)
                    .unwrap()
                    .candidate_rect = Some(first);
            })
            .unwrap();
        poll_until(session, |session| {
            with_ime_context(native_window(session), |_| ()).is_none()
        });
        assert_eq!(
            session
                .runtime()
                .world()
                .get::<WindowImeState>(entity)
                .copied(),
            Some(WindowImeState {
                enabled: true,
                candidate_rect: Some(first),
            }),
        );
        session
            .apply_command(|world: &mut World| {
                assert!(world.resource_mut::<InputCapture>().cancel());
            })
            .unwrap();
        poll_until(session, |session| {
            observed_ime_area(native_window(session), first)
        });
        session
            .apply_command(move |world: &mut World| {
                world.get_mut::<WindowImeState>(entity).unwrap().enabled = false;
            })
            .unwrap();
        poll_until(session, |session| {
            with_ime_context(native_window(session), |_| ()).is_none()
        });
    });
}

fn with_live_window(observe: impl FnOnce(&mut WinitSession, Entity)) {
    let mut builder = EventLoop::<WinitUserEvent>::with_user_event();
    builder.with_any_thread(true);
    let event_loop = WinitEventLoop::from_native(builder.build().unwrap());
    let mut app = App::new();
    app.add_plugin(WindowPlugin {
        primary_window: Some(Window::new(
            "nara live window controls",
            WindowResolution::new(400, 240),
        )),
    })
    .unwrap();
    app.add_plugin(InputPlugin).unwrap();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let entity = app
        .world()
        .iter_entities()
        .find(|entity| entity.contains::<Window>())
        .unwrap()
        .id();
    let mut session = WinitRunner::new(WinitControlFlow::Wait).start_with_presentation_on(
        RuntimeInstance::start(app).unwrap(),
        Box::new(NoPresentationDriver),
        Duration::from_secs(2),
        Some(event_loop),
    );

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        poll_until(&mut session, |session| {
            session
                .app
                .as_ref()
                .unwrap()
                .platform_windows
                .contains_key(&WindowId::PRIMARY)
        });
        observe(&mut session, entity);
    }));

    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert_eq!(
        handles.snapshot(WindowId::PRIMARY).unwrap().phase,
        WindowTargetPhase::NativeDestroyed
    );
    assert_eq!(
        session.into_retired().unwrap().result,
        Ok(AppExit::Requested)
    );
    outcome.unwrap_or_else(|payload| resume_unwind(payload));
}

fn native_window(session: &WinitSession) -> &WinitWindow {
    &session.app.as_ref().unwrap().platform_windows[&WindowId::PRIMARY]
}

fn hwnd(native: &WinitWindow) -> HWND {
    let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
        panic!("expected a Windows window handle");
    };
    handle.hwnd.get() as HWND
}

fn with_ime_context<R>(native: &WinitWindow, observe: impl FnOnce(HIMC) -> R) -> Option<R> {
    let hwnd = hwnd(native);
    // The HWND belongs to the live session on this thread; release each acquired context.
    let context = unsafe { ImmGetContext(hwnd) };
    if context.is_null() {
        return None;
    }
    let result = observe(context);
    unsafe { ImmReleaseContext(hwnd, context) };
    Some(result)
}

fn observed_ime_area(native: &WinitWindow, area: WindowImeRect) -> bool {
    let scale = native.scale_factor();
    let [x, y] = area.position;
    let [width, height] = area.size;
    let position = LogicalPosition::new(x, y).to_physical::<i32>(scale);
    let size = LogicalSize::new(width, height).to_physical::<i32>(scale);
    with_ime_context(native, |context| {
        let mut form = CANDIDATEFORM::default();
        let observed = unsafe { ImmGetCandidateWindow(context, 0, &mut form) };
        observed != 0
            && form.dwStyle == CFS_EXCLUDE
            && form.ptCurrentPos.x == position.x
            && form.ptCurrentPos.y == position.y
            && form.rcArea.left == position.x
            && form.rcArea.top == position.y
            && form.rcArea.right == position.x + size.width
            && form.rcArea.bottom == position.y + size.height
    }) == Some(true)
}

fn actions(session: &WinitSession) -> &ActionState {
    session.runtime().world().resource::<ActionState>()
}

fn poll_until(session: &mut WinitSession, ready: impl Fn(&WinitSession) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready(session) {
        assert!(
            Instant::now() < deadline,
            "native observation deadline elapsed"
        );
        assert_eq!(
            session.poll(Duration::from_millis(5)),
            WinitRunProgress::Running
        );
    }
}
