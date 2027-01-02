use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec3};

use crate::{Fog3d, FogMode3d};

/// Layout entry for a read-only atmospheric scattering LUT.
pub fn froxel_lut_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    // The full PBR tier can use all sampled texture slots. Use a read-only storage
    // texture with explicit filtering so existing custom material layouts still fit.
    use nara_render_core::gpu::LayoutEntries;
    LayoutEntries(wgpu::ShaderStages::FRAGMENT).at(
        binding,
        LayoutEntries::storage_texture(
            wgpu::StorageTextureAccess::ReadOnly,
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureViewDimension::D3,
        ),
    )
}

/// Creates the zero-scattering fallback for a view without a volume.
pub fn empty_froxel_lut(device: &wgpu::Device) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_3d_empty_froxel_lut"),
            size: wgpu::Extent3d::default(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default())
}

/// Binds a scattering volume to the layout from [`froxel_lut_layout`].
pub fn froxel_lut_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    nara_render_core::gpu::texture_binding(binding, view)
}

/// Camera ray and analytic fog in the stock WESL uniform layout.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct FogCamera {
    eye: [f32; 4],
    forward: [f32; 4],
    settings: ViewFog,
}

impl FogCamera {
    pub fn new(camera: crate::CameraGeometry3d, settings: ViewFog) -> Self {
        // Orthographic reconstruction is relative to the near plane. The fourth component
        // still distinguishes orthographic rays from perspective rays starting at the eye.
        let origin = if camera.eye.w == 0.0 {
            camera.near_center.extend(0.0)
        } else {
            camera.eye
        };
        Self {
            eye: origin.to_array(),
            forward: camera.forward.extend(0.0).to_array(),
            settings,
        }
    }

    pub fn origin(&self) -> Vec3 {
        Vec3::from_slice(&self.eye)
    }
}

/// Sanitized analytic fog and exposure for the stock WESL `ViewFog` layout.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct ViewFog {
    color_mode: [f32; 4],
    profile: [f32; 4],
    sun_color: [f32; 4],
    sun_direction: [f32; 4],
    near_center: [f32; 4],
}

impl Default for ViewFog {
    fn default() -> Self {
        Self {
            near_center: [0.0, 0.0, 0.0, 1.0],
            ..Self::zeroed()
        }
    }
}

impl ViewFog {
    pub(super) fn new(fog: Fog3d, near_center: Vec3, sun_direction: Vec3) -> Self {
        let (mode, start_or_density, end) = match fog.mode {
            FogMode3d::Linear { start, end }
                if start.is_finite()
                    && start >= 0.0
                    && end.is_finite()
                    && end - start >= f32::MIN_POSITIVE =>
            {
                (1.0, start, end)
            }
            FogMode3d::Exponential { density } if density.is_finite() && density > 0.0 => {
                (2.0, density, 0.0)
            }
            FogMode3d::ExponentialSquared { density } if density.is_finite() && density > 0.0 => {
                (3.0, density, 0.0)
            }
            _ => return Self::default(),
        };
        if !fog.base_height.is_finite()
            || !fog.height_falloff.is_finite()
            || fog.height_falloff < 0.0
        {
            return Self::default();
        }

        Self {
            color_mode: linear_rgb(fog.color).extend(mode).to_array(),
            profile: [fog.base_height, fog.height_falloff, start_or_density, end],
            sun_color: linear_rgb(fog.sun_scattering).extend(0.0).to_array(),
            sun_direction: sun_direction.extend(0.0).to_array(),
            near_center: near_center.extend(1.0).to_array(),
        }
    }

    pub fn relative_to(mut self, origin: Vec3) -> Self {
        self.profile[0] = (f64::from(self.profile[0]) - f64::from(origin.y)) as f32;
        for (coordinate, offset) in self.near_center.iter_mut().zip(origin.to_array()) {
            *coordinate = (f64::from(*coordinate) - f64::from(offset)) as f32;
        }
        self
    }

    /// Replace the rebased near center with the one from the origin-free projection.
    pub fn set_near_center(&mut self, center: Vec3) {
        self.near_center[..3].copy_from_slice(&center.to_array());
    }

    pub(super) fn pre_exposure(&self) -> f32 {
        self.near_center[3]
    }

    pub(super) fn with_exposure(mut self, stops: f32) -> Self {
        self.near_center[3] = if stops.is_finite() {
            stops.clamp(-32.0, 32.0).exp2()
        } else {
            1.0
        };
        self
    }

    pub(super) fn metadata_fields(&self) -> (nara_core::LinearRgb, nara_core::Vec4, u32) {
        (
            nara_core::LinearRgb::new(self.color_mode[0], self.color_mode[1], self.color_mode[2]),
            nara_core::Vec4::from_array(self.profile),
            self.color_mode[3] as u32,
        )
    }
}

fn linear_rgb(color: Color) -> Vec3 {
    Vec3::from_array([color.r, color.g, color.b].map(|channel| {
        if channel.is_finite() {
            channel.clamp(0.0, nara_core::MAX_HALF_FLOAT)
        } else {
            0.0
        }
    }))
}
