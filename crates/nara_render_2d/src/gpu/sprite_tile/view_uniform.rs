//! Immutable stock View projection and bounded GPU clock representation.

use std::time::Duration;

use bytemuck::{Pod, Zeroable};
use nara_app::{RealTime, RenderTime, RuntimeTimeSettings, VirtualTime};
use nara_core::Vec2;
use nara_render_core::{CapturedRenderTime, ExtractedView, ViewMapping2d};

pub(crate) const VIEW_UNIFORM_BYTES: u64 = crate::material::__STOCK_VIEW_UNIFORM_BYTES as u64;
const TIME_PERIOD_SECONDS: u64 = 3_600;

/// Compact world-to-clip affine for the tile vertex stage.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
pub(super) struct WgpuTileView {
    linear: [f32; 4],
    translation: [f32; 4],
}

impl From<ViewMapping2d> for WgpuTileView {
    fn from(mapping: ViewMapping2d) -> Self {
        Self::projecting_translation(mapping, Vec2::ZERO)
    }
}

impl WgpuTileView {
    pub(super) fn projecting_translation(mapping: ViewMapping2d, translation: Vec2) -> Self {
        let [[xx, xy, _], [yx, yy, _], [_, _, _]] =
            mapping.world_to_clip_matrix().to_cols_array_2d();
        let [tx, ty] = mapping.world_to_clip(translation).to_array();
        Self {
            linear: [xx, xy, yx, yy],
            translation: [tx, ty, 0.0, 0.0],
        }
    }
}

/// Exact WGSL `NaraView` storage, captured before native preparation.
///
/// Matrices use three padded columns. Elapsed seconds are reduced with integer arithmetic;
/// the complete clocks remain in the original CPU capture. The final representable float below
/// the period prevents rounding a late subsecond remainder into the following period.
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub(crate) struct WgpuViewUniform {
    pub(crate) world_to_clip: [[f32; 4]; 3],
    pub(crate) clip_to_world: [[f32; 4]; 3],
    pub(crate) viewport: [f32; 4],
    pub(crate) real_elapsed: f32,
    pub(crate) real_delta: f32,
    pub(crate) virtual_elapsed: f32,
    pub(crate) virtual_delta: f32,
    pub(crate) fixed_elapsed: f32,
    pub(crate) fixed_delta: f32,
    pub(crate) fixed_timestep: f32,
    pub(crate) interpolation_alpha: f32,
    pub(crate) time_scale: f32,
    pub(crate) clock_available: u32,
    pub(crate) paused: u32,
    pub(crate) _reserved0: u32,
    pub(crate) frame: [u32; 2],
    pub(crate) fixed_tick: [u32; 2],
    pub(crate) real_period: [u32; 2],
    pub(crate) virtual_period: [u32; 2],
    pub(crate) fixed_period: [u32; 2],
    pub(crate) _reserved1: [u32; 2],
    pub(crate) virtual_frame: [u32; 2],
    pub(crate) fixed_steps: u32,
    pub(crate) _reserved2: u32,
    pub(crate) globals: nara_render_data::GlobalShaderParams,
}

const _: () = assert!(std::mem::size_of::<WgpuViewUniform>() as u64 == VIEW_UNIFORM_BYTES);

impl WgpuViewUniform {
    pub(crate) fn capture(view: &ExtractedView, time: Option<CapturedRenderTime>) -> Option<Self> {
        let mapping = view.mapping_2d()?;
        let uniform = Self {
            world_to_clip: padded_columns(mapping.world_to_clip_matrix().to_cols_array_2d()),
            clip_to_world: padded_columns(mapping.clip_to_world_matrix().to_cols_array_2d()),
            viewport: [
                view.viewport.physical_x as f32,
                view.viewport.physical_y as f32,
                view.viewport.physical_width as f32,
                view.viewport.physical_height as f32,
            ],
            ..Self::zeroed()
        };
        Some(match time {
            Some(time) => uniform.with_clocks(
                time.real(),
                time.virtual_time(),
                time.render(),
                time.settings(),
            ),
            None => uniform,
        })
    }

    fn with_clocks(
        mut self,
        real: RealTime,
        virtual_time: VirtualTime,
        render: RenderTime,
        settings: RuntimeTimeSettings,
    ) -> Self {
        let fixed = render.fixed();
        (self.real_elapsed, self.real_period) = period_time(real.elapsed);
        (self.virtual_elapsed, self.virtual_period) = period_time(virtual_time.elapsed);
        (self.fixed_elapsed, self.fixed_period) = period_time(fixed.elapsed());
        self.real_delta = real.delta.as_secs_f32();
        self.virtual_delta = virtual_time.delta.as_secs_f32();
        self.fixed_delta = fixed.delta().as_secs_f32();
        self.fixed_timestep = fixed.timestep().as_secs_f32();
        self.interpolation_alpha = render.interpolation_alpha();
        self.time_scale = settings.time_scale();
        self.clock_available = 1;
        self.paused = u32::from(settings.paused());
        self.frame = counter_words(real.frame);
        self.virtual_frame = counter_words(virtual_time.frame);
        self.fixed_tick = counter_words(fixed.tick());
        self.fixed_steps = fixed.steps_this_frame();
        self
    }
}

fn padded_columns(columns: [[f32; 3]; 3]) -> [[f32; 4]; 3] {
    columns.map(|[x, y, z]| [x, y, z, 0.0])
}

fn counter_words(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

fn period_time(elapsed: Duration) -> (f32, [u32; 2]) {
    let remainder = Duration::new(
        elapsed.as_secs() % TIME_PERIOD_SECONDS,
        elapsed.subsec_nanos(),
    );
    let maximum = f32::from_bits((TIME_PERIOD_SECONDS as f32).to_bits() - 1);
    (
        remainder.as_secs_f32().min(maximum),
        counter_words(elapsed.as_secs() / TIME_PERIOD_SECONDS),
    )
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/sprite_tile/view_uniform/tests.rs"]
mod tests;
