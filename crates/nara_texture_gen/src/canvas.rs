//! Straight-alpha linear sRGB compositing. Geometry and gradient coordinates
//! are in pixels, with the top-left pixel centered at (0.5, 0.5).
use crate::{Field2d, TextureGenError as Error, TileDomain, WrapMode, pack::image, sdf};
use nara_asset_formats::image::{ImageAsset, ImageColorSpace};
use nara_core::{Color, UVec2, Vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode2d {
    Normal,
    Multiply,
    Add,
    Screen,
    Overlay,
    Max,
    Min,
}

impl BlendMode2d {
    /// Source-over. The blend function applies only where both layers contribute.
    pub fn blend(self, dst: Color, src: Color) -> Color {
        let s = src.a.clamp(0., 1.);
        let d = dst.a.clamp(0., 1.);
        if s == 0. {
            return dst;
        }
        let alpha = s + d * (1. - s);
        let channel = |a: f32, b: f32| {
            let overlap = match self {
                Self::Normal => b,
                Self::Multiply => a * b,
                Self::Add => (a + b).min(1.),
                Self::Screen => a + b - a * b,
                Self::Overlay if a <= 0.5 => 2. * a * b,
                Self::Overlay => 1. - 2. * (1. - a) * (1. - b),
                Self::Max => a.max(b),
                Self::Min => a.min(b),
            };
            (s * (1. - d) * b + s * d * overlap + (1. - s) * d * a) / alpha
        };
        Color::rgba(
            channel(dst.r, src.r),
            channel(dst.g, src.g),
            channel(dst.b, src.b),
            alpha,
        )
    }
}

#[derive(Debug)]
pub struct Canvas2d {
    pub(crate) domain: TileDomain,
    pixels: Vec<Color>,
}

impl Canvas2d {
    pub fn new(width: u32, height: u32) -> Result<Self, Error> {
        let domain = TileDomain::new(width, height, WrapMode::Clamp)?;
        Ok(Self {
            domain,
            pixels: domain.filled(Color::TRANSPARENT)?,
        })
    }

    pub fn width(&self) -> u32 {
        self.domain.width()
    }

    pub fn height(&self) -> u32 {
        self.domain.height()
    }

    pub fn pixels(&self) -> &[Color] {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut [Color] {
        &mut self.pixels
    }

    pub fn fill_color(&mut self, color: Color) {
        self.pixels.fill(color);
    }

    /// Replace each pixel, visiting integer pixel indices in row-major order.
    pub fn fill_fn(&mut self, mut f: impl FnMut(u32, u32) -> Color) {
        let width = self.width();
        for (i, p) in self.pixels.iter_mut().enumerate() {
            *p = f(i as u32 % width, i as u32 / width);
        }
    }

    fn gradient(&mut self, a: Color, b: Color, parameter: impl Fn(Vec2) -> f32) {
        if !finite_color(a) || !finite_color(b) {
            return;
        }
        self.fill_fn(|x, y| {
            let t = parameter(center(x, y)).clamp(0., 1.);
            let mix = |a: f32, b: f32| a * (1. - t) + b * t;
            Color::rgba(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b), mix(a.a, b.a))
        });
    }

    pub fn fill_gradient_linear(&mut self, start: Vec2, end: Vec2, a: Color, b: Color) {
        if !start.is_finite() || !end.is_finite() {
            return;
        }
        self.gradient(a, b, |p| sdf::project_segment(p, start, end).t);
    }

    pub fn fill_gradient_radial(&mut self, origin: Vec2, radius: f32, a: Color, b: Color) {
        if !origin.is_finite() || !radius.is_finite() || radius <= 0. {
            return;
        }
        self.gradient(a, b, |p| {
            let delta = p.as_dvec2() - origin.as_dvec2();
            (delta.x.hypot(delta.y) / f64::from(radius)) as f32
        });
    }

    pub fn fill_from_field(
        &mut self,
        field: &Field2d,
        mut ramp_fn: impl FnMut(f32) -> Color,
    ) -> Result<(), Error> {
        self.domain.check_size(field.domain(WrapMode::Clamp))?;
        for (p, &v) in self.pixels.iter_mut().zip(field.values()) {
            *p = ramp_fn(v);
        }
        Ok(())
    }

    pub fn apply_palette_map(&mut self, mut palette: impl FnMut(Color) -> Color) {
        for p in &mut self.pixels {
            *p = palette(*p);
        }
    }

    pub fn blend_layer(
        &mut self,
        layer: &Self,
        mode: BlendMode2d,
        opacity: f32,
    ) -> Result<(), Error> {
        self.domain.check_size(layer.domain)?;
        if !opacity.is_finite() {
            return Err(Error::InvalidParameter("layer opacity"));
        }
        let opacity = opacity.clamp(0., 1.);
        for (p, &src) in self.pixels.iter_mut().zip(&layer.pixels) {
            *p = mode.blend(
                *p,
                Color {
                    a: src.a * opacity,
                    ..src
                },
            );
        }
        Ok(())
    }

    /// Composite a signed distance field in pixels with one-pixel antialiasing.
    pub fn stamp_sdf_mask(
        &mut self,
        field: &Field2d,
        color: Color,
        mode: BlendMode2d,
    ) -> Result<(), Error> {
        self.domain.check_size(field.domain(WrapMode::Clamp))?;
        for (p, &d) in self.pixels.iter_mut().zip(field.values()) {
            *p = mode.blend(*p, covered(color, d));
        }
        Ok(())
    }

    fn draw(&mut self, min: UVec2, max: UVec2, color: Color, distance: impl Fn(Vec2) -> f32) {
        let w = self.width();
        for y in min.y..max.y.min(self.height()) {
            for x in min.x..max.x.min(w) {
                let p = &mut self.pixels[(y * w + x) as usize];
                *p = BlendMode2d::Normal.blend(*p, covered(color, distance(center(x, y))));
            }
        }
    }

    pub fn draw_rect(&mut self, min: Vec2, max: Vec2, color: Color) {
        if !min.is_finite()
            || !max.is_finite()
            || min.x >= max.x
            || min.y >= max.y
            || !finite_color(color)
        {
            return;
        }
        self.draw(min.floor().as_uvec2(), max.ceil().as_uvec2(), color, |p| {
            let q = (min - p).max(p - max);
            q.max(Vec2::ZERO).length() + q.max_element().min(0.)
        });
    }

    pub fn draw_disc(&mut self, origin: Vec2, radius: f32, color: Color) {
        if !origin.is_finite() || !radius.is_finite() || radius <= 0. || !finite_color(color) {
            return;
        }
        let origin = origin.as_dvec2();
        let radius = f64::from(radius);
        let min = (origin - radius).floor().as_uvec2();
        let max = (origin + radius).ceil().as_uvec2();
        self.draw(min, max, color, |p| {
            let delta = p.as_dvec2() - origin;
            (delta.x.hypot(delta.y) - radius) as f32
        });
    }

    pub fn draw_line_aa(&mut self, a: Vec2, b: Vec2, width: f32, color: Color) {
        let w = self.width();
        if !a.is_finite()
            || !b.is_finite()
            || !width.is_finite()
            || width <= 0.
            || !finite_color(color)
        {
            return;
        }
        capsule_pixels(a, b, width, w, self.height(), |x, y| {
            let d = sdf::sd_capsule(center(x, y), a, b, width * 0.5);
            let p = &mut self.pixels[(y * w + x) as usize];
            *p = BlendMode2d::Normal.blend(*p, covered(color, d));
        });
    }

    pub fn into_image_asset(self, color_space: ImageColorSpace) -> Result<ImageAsset, Error> {
        image(self.domain, color_space, |i| self.pixels[i])
    }
}

fn finite_color(color: Color) -> bool {
    color.to_array().into_iter().all(f32::is_finite)
}

fn center(x: u32, y: u32) -> Vec2 {
    Vec2::new(x as f32 + 0.5, y as f32 + 0.5)
}

fn covered(color: Color, d: f32) -> Color {
    Color {
        a: color.a * sdf::coverage(d, 1.),
        ..color
    }
}

fn capsule_pixels(a: Vec2, b: Vec2, width: f32, w: u32, h: u32, mut pixel: impl FnMut(u32, u32)) {
    let delta = b.as_dvec2() - a.as_dvec2();
    let vertical = delta.y.abs() > delta.x.abs();
    let axes = |p: Vec2| if vertical { Vec2::new(p.y, p.x) } else { p };
    let (a, b) = (axes(a), axes(b));
    let (major, minor) = if vertical { (h, w) } else { (w, h) };
    let radius = width * 0.5;
    let lo = a.min(b) - Vec2::splat(radius);
    let hi = a.max(b) + Vec2::splat(radius);
    // A capsule lies in the expanded strip of its supporting line. Clamping the
    // projected coordinate to the segment also bounds both round caps.
    let (dx, dy) = if vertical {
        (delta.y, delta.x)
    } else {
        (delta.x, delta.y)
    };
    let slope = if dx == 0. { 0. } else { dy / dx };
    let pad = (f64::from(radius) + 0.5) * slope.hypot(1.)
        + f64::from(a.abs().max(b.abs()).max_element()) * 8. * f64::from(f32::EPSILON);
    for i in lo.x.floor() as u32..major.min(hi.x.ceil() as u32) {
        let x = (f64::from(i) + 0.5).clamp(f64::from(a.x.min(b.x)), f64::from(a.x.max(b.x)));
        let y = f64::from(a.y) + (x - f64::from(a.x)) * slope;
        let start = (lo.y.floor() as u32).max((y - pad).floor() as u32);
        let end = minor.min(hi.y.ceil() as u32).min((y + pad).ceil() as u32);
        for j in start..end {
            if vertical { pixel(j, i) } else { pixel(i, j) }
        }
    }
}
#[test]
fn scanlines_match_capsule_and_scale_with_length() {
    for (a, b) in [
        (Vec2::splat(5.3), Vec2::splat(5.3)),
        (Vec2::new(-8., 12.), Vec2::new(33., 3.)),
        (Vec2::new(4.2, 31.), Vec2::new(14., -8.)),
        (Vec2::ZERO, Vec2::splat(32.)),
    ] {
        for width in [0.25, 1., 4.4, 12.] {
            let mut actual = Canvas2d::new(32, 32).unwrap();
            let mut expected = Canvas2d::new(32, 32).unwrap();
            actual.draw_line_aa(a, b, width, Color::WHITE);
            let r = Vec2::splat(width * 0.5);
            let min = (a.min(b) - r).floor().as_uvec2();
            let max = (a.max(b) + r).ceil().as_uvec2();
            expected.draw(min, max, Color::WHITE, |p| sdf::sd_capsule(p, a, b, r.x));
            assert_eq!(actual.pixels, expected.pixels);
        }
    }
    let mut visits = 0;
    capsule_pixels(Vec2::ZERO, Vec2::splat(4096.), 1., 4096, 4096, |_, _| {
        visits += 1
    });
    assert!(visits > 4096 && visits <= 4096 * 5);
}

#[test]
fn extreme_lines_and_gradients_share_pixel_center_projection() {
    let center = Vec2::splat(0.5);
    for axis in [Vec2::X, Vec2::Y] {
        for size in [1e20, f32::MAX] {
            let (a, b) = (center - axis * size, center + axis * size);
            let mut canvas = Canvas2d::new(1, 1).unwrap();
            canvas.fill_gradient_linear(a, b, Color::BLACK, Color::WHITE);
            assert_eq!(canvas.pixels(), [Color::rgb(0.5, 0.5, 0.5)]);
            canvas.fill_color(Color::TRANSPARENT);
            canvas.draw_line_aa(a, b, 1., Color::WHITE);
            assert_eq!(canvas.pixels(), [Color::WHITE]);
        }
    }
    let mut canvas = Canvas2d::new(1, 1).unwrap();
    canvas.fill_gradient_linear(Vec2::ZERO, Vec2::ZERO, Color::RED, Color::BLUE);
    assert_eq!(canvas.pixels(), [Color::RED]);
    canvas.fill_gradient_linear(Vec2::ZERO, Vec2::X * 1e-20, Color::RED, Color::BLUE);
    assert_eq!(canvas.pixels(), [Color::BLUE]);
}

#[test]
fn invalid_primitives_leave_every_pixel_untouched() {
    let mut canvas = Canvas2d::new(4, 4).unwrap();
    let p = Vec2::splat(1.5);
    for size in [-0.1, 0., f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
        canvas.draw_line_aa(p, p + Vec2::X, size, Color::WHITE);
        canvas.draw_disc(p, size, Color::WHITE);
        canvas.draw_rect(p, p + Vec2::new(size, 1.), Color::WHITE);
        canvas.draw_rect(p, p + Vec2::new(1., size), Color::WHITE);
        canvas.fill_gradient_radial(p, size, Color::RED, Color::BLUE);
    }
    canvas.draw_line_aa(Vec2::NAN, p, 2., Color::WHITE);
    canvas.draw_disc(Vec2::NAN, 2., Color::WHITE);
    assert!(canvas.pixels().iter().all(|&c| c == Color::TRANSPARENT));
}

#[test]
fn distant_edges_and_radial_origins_preserve_coverage() {
    for left in [-1e8, -3e38] {
        let mut canvas = Canvas2d::new(12, 1).unwrap();
        canvas.draw_rect(Vec2::new(left, 0.), Vec2::new(10., 1.), Color::WHITE);
        assert_eq!(&canvas.pixels()[..10], &[Color::WHITE; 10]);
        assert_eq!(&canvas.pixels()[10..], &[Color::TRANSPARENT; 2]);
    }
    let mut canvas = Canvas2d::new(1, 1).unwrap();
    canvas.fill_gradient_radial(Vec2::new(1.85e19, 0.), 3.7e19, Color::BLACK, Color::WHITE);
    assert_eq!(canvas.pixels(), [Color::rgb(0.5, 0.5, 0.5)]);
}
