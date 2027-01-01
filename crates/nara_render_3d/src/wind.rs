use nara_ecs::World;
use nara_render_core::gpu::{GpuAllocation, GpuAllocationId};
use nara_render_core::gpu::{GpuEpoch, RenderPassContext};
use nara_render_data::GlobalShaderParams;
use nara_scene::spatial::wind3d::{EnvironmentSnapshot3d, SIZE, texel};
use nara_scene::{EnvironmentFrame3d, WorldWind3d};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExtractedWind3d {
    time_seconds: f64,
    snapshot: EnvironmentSnapshot3d,
}

/// Exempt cameras already use the absolute basis, including during a rebase.
pub fn wind_origin(
    temporal: &crate::ViewTemporalContext,
    origin: nara_core::Vec3,
    camera_origin_exempt: bool,
) -> [f64; 3] {
    if camera_origin_exempt {
        origin.as_dvec3()
    } else {
        temporal.world_position_f64(origin)
    }
    .to_array()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommittedWind {
    pub(crate) environment: EnvironmentFrame3d,
    pub(crate) view_origin: [f64; 3],
}

impl ExtractedWind3d {
    pub(crate) fn capture(world: &World) -> Self {
        Self {
            snapshot: EnvironmentSnapshot3d::capture(world),
            ..Self::default()
        }
    }

    pub(crate) fn at_time(self, time_seconds: f64) -> Self {
        Self {
            time_seconds,
            ..self
        }
    }

    pub(crate) fn globals(self, origin: [f64; 3]) -> GlobalShaderParams {
        GlobalShaderParams::from_environment(&self.current(), origin)
    }

    pub(crate) fn current(self) -> EnvironmentFrame3d {
        self.snapshot.current(self.time_seconds)
    }

    pub(crate) fn previous_globals(
        self,
        delta_seconds: f32,
        origin: [f64; 3],
    ) -> GlobalShaderParams {
        let previous = self
            .snapshot
            .previous(self.time_seconds, f64::from(delta_seconds));
        GlobalShaderParams::from_environment(&previous, origin)
    }
}

/// Borrowed global wind field and the residency token for its sampled texture.
#[derive(Clone, Debug)]
pub struct WindField3d {
    pub params: WorldWind3d,
    /// True when the world provides environment history or an active wind component.
    pub authored: bool,
    pub time_seconds: f32,
    /// RGBA8 UNORM channels contain rolling gust, fine gust, and XZ curl.
    /// Use a linear repeat sampler and decode each channel with `value * 2 - 1`.
    pub noise: wgpu::TextureView,
    pub noise_residency: GpuAllocationId,
    wind: ExtractedWind3d,
    previous_committed: Option<CommittedWind>,
}

impl WindField3d {
    /// The same extracted environment used by material vertex displacement.
    pub fn environment(&self) -> EnvironmentFrame3d {
        self.wind.current()
    }

    /// Last submitted environment committed for this view, when temporal history is continuous.
    pub fn previous_environment(&self) -> Option<EnvironmentFrame3d> {
        self.previous_committed
            .map(|committed| committed.environment)
    }

    /// Packs the extracted environment at the supplied absolute view origin.
    pub fn globals(&self, origin: [f64; 3]) -> GlobalShaderParams {
        self.wind.globals(origin)
    }

    /// Packs the previous environment at the supplied absolute view origin.
    /// Uses the view's committed previous-frame environment when available, otherwise
    /// falls back to the submitted environment history or rewound virtual time.
    pub fn previous_globals(&self, delta_seconds: f32, origin: [f64; 3]) -> GlobalShaderParams {
        if let Some(committed) = self.previous_committed {
            GlobalShaderParams::from_environment(&committed.environment, origin)
        } else {
            self.wind.previous_globals(delta_seconds, origin)
        }
    }

    /// Packs the previous frame's view globals at its exact committed `f64` view origin,
    /// avoiding `f32` rebase rounding loss when matching stock PBR motion replay.
    pub fn previous_view_globals(
        &self,
        delta_seconds: f32,
        fallback_origin: [f64; 3],
    ) -> GlobalShaderParams {
        if let Some(committed) = self.previous_committed {
            GlobalShaderParams::from_environment(&committed.environment, committed.view_origin)
        } else {
            self.wind.previous_globals(delta_seconds, fallback_origin)
        }
    }
}

pub(crate) struct WindNoise {
    pub(crate) epoch: GpuEpoch,
    view: wgpu::TextureView,
    residency: GpuAllocation,
}

impl WindNoise {
    pub(crate) fn new(context: &mut RenderPassContext<'_>) -> Self {
        let size = wgpu::Extent3d {
            width: SIZE as u32,
            height: SIZE as u32,
            depth_or_array_layers: 1,
        };
        let texture =
            context.create_sampled_texture("3D wind noise", size, wgpu::TextureFormat::Rgba8Unorm);
        let pixels: Vec<_> = (0..SIZE)
            .flat_map(|y| (0..SIZE).map(move |x| texel(x, y)))
            .collect();
        context.write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(&pixels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.width * 4),
                rows_per_image: Some(size.height),
            },
            size,
        );
        Self {
            epoch: context.epoch,
            view: texture.create_view(&Default::default()),
            residency: GpuAllocation::default(),
        }
    }

    pub(crate) fn view(&self, wind: ExtractedWind3d) -> WindField3d {
        self.view_with_previous(wind, None)
    }

    pub(crate) fn view_with_previous(
        &self,
        wind: ExtractedWind3d,
        previous_committed: Option<CommittedWind>,
    ) -> WindField3d {
        WindField3d {
            params: wind.current().wind,
            authored: wind.snapshot.authored_wind().is_some(),
            time_seconds: wind.time_seconds as f32,
            wind,
            previous_committed,
            noise: self.view.clone(),
            noise_residency: self.residency.id(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/wind.rs"]
mod tests;
