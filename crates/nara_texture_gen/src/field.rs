//! Bounded row-major scalar fields. Operators leave their inputs intact.
use crate::{MAX_TEXTURE_GEN_DIM, TextureGenError as Error, TileDomain, WrapMode, pack::image};
use nara_asset::image::{ImageAsset, ImageColorSpace};
use nara_core::Color;

#[derive(Debug)]
pub struct Field2d {
    domain: TileDomain,
    values: Vec<f32>,
}

impl Field2d {
    pub fn new(width: u32, height: u32, fill: f32) -> Result<Self, Error> {
        let domain = TileDomain::new(width, height, WrapMode::Clamp)?;
        Ok(Self {
            domain,
            values: domain.filled(fill)?,
        })
    }

    pub fn width(&self) -> u32 {
        self.domain.width()
    }

    pub fn height(&self) -> u32 {
        self.domain.height()
    }

    pub fn domain(&self, wrap: WrapMode) -> TileDomain {
        let mut d = self.domain;
        d.wrap = wrap;
        d
    }

    pub fn values(&self) -> &[f32] {
        &self.values
    }

    pub fn values_mut(&mut self) -> &mut [f32] {
        &mut self.values
    }

    pub fn get(&self, x: i32, y: i32, wrap: WrapMode) -> f32 {
        self.values[self.domain(wrap).wrap_index(x, y)]
    }

    pub fn from_fn(
        width: u32,
        height: u32,
        f: impl Fn(f32, f32) -> f32 + Sync,
    ) -> Result<Self, Error> {
        Self::from_fn_threads(width, height, 1, f)
    }

    /// Pure callbacks produce the same bits for all stripe counts. Zero selects one
    /// worker. Wasm always uses the serial path. Native fan-out is capped at 64.
    pub fn from_fn_threads(
        width: u32,
        height: u32,
        threads: usize,
        f: impl Fn(f32, f32) -> f32 + Sync,
    ) -> Result<Self, Error> {
        let mut field = Self::new(width, height, 0.)?;
        let domain = field.domain;
        let evaluate = |start: usize, stripe: &mut [f32]| {
            for (row, values) in stripe.chunks_exact_mut(width as usize).enumerate() {
                for (x, out) in values.iter_mut().enumerate() {
                    let (u, v) = domain.pixel_center(x as u32, (start + row) as u32);
                    *out = f(u, v);
                }
            }
        };
        #[cfg(not(target_family = "wasm"))]
        if threads > 1 && height > 1 {
            let rows = (height as usize).div_ceil(threads.min(64));
            std::thread::scope(|scope| -> Result<(), Error> {
                for (i, stripe) in field.values.chunks_mut(rows * width as usize).enumerate() {
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || evaluate(i * rows, stripe))?;
                }
                Ok(())
            })?;
            return Ok(field);
        }

        #[cfg(target_family = "wasm")]
        let _ = threads;
        evaluate(0, &mut field.values);
        Ok(field)
    }

    pub fn sample_bilinear(&self, u: f32, v: f32, wrap: WrapMode) -> f32 {
        let axis = |t: f32, n: u32| {
            let t = match wrap {
                WrapMode::Repeat => t.rem_euclid(1.),
                WrapMode::Clamp => t.clamp(0., 1.),
            };
            let x = t * n as f32 - 0.5;
            (x.floor() as i32, x - x.floor())
        };
        let (x, a) = axis(u, self.width());
        let (y, b) = axis(v, self.height());
        let row = |j| self.get(x, j, wrap) * (1. - a) + self.get(x + 1, j, wrap) * a;
        row(y) * (1. - b) + row(y + 1) * b
    }

    fn generate(&self, mut f: impl FnMut(usize) -> f32) -> Result<Self, Error> {
        let mut output = Self::new(self.width(), self.height(), 0.)?;
        for (i, v) in output.values.iter_mut().enumerate() {
            *v = f(i);
        }
        Ok(output)
    }

    pub fn map(&self, mut f: impl FnMut(f32) -> f32) -> Result<Self, Error> {
        self.generate(|i| f(self.values[i]))
    }

    pub fn combine(&self, other: &Self, mut f: impl FnMut(f32, f32) -> f32) -> Result<Self, Error> {
        self.domain.check_size(other.domain)?;
        self.generate(|i| f(self.values[i], other.values[i]))
    }

    /// Linear extrapolation outside the input range.
    pub fn remap(&self, lo: f32, hi: f32, start: f32, end: f32) -> Result<Self, Error> {
        if lo == hi || ![lo, hi, start, end].into_iter().all(f32::is_finite) {
            return Err(Error::InvalidParameter("remap range"));
        }
        self.map(|x| start + (x - lo) / (hi - lo) * (end - start))
    }

    pub fn clamp(&self, lo: f32, hi: f32) -> Result<Self, Error> {
        if lo.is_nan() || hi.is_nan() || lo > hi {
            return Err(Error::InvalidParameter("clamp range"));
        }
        self.map(|x| x.clamp(lo, hi))
    }

    pub fn smoothstep(&self, lo: f32, hi: f32) -> Result<Self, Error> {
        if lo == hi || !lo.is_finite() || !hi.is_finite() {
            return Err(Error::InvalidParameter("smoothstep range"));
        }
        self.map(|x| {
            let t = ((x - lo) / (hi - lo)).clamp(0., 1.);
            t * t * (3. - 2. * t)
        })
    }

    pub fn invert(&self) -> Result<Self, Error> {
        self.map(|x| 1. - x)
    }

    /// Stretches the extrema to [0, 1]. Constant fields become zero.
    pub fn normalize(&self) -> Result<Self, Error> {
        let lo = self.values.iter().copied().fold(f32::INFINITY, f32::min);
        let hi = self
            .values
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max);
        if lo == hi {
            return Self::new(self.width(), self.height(), 0.);
        }
        self.remap(lo, hi, 0., 1.)
    }

    /// Displacements are measured in normalized tile coordinates.
    pub fn domain_warp(
        &self,
        dx: &Self,
        dy: &Self,
        strength: f32,
        wrap: WrapMode,
    ) -> Result<Self, Error> {
        self.domain.check_size(dx.domain)?;
        self.domain.check_size(dy.domain)?;
        if !strength.is_finite() {
            return Err(Error::InvalidParameter("warp strength"));
        }
        self.generate(|i| {
            let (u, v) = self
                .domain
                .pixel_center(i as u32 % self.width(), i as u32 / self.width());
            self.sample_bilinear(
                u + strength * dx.values[i],
                v + strength * dy.values[i],
                wrap,
            )
        })
    }

    pub fn box_blur(&self, radius: u32, wrap: WrapMode) -> Result<Self, Error> {
        self.separable(radius, wrap, |_| 1.)
    }

    pub fn gaussian_blur_separable(
        &self,
        radius: u32,
        sigma: f32,
        wrap: WrapMode,
    ) -> Result<Self, Error> {
        if !sigma.is_finite() || sigma <= 0. {
            return Err(Error::InvalidParameter("gaussian sigma"));
        }
        self.separable(radius, wrap, |x| (-0.5 * (x / sigma).powi(2)).exp())
    }

    fn separable(
        &self,
        radius: u32,
        wrap: WrapMode,
        weight: impl Fn(f32) -> f32,
    ) -> Result<Self, Error> {
        if radius > MAX_TEXTURE_GEN_DIM {
            return Err(Error::InvalidParameter("blur radius"));
        }
        let radius = radius as i32;
        let mut kernel = Vec::new();
        kernel.try_reserve_exact((2 * radius + 1) as usize)?;
        kernel.extend((-radius..=radius).map(|x| weight(x as f32)));
        let sum = kernel.iter().sum::<f32>();
        let pass = |field: &Self, dx: i32, dy: i32| {
            field.generate(|i| {
                let (x, y) = (
                    i as i32 % self.width() as i32,
                    i as i32 / self.width() as i32,
                );
                kernel
                    .iter()
                    .zip(-radius..=radius)
                    .map(|(w, k)| w * field.get(x + dx * k, y + dy * k, wrap))
                    .sum::<f32>()
                    / sum
            })
        };
        pass(&pass(self, 1, 0)?, 0, 1)
    }

    /// Returns horizontal and vertical derivatives per pixel, positive right and down.
    pub fn sobel_gradient(&self, wrap: WrapMode) -> Result<(Self, Self), Error> {
        let component = |dx: i32, dy: i32| {
            self.generate(|i| {
                let (x, y) = (
                    i as i32 % self.width() as i32,
                    i as i32 / self.width() as i32,
                );
                let diff = |k: i32| {
                    self.get(x + dx + k * dy, y + dy + k * dx, wrap)
                        - self.get(x - dx + k * dy, y - dy + k * dx, wrap)
                };
                (diff(-1) + 2. * diff(0) + diff(1)) / 8.
            })
        };
        Ok((component(1, 0)?, component(0, 1)?))
    }

    /// Values are linear intensities, encoded on export for sRGB targets.
    pub fn to_grayscale_image(&self, color_space: ImageColorSpace) -> Result<ImageAsset, Error> {
        image(self.domain, color_space, |i| {
            let x = self.values[i];
            Color::rgb(x, x, x)
        })
    }

    /// White RGB with the scalar in linear alpha.
    pub fn to_height_alpha_image(&self) -> Result<ImageAsset, Error> {
        image(self.domain, ImageColorSpace::Linear, |i| {
            Color::rgba(1., 1., 1., self.values[i])
        })
    }
}
