#[cfg(any(not(target_arch = "wasm32"), test))]
use crate::Window;
use crate::WindowMode;
use nara_app::AppRunError;
use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::{
    dpi::PhysicalSize,
    monitor::MonitorHandle,
    window::{Fullscreen, Window as WinitWindow},
};

#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn initial_fullscreen(
    window: &Window,
    primary_monitor: Option<MonitorHandle>,
) -> Result<Option<Fullscreen>, AppRunError> {
    match window.mode {
        WindowMode::Windowed => Ok(None),
        WindowMode::BorderlessFullscreen => Ok(Some(Fullscreen::Borderless(primary_monitor))),
        WindowMode::Fullscreen => {
            let monitor = primary_monitor.ok_or_else(|| {
                AppRunError::runner("exclusive fullscreen requires an available primary monitor")
            })?;
            let extent = PhysicalSize::new(
                window.resolution.physical_width,
                window.resolution.physical_height,
            );
            exclusive_fullscreen(extent, &monitor).map(Some)
        }
    }
}

pub(super) fn runtime_fullscreen(
    mode: WindowMode,
    extent: PhysicalSize<u32>,
    native: &WinitWindow,
) -> Option<Fullscreen> {
    match mode {
        WindowMode::Windowed => None,
        WindowMode::BorderlessFullscreen => Some(Fullscreen::Borderless(None)),
        WindowMode::Fullscreen => {
            // Wayland advertises video modes for outputs but ignores exclusive requests.
            if native
                .display_handle()
                .is_ok_and(|handle| matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)))
            {
                return Some(Fullscreen::Borderless(None));
            }
            let extent = if extent.width == 0 || extent.height == 0 {
                native.inner_size()
            } else {
                extent
            };
            let exclusive = native
                .current_monitor()
                .or_else(|| native.primary_monitor())
                .and_then(|monitor| exclusive_fullscreen(extent, &monitor).ok());
            Some(exclusive.unwrap_or(Fullscreen::Borderless(None)))
        }
    }
}

pub(super) fn apply_fullscreen(native: &WinitWindow, fullscreen: Option<Fullscreen>) {
    #[cfg(target_os = "windows")]
    let fullscreen = if matches!(
        (native.fullscreen(), &fullscreen),
        (
            Some(Fullscreen::Borderless(_)),
            Some(Fullscreen::Exclusive(_))
        ) | (
            Some(Fullscreen::Exclusive(_)),
            Some(Fullscreen::Borderless(_))
        )
    ) {
        let fullscreen = match fullscreen {
            Some(Fullscreen::Borderless(None)) => {
                Some(Fullscreen::Borderless(native.current_monitor()))
            }
            fullscreen => fullscreen,
        };
        // Winit saves the current placement on every Win32 fullscreen entry. Restore the
        // windowed placement before entering the next fullscreen mode on the owner thread.
        native.set_fullscreen(None);
        fullscreen
    } else {
        fullscreen
    };
    native.set_fullscreen(fullscreen);
}

fn exclusive_fullscreen(
    extent: PhysicalSize<u32>,
    monitor: &MonitorHandle,
) -> Result<Fullscreen, AppRunError> {
    let modes: Vec<_> = monitor.video_modes().collect();
    let index = select_exclusive_mode(
        extent,
        modes.iter().map(|mode| VideoModeDescription {
            extent: mode.size(),
            refresh_rate_millihertz: mode.refresh_rate_millihertz(),
            bit_depth: mode.bit_depth(),
        }),
    )?;
    Ok(Fullscreen::Exclusive(modes[index].clone()))
}

#[derive(Debug, Clone, Copy)]
struct VideoModeDescription {
    extent: PhysicalSize<u32>,
    refresh_rate_millihertz: u32,
    bit_depth: u16,
}

fn select_exclusive_mode(
    extent: PhysicalSize<u32>,
    modes: impl IntoIterator<Item = VideoModeDescription>,
) -> Result<usize, AppRunError> {
    modes
        .into_iter()
        .enumerate()
        .filter(|(_, mode)| mode.extent == extent)
        .max_by_key(|(_, mode)| (mode.refresh_rate_millihertz, mode.bit_depth))
        .map(|(index, _)| index)
        .ok_or_else(|| {
            AppRunError::runner(format!(
                "primary monitor has no exclusive fullscreen video mode matching {}x{} physical pixels",
                extent.width, extent.height,
            ))
        })
}

#[cfg(test)]
#[path = "../../tests/unit/winit/window_mode.rs"]
mod tests;

#[cfg(all(test, target_os = "windows"))]
#[path = "../../tests/unit/winit/window_mode_native.rs"]
mod native_tests;
