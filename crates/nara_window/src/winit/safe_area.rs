use crate::{WindowResolution, WindowSafeAreaInsets};

/// All four margins are physical pixels. WindowViewportMetrics converts to logical
/// coordinates exactly once. Android reports a content rectangle in window pixels.
/// Vendored UIKit already uses safe_area_screen_space for inner_size, so it passes
/// None and contributes no additional margins. Game padding remains independent.
pub(super) fn mobile_resolution(
    resolution: WindowResolution,
    content: Option<[i32; 4]>,
    previous: WindowSafeAreaInsets,
    padding: WindowSafeAreaInsets,
) -> WindowResolution {
    let mut insets = padding;
    if let Some([left, top, right, bottom]) = content {
        let (width, height) = (resolution.physical_width, resolution.physical_height);
        // During rotation the new extent can arrive before the content rect.
        // Keep the last usable margins through empty or stale observations.
        let system = if resolution.is_zero_sized()
            || right <= left
            || bottom <= top
            || right <= 0
            || bottom <= 0
            || left.max(0) as u32 >= width
            || top.max(0) as u32 >= height
            || (right as u32 > width && (bottom as u32) < height)
            || (bottom as u32 > height && (right as u32) < width)
        {
            previous
        } else {
            WindowSafeAreaInsets {
                left: left.max(0) as f32,
                top: top.max(0) as f32,
                right: width.saturating_sub(right as u32) as f32,
                bottom: height.saturating_sub(bottom as u32) as f32,
            }
        };
        insets.left = insets.left.max(system.left);
        insets.top = insets.top.max(system.top);
        insets.right = insets.right.max(system.right);
        insets.bottom = insets.bottom.max(system.bottom);
    }
    resolution.with_safe_area_insets(insets)
}

#[cfg(test)]
#[path = "../../tests/unit/winit/safe_area.rs"]
mod tests;
