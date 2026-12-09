use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Vec2};
use nara_render_core::ViewportRect;
use nara_render_data::ClipMask2d;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scissor {
    x: u32,
    y: u32,
    right: u32,
    bottom: u32,
}

impl From<ViewportRect> for Scissor {
    fn from(viewport: ViewportRect) -> Self {
        Self {
            x: viewport.physical_x,
            y: viewport.physical_y,
            right: viewport.physical_x.saturating_add(viewport.physical_width),
            bottom: viewport.physical_y.saturating_add(viewport.physical_height),
        }
    }
}

impl Scissor {
    fn intersect(self, other: Self) -> Self {
        Self {
            x: self.x.max(other.x),
            y: self.y.max(other.y),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        self.x >= self.right || self.y >= self.bottom
    }

    fn contains(self, pixel: Vec2) -> bool {
        let pixel = pixel.as_dvec2();
        (f64::from(self.x)..f64::from(self.right)).contains(&pixel.x)
            && (f64::from(self.y)..f64::from(self.bottom)).contains(&pixel.y)
    }

    pub(crate) fn apply(self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_scissor_rect(self.x, self.y, self.right - self.x, self.bottom - self.y);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Mask {
    x_axis: [f32; 2],
    y_axis: [f32; 2],
    translation: [f32; 2],
    half_size: [f32; 2],
    radius: f32,
    mode: u32,
    padding: [u32; 2],
}

impl Mask {
    pub(crate) fn clip(
        pixel_from_local: Affine2,
        clip: ClipMask2d,
        scissor: &mut Scissor,
    ) -> Option<Self> {
        let half = clip.size.as_dvec2() * 0.5;
        let basis = pixel_from_local.matrix2.as_dmat2();
        let determinant = basis.determinant();
        if !half.is_finite()
            || half.min_element() <= 0.0
            || !determinant.is_finite()
            || determinant == 0.0
        {
            return clip.inverted.then(Self::zeroed);
        }
        let radius = f64::from(clip.corner_radius)
            .max(0.0)
            .min(half.min_element());
        let horizontal = basis.x_axis * half.x;
        let vertical = basis.y_axis * half.y;
        const PIXEL_EPSILON: f64 = 0.0001;
        let aligned = (horizontal.y.abs() <= PIXEL_EPSILON && vertical.x.abs() <= PIXEL_EPSILON)
            || (horizontal.x.abs() <= PIXEL_EPSILON && vertical.y.abs() <= PIXEL_EPSILON);
        let center = pixel_from_local.translation.as_dvec2();
        if aligned && radius == 0.0 && !clip.inverted {
            let half = horizontal.abs() + vertical.abs();
            let sample = Vec2::splat(0.5).as_dvec2();
            let minimum = (center - half - sample).ceil();
            let maximum = (center + half - sample).floor() + Vec2::ONE.as_dvec2();
            *scissor = scissor.intersect(Scissor {
                x: minimum.x as u32,
                y: minimum.y as u32,
                right: maximum.x as u32,
                bottom: maximum.y as u32,
            });
            return Some(Self::zeroed());
        }
        let scale = half.max_element().recip();
        let inverse = basis.inverse() * scale;
        let x_axis = inverse.x_axis.as_vec2();
        let y_axis = inverse.y_axis.as_vec2();
        let translation = (-inverse * center).as_vec2();
        (x_axis.is_finite() && y_axis.is_finite() && translation.is_finite()).then(|| Self {
            x_axis: x_axis.to_array(),
            y_axis: y_axis.to_array(),
            translation: translation.to_array(),
            half_size: (half * scale).as_vec2().to_array(),
            radius: (radius * scale) as f32,
            mode: if clip.inverted { 2 } else { 1 },
            padding: [0; 2],
        })
    }

    pub(crate) fn uses_stencil(self) -> bool {
        self.mode != 0
    }

    fn contains(self, pixel: Vec2) -> bool {
        let local = Vec2::from_array(self.x_axis) * pixel.x
            + Vec2::from_array(self.y_axis) * pixel.y
            + Vec2::from_array(self.translation);
        let q = local.abs() - (Vec2::from_array(self.half_size) - self.radius);
        let distance = q.max(Vec2::ZERO).length() + q.max_element().min(0.0) - self.radius;
        (distance <= 0.0) != (self.mode == 2)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ClipEntry {
    pub(crate) mask: Mask,
    pub(crate) parent: Option<usize>,
    pub(crate) offset: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewClip {
    pub(crate) scissor: Scissor,
    pub(crate) mask: Option<usize>,
}

impl ViewClip {
    pub(crate) fn contains(self, pixel: Vec2, masks: &[ClipEntry]) -> bool {
        if !self.scissor.contains(pixel) {
            return false;
        }
        let mut mask = self.mask;
        while let Some(index) = mask {
            let entry = &masks[index];
            if !entry.mask.contains(pixel) {
                return false;
            }
            mask = entry.parent;
        }
        true
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sprite_render/clip/tests.rs"]
mod tests;
