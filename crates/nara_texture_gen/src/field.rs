//! Bounded row-major scalar fields. Operators leave their inputs intact.
use crate::{MAX_TEXTURE_GEN_DIM, TextureGenError as Error, TileDomain, WrapMode, pack::image};
use nara_asset_formats::image::{ImageAsset, ImageColorSpace};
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

    pub(crate) fn validate_finite(&self) -> Result<(), Error> {
        if self.values.iter().any(|x| !x.is_finite()) {
            return Err(Error::InvalidParameter("non-finite field value"));
        }
        Ok(())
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
            let workers = threads.min(64).min(height as usize);
            std::thread::scope(|scope| -> Result<(), Error> {
                let mut remaining = field.values.as_mut_slice();
                let mut start = 0;
                for i in 1..workers {
                    let end = i * height as usize / workers;
                    let (stripe, rest) = remaining.split_at_mut((end - start) * width as usize);
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || evaluate(start, stripe))?;
                    remaining = rest;
                    start = end;
                }
                evaluate(start, remaining);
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
            f64::from(t) * f64::from(n) - 0.5
        };
        self.sample_pixel(axis(u, self.width()), axis(v, self.height()), wrap)
    }

    fn sample_pixel(&self, x: f64, y: f64, wrap: WrapMode) -> f32 {
        let (a, b) = (x - x.floor(), y - y.floor());
        let (x, y) = (x.floor() as i32, y.floor() as i32);
        let row = |j| {
            f64::from(self.get(x, j, wrap)) * (1. - a) + f64::from(self.get(x + 1, j, wrap)) * a
        };
        (row(y) * (1. - b) + row(y + 1) * b) as f32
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

    /// Linearly map lo to start and hi to end, clamping outside the input range.
    pub fn remap(&self, lo: f32, hi: f32, start: f32, end: f32) -> Result<Self, Error> {
        if lo == hi || ![lo, hi, start, end].into_iter().all(f32::is_finite) {
            return Err(Error::InvalidParameter("remap range"));
        }
        let (lo, hi, start, end) = if lo < hi {
            (lo, hi, start, end)
        } else {
            (hi, lo, end, start)
        };
        self.map(|x| {
            if x <= lo {
                return start;
            }
            if x >= hi {
                return end;
            }
            if (start, end) == (lo, hi) {
                return x;
            }
            if (start, end) == (-lo, -hi) {
                return -x;
            }
            let [x, lo, hi, start, end] = [x, lo, hi, start, end].map(f64::from);
            let width = hi - lo;
            // Opposite signs can cancel even at the midpoint. Expand the weighted
            // numerator before subtracting widely separated input coordinates.
            if start * end < 0. {
                return (crate::sum_products([start * hi, -start * x, end * x, -end * lo]) / width)
                    as f32;
            }
            let (left, right) = (x - lo, hi - x);
            if left <= right {
                (start + (end - start) * left / width) as f32
            } else {
                (end + (start - end) * right / width) as f32
            }
        })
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
        let (lo, hi) = (f64::from(lo), f64::from(hi));
        self.map(|x| {
            let t = ((f64::from(x) - lo) / (hi - lo)).clamp(0., 1.);
            (t * t * (3. - 2. * t)) as f32
        })
    }

    pub fn invert(&self) -> Result<Self, Error> {
        self.map(|x| 1. - x)
    }

    /// Stretches the extrema to [0, 1]. Constant fields become zero.
    pub fn normalize(&self) -> Result<Self, Error> {
        self.validate_finite()?;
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
        self.validate_finite()?;
        self.domain.check_size(dx.domain)?;
        self.domain.check_size(dy.domain)?;
        if !strength.is_finite() {
            return Err(Error::InvalidParameter("warp strength"));
        }
        dx.validate_finite()?;
        dy.validate_finite()?;
        // Work in pixel coordinates so even non-power-of-two tile centers are exact.
        let shift = |pixel: u32, n: u32, offset: f32| {
            let delta = f64::from(strength) * f64::from(offset);
            let delta = match wrap {
                WrapMode::Repeat => delta.rem_euclid(1.),
                WrapMode::Clamp => delta.clamp(-1., 1.),
            };
            f64::from(pixel) + delta * f64::from(n)
        };
        self.generate(|i| {
            self.sample_pixel(
                shift(i as u32 % self.width(), self.width(), dx.values[i]),
                shift(i as u32 / self.width(), self.height(), dy.values[i]),
                wrap,
            )
        })
    }

    /// Two sliding passes. Whole repeated tiles and clamped tails cost O(1)
    /// per line after summing at most one tile, even for very large radii.
    pub fn box_blur(&self, radius: u32, wrap: WrapMode) -> Result<Self, Error> {
        self.validate_finite()?;
        if radius > MAX_TEXTURE_GEN_DIM {
            return Err(Error::InvalidParameter("blur radius"));
        }
        if radius == 0 {
            return self.map(|v| v);
        }
        let r = radius as i32;
        let size = 2 * r + 1;
        let pass = |field: &Self, n: i32, stride: usize, lines: usize, step: usize| {
            let mut output = Self::new(field.width(), field.height(), 0.)?;
            for line in 0..lines {
                let index = |i: i32| line * step + i as usize * stride;
                let sample = |i: i32| {
                    let i = match wrap {
                        WrapMode::Clamp => i.clamp(0, n - 1),
                        WrapMode::Repeat => i.rem_euclid(n),
                    };
                    f64::from(field.values[index(i)])
                };
                let mut sum = WindowSum::default();
                match wrap {
                    WrapMode::Clamp => {
                        sum.add(sample(0), r);
                        for i in 0..=r.min(n - 1) {
                            sum.add(sample(i), 1);
                        }
                        sum.add(sample(n - 1), (r + 1 - n).max(0));
                    }
                    WrapMode::Repeat => {
                        if size >= n {
                            for i in 0..n {
                                sum.add(sample(i), size / n);
                            }
                        }
                        for i in -r..-r + size % n {
                            sum.add(sample(i), 1);
                        }
                    }
                }
                for i in 0..n {
                    output.values[index(i)] = (sum.total() / f64::from(size)) as f32;
                    sum.add(sample(i - r), -1);
                    sum.add(sample(i + r + 1), 1);
                }
            }
            Ok::<_, Error>(output)
        };
        let (w, h) = (self.width() as usize, self.height() as usize);
        let horizontal = pass(self, w as i32, 1, h, w)?;
        pass(&horizontal, h as i32, w, w, 1)
    }

    /// Limit the kernel to radius 256 and both passes to 512 Mi taps combined.
    pub fn gaussian_blur_separable(
        &self,
        radius: u32,
        sigma: f32,
        wrap: WrapMode,
    ) -> Result<Self, Error> {
        self.validate_finite()?;
        if !sigma.is_finite() || sigma <= 0. {
            return Err(Error::InvalidParameter("gaussian sigma"));
        }
        if radius > 256
            || 2 * self.values.len() as u64 * (2 * u64::from(radius) + 1) > 512 * 1024 * 1024
        {
            return Err(Error::InvalidParameter("gaussian blur budget"));
        }
        let weight = |x: i32| (-0.5 * (f64::from(x) / f64::from(sigma)).powi(2)).exp();
        let radius = radius as i32;
        let mut kernel = Vec::new();
        kernel.try_reserve_exact((2 * radius + 1) as usize)?;
        kernel.extend((-radius..=radius).map(weight));
        let sum = kernel.iter().sum::<f64>();
        let pass = |field: &Self, dx: i32, dy: i32| {
            field.generate(|i| {
                let (x, y) = (
                    i as i32 % self.width() as i32,
                    i as i32 / self.width() as i32,
                );
                (kernel
                    .iter()
                    .zip(-radius..=radius)
                    .map(|(w, k)| w * f64::from(field.get(x + dx * k, y + dy * k, wrap)))
                    .sum::<f64>()
                    / sum) as f32
            })
        };
        pass(&pass(self, 1, 0)?, 0, 1)
    }

    /// Returns horizontal and vertical derivatives per pixel, positive right and down.
    pub fn sobel_gradient(&self, wrap: WrapMode) -> Result<(Self, Self), Error> {
        self.validate_finite()?;
        let component = |dx: i32, dy: i32| {
            self.generate(|i| {
                let (x, y) = (
                    i as i32 % self.width() as i32,
                    i as i32 / self.width() as i32,
                );
                let diff = |k: i32| {
                    f64::from(self.get(x + dx + k * dy, y + dy + k * dx, wrap))
                        - f64::from(self.get(x - dx + k * dy, y - dy + k * dx, wrap))
                };
                ((diff(-1) + 2. * diff(0) + diff(1)) / 8.) as f32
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

// Bins span eight exponents, so even a full window of f32 significands and
// repeat counts fits exactly in f64. Leaving a bin never erases smaller bins.
#[derive(Default)]
struct WindowSum {
    bins: [f64; 32],
    active: u32,
}
impl WindowSum {
    fn add(&mut self, x: f64, count: i32) {
        let i = (((x as f32).to_bits() >> 26) & 31) as usize;
        self.bins[i] += x * f64::from(count);
        if self.bins[i] == 0. {
            self.active &= !(1 << i);
        } else {
            self.active |= 1 << i;
        }
    }
    fn total(&self) -> f64 {
        let mut mask = self.active;
        let (mut sum, mut error) = (0f64, 0f64);
        while mask != 0 {
            let x = self.bins[mask.trailing_zeros() as usize];
            mask &= mask - 1;
            let next = sum + x;
            error += if sum.abs() >= x.abs() {
                (sum - next) + x
            } else {
                (x - next) + sum
            };
            sum = next;
        }
        sum + error
    }
}
#[test]
fn leaving_large_sample_restores_small_window() {
    let mut f = Field2d::new(4, 1, 1.).unwrap();
    f.values_mut()[0] = 1e20;
    let result = f.box_blur(1, WrapMode::Clamp).unwrap();
    assert_eq!(&result.values()[2..], &[1., 1.]);
    assert_eq!(f.box_blur(1, WrapMode::Repeat).unwrap().values()[2], 1.);
}

#[test]
fn smoothstep_spans_the_full_finite_range() {
    let mut field = Field2d::new(3, 1, 0.).unwrap();
    field
        .values_mut()
        .copy_from_slice(&[f32::MIN, 0., f32::MAX]);
    assert_eq!(
        field.smoothstep(f32::MIN, f32::MAX).unwrap().values(),
        [0., 0.5, 1.]
    );
    assert_eq!(
        field.smoothstep(f32::MAX, f32::MIN).unwrap().values(),
        [1., 0.5, 0.]
    );
}

#[test]
fn remap_preserves_endpoints_and_clamps_in_both_directions() {
    let mut field = Field2d::new(5, 1, 0.).unwrap();
    field.values_mut().copy_from_slice(&[-2., -1., 0., 1., 2.]);
    let m = f32::MAX;
    assert_eq!(
        field.remap(-1., 1., m, 1.).unwrap().values(),
        [m, m, m / 2., 1., 1.]
    );
    assert_eq!(
        field.remap(1., -1., -m, 1.).unwrap().values(),
        [1., 1., -m / 2., -m, -m]
    );
}

#[test]
fn sobel_scales_extreme_differences_before_narrowing() {
    for (w, h, expected) in [(3, 1, (f32::MAX, 0.)), (1, 3, (0., f32::MAX))] {
        let mut field = Field2d::new(w, h, 0.).unwrap();
        field
            .values_mut()
            .copy_from_slice(&[f32::MIN, 0., f32::MAX]);
        for wrap in [WrapMode::Clamp, WrapMode::Repeat] {
            let (dx, dy) = field.sobel_gradient(wrap).unwrap();
            assert_eq!((dx.values()[1], dy.values()[1]), expected);
        }
    }
}

#[test]
fn remap_preserves_small_interior_values_across_extreme_ranges() {
    let m = 2_f32.powi(80);
    let mut field = Field2d::new(5, 1, 0.).unwrap();
    let values = [-m, -1., 0., 1., m];
    field.values_mut().copy_from_slice(&values);
    for (lo, hi, start, end, expected) in [
        (-m, 0., m, 0., [m, 1., 0., 0., 0.]),
        (-m, m, -m, m, values),
        (-m, m, m, -m, values.map(|x| -x)),
        (-m, m, -m / 2., m / 2., values.map(|x| x / 2.)),
        (0., m, 0., -m / 2., [0., 0., 0., -0.5, -m / 2.]),
    ] {
        assert_eq!(field.remap(lo, hi, start, end).unwrap().values(), expected);
        assert_eq!(field.remap(hi, lo, end, start).unwrap().values(), expected);
    }
}

#[test]
fn filters_reject_nonfinite_samples_before_processing() {
    let zero = Field2d::new(5, 3, 0.).unwrap();
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut field = Field2d::new(5, 3, 1.).unwrap();
        field.values_mut()[7] = value;
        for wrap in [WrapMode::Clamp, WrapMode::Repeat] {
            for result in [
                field.normalize(),
                field.box_blur(0, wrap),
                field.box_blur(1, wrap),
                field.gaussian_blur_separable(1, 1., wrap),
                field.sobel_gradient(wrap).map(|g| g.0),
                field.domain_warp(&zero, &zero, 1., wrap),
            ] {
                assert!(matches!(
                    result,
                    Err(Error::InvalidParameter("non-finite field value"))
                ));
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn caller_evaluates_one_stripe() {
    let caller = std::thread::current().id();
    let workers = std::sync::Mutex::new(std::collections::HashSet::new());
    let field = Field2d::from_fn_threads(4, 5, 4, |_, _| {
        workers.lock().unwrap().insert(std::thread::current().id());
        if std::thread::current().id() == caller {
            1.
        } else {
            0.
        }
    })
    .unwrap();
    assert_eq!(workers.into_inner().unwrap().len(), 4);
    assert_eq!(field.values().iter().sum::<f32>(), 8.);
}
