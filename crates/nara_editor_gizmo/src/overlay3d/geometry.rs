use std::{f32::consts::TAU, ops::Range};

use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3, Vec4};
use nara_render_core::{ViewMapping3d, ViewportRect};

use crate::OverlayStroke;

use super::{DepthMode3d, OverlayGrid3d, OverlayPrimitive3d};

const CUBE_FACES: [[usize; 4]; 6] = [
    [0, 2, 3, 1],
    [4, 5, 7, 6],
    [0, 4, 6, 2],
    [1, 3, 7, 5],
    [0, 1, 5, 4],
    [2, 6, 7, 3],
];
const QUAD_INDICES: [usize; 6] = [0, 1, 2, 0, 2, 3];
const MIN_GRID_SPACING: f32 = 1.0e-5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrientationTriadLayout {
    pub center: Vec2,
    pub endpoints: [Vec2; 3],
    pub radius: f32,
    pub hit_radius: f32,
}

impl OrientationTriadLayout {
    pub fn hit_test(self, point: Vec2) -> Option<usize> {
        if !self.hit_radius.is_finite() || self.hit_radius < 0.0 {
            return None;
        }
        let radius_squared = f64::from(self.hit_radius).powi(2);
        self.endpoints
            .into_iter()
            .enumerate()
            .map(|(axis, endpoint)| (axis, endpoint.as_dvec2().distance_squared(point.as_dvec2())))
            .filter(|&(_, distance)| distance <= radius_squared)
            .min_by(|(_, left), (_, right)| left.total_cmp(right))
            .map(|(axis, _)| axis)
    }
}

pub fn orientation_triad_layout(
    viewport_size_px: Vec2,
    scale: f32,
    right: Vec3,
    up: Vec3,
) -> Option<OrientationTriadLayout> {
    if !viewport_size_px.is_finite()
        || viewport_size_px.min_element() < 100.0 * scale
        || !scale.is_finite()
        || scale <= 0.0
    {
        return None;
    }
    let center = Vec2::new(viewport_size_px.x - 46.0 * scale, 46.0 * scale);
    let radius = 30.0 * scale;
    let endpoints = std::array::from_fn(|axis| center + Vec2::new(right[axis], -up[axis]) * radius);
    endpoints
        .into_iter()
        .all(Vec2::is_finite)
        .then_some(OrientationTriadLayout {
            center,
            endpoints,
            radius,
            hit_radius: 10.0 * scale,
        })
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Vertex {
    clip: [f32; 4],
    color: [f32; 4],
    edge: [f32; 2],
    dim_alpha: f32,
}

impl Vertex {
    pub(super) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x2, 3 => Float32],
    };
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct GridVertex {
    clip: [f32; 4],
    plane: [f32; 4],
    plane_dx: [f32; 4],
    plane_dy: [f32; 4],
    anchor: [f32; 4],
    spacing_fade: [f32; 4],
    widths: [f32; 4],
    minor: [f32; 4],
    major: [f32; 4],
    x_axis: [f32; 4],
    z_axis: [f32; 4],
}

impl GridVertex {
    pub(super) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4,
            5 => Float32x4, 6 => Float32x4, 7 => Float32x4, 8 => Float32x4, 9 => Float32x4,
            10 => Float32x4
        ],
    };
}

fn premultiplied(color: Color) -> Option<[f32; 4]> {
    let Color { r, g, b, a } = color;
    if a <= 0.0 || ![r, g, b, a].into_iter().all(f32::is_finite) {
        return None;
    }
    let alpha = a.min(1.0);
    let channel = |linear: f32| linear.clamp(0.0, 1.0) * alpha;
    Some([channel(r), channel(g), channel(b), alpha])
}

fn stroke(stroke: OverlayStroke) -> Option<([f32; 4], f32)> {
    let width = stroke.width_px;
    if !width.is_finite() || width <= 0.0 {
        return None;
    }
    Some((premultiplied(stroke.color)?, width))
}

pub(super) fn grid_vertices(
    mapping: ViewMapping3d,
    viewport: ViewportRect,
    grid: OverlayGrid3d,
) -> Option<[GridVertex; 6]> {
    let OverlayGrid3d {
        minor_spacing,
        major_spacing,
        fade_start,
        fade_end,
        minor,
        major,
        x_axis,
        z_axis,
    } = grid;
    if ![minor_spacing, major_spacing, fade_start, fade_end]
        .into_iter()
        .all(f32::is_finite)
        || minor_spacing < MIN_GRID_SPACING
        || major_spacing < MIN_GRID_SPACING
        || fade_start < 0.0
        || fade_end <= fade_start
    {
        return None;
    }
    let [
        (minor, minor_width),
        (major, major_width),
        (x_axis, x_width),
        (z_axis, z_width),
    ] = [minor, major, x_axis, z_axis].map(|style| stroke(style).unwrap_or_default());
    if minor_width == 0.0 && major_width == 0.0 && x_width == 0.0 && z_width == 0.0 {
        return None;
    }
    let (center, height, orthographic_sine) = grid_anchor(mapping)?;
    let bounds = center.abs() + Vec2::splat(fade_end);
    if !(bounds / minor_spacing.min(major_spacing)).is_finite() {
        return None;
    }
    let [plane, plane_dx, plane_dy] = grid_plane(mapping, viewport, center)?;
    let corners = [
        Vec2::NEG_ONE,
        Vec2::new(1.0, -1.0),
        Vec2::ONE,
        Vec2::new(-1.0, 1.0),
    ]
    .map(|corner| center + corner * fade_end);
    let matrix = mapping.world_to_clip_matrix();
    let clip = corners.map(|ground| matrix * Vec4::new(ground.x, 0.0, ground.y, 1.0));
    if !clip.into_iter().all(Vec4::is_finite) {
        return None;
    }
    Some(QUAD_INDICES.map(|index| GridVertex {
        clip: clip[index].to_array(),
        plane: plane.to_array(),
        plane_dx: plane_dx.to_array(),
        plane_dy: plane_dy.to_array(),
        anchor: [center.x, center.y, height, orthographic_sine],
        spacing_fade: [minor_spacing, major_spacing, fade_start, fade_end],
        widths: [minor_width, major_width, x_width, z_width],
        minor,
        major,
        x_axis,
        z_axis,
    }))
}

fn grid_anchor(mapping: ViewMapping3d) -> Option<(Vec2, f32, f32)> {
    // The projective camera center maps to clip W = 0. An orthographic center is at infinity.
    let camera = mapping.clip_to_world_matrix().z_axis;
    if camera.w.abs() > 1.0e-6 {
        let position = camera.truncate() / camera.w;
        if position.is_finite() {
            return Some((Vec2::new(position.x, position.z), position.y.abs(), -1.0));
        }
    }

    let ray = mapping.ray(Vec2::ZERO)?;
    let origin = ray.origin();
    let direction = ray.direction();
    let mut anchor = origin;
    if direction.y < 0.0 {
        let distance = -f64::from(origin.y) / f64::from(direction.y);
        let hit = (origin.as_dvec3() + direction.as_dvec3() * distance).as_vec3();
        if distance >= 0.0 && hit.is_finite() {
            anchor = hit;
        }
    }
    Some((Vec2::new(anchor.x, anchor.z), 0.0, direction.y.abs()))
}

fn grid_plane(mapping: ViewMapping3d, viewport: ViewportRect, center: Vec2) -> Option<[Vec4; 3]> {
    let inverse = mapping.clip_to_world_matrix().as_dmat4();
    let depth = inverse.z_axis;
    // For world = column + clip_z * depth, eliminate clip_z by setting world Y to zero.
    // The resulting (X, Z, W) is affine in screen pixels before dividing by W.
    let [origin, x_axis, y_axis] = [inverse.w_axis, inverse.x_axis, inverse.y_axis].map(|column| {
        let ground = column * depth.y - depth * column.y;
        [
            ground.x - f64::from(center.x) * ground.w,
            ground.z - f64::from(center.y) * ground.w,
            ground.w,
        ]
    });
    let scale = origin[2].abs().max(x_axis[2].abs()).max(y_axis[2].abs());
    if scale == 0.0 {
        return None;
    }
    let width = f64::from(viewport.physical_width);
    let height = f64::from(viewport.physical_height);
    let column = |coefficients: [f64; 3], per_pixel: f64, midpoint: f64| {
        let [x, z, w] = coefficients.map(|component| (component * per_pixel / scale) as f32);
        Vec4::new(x, z, w, midpoint as f32)
    };
    let plane = [
        column(origin, 1.0, 0.0),
        column(
            x_axis,
            2.0 / width,
            f64::from(viewport.physical_x) + width * 0.5,
        ),
        column(
            y_axis,
            -2.0 / height,
            f64::from(viewport.physical_y) + height * 0.5,
        ),
    ];
    plane.into_iter().all(Vec4::is_finite).then_some(plane)
}

pub(super) fn collect<'a>(
    primitives: impl Iterator<Item = &'a OverlayPrimitive3d> + Clone,
    world_to_clip: Mat4,
    viewport: ViewportRect,
    vertices: &mut Vec<Vertex>,
) -> [Range<usize>; 3] {
    vertices.clear();
    let mut geometry = Geometry {
        world_to_clip,
        half_size_px: Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        ) * 0.5,
        vertices,
    };
    [0, 1, 2].map(|batch| {
        let start = geometry.vertices.len();
        for &primitive in primitives.clone() {
            let (group, dim_alpha) = match primitive.depth() {
                DepthMode3d::DepthTested => (0, 0.0),
                DepthMode3d::DepthDimmed {
                    occluded_alpha_scale,
                } => {
                    let alpha = if occluded_alpha_scale.is_finite() {
                        occluded_alpha_scale.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    (if alpha > 0.0 { 1 } else { 0 }, alpha)
                }
                DepthMode3d::AlwaysOnTop => (2, 0.0),
            };
            if group == batch {
                geometry.primitive(primitive, dim_alpha);
            }
        }
        start..geometry.vertices.len()
    })
}

struct Geometry<'a> {
    world_to_clip: Mat4,
    half_size_px: Vec2,
    vertices: &'a mut Vec<Vertex>,
}

impl Geometry<'_> {
    fn primitive(&mut self, primitive: OverlayPrimitive3d, dim_alpha: f32) {
        use OverlayPrimitive3d::*;
        match primitive {
            Orientation {
                right,
                up,
                forward,
                scale,
            } => self.orientation(right, up, forward, scale),
            Line {
                from, to, stroke, ..
            } => self.line([from, to], stroke, dim_alpha),
            Triangle { corners, color, .. } => self.fill(corners, color, dim_alpha),
            Quad { corners, color, .. } => {
                self.fill(QUAD_INDICES.map(|i| corners[i]), color, dim_alpha)
            }
            Arrow {
                origin,
                direction,
                length,
                head_length,
                head_radius,
                shaft_width_px,
                color,
                ..
            } => {
                self.arrow(
                    origin,
                    direction,
                    [length, head_length, head_radius],
                    OverlayStroke::new(color, shaft_width_px),
                    dim_alpha,
                );
            }
            Ring {
                center,
                normal,
                radius,
                stroke,
                ..
            } => {
                if let Some(points) = circle::<64>(center, normal, radius) {
                    for (i, point) in points.into_iter().enumerate() {
                        self.line([point, points[(i + 1) % points.len()]], stroke, dim_alpha);
                    }
                }
            }
            BoxWire {
                min,
                max,
                transform,
                stroke,
                ..
            } => {
                self.box_wire(min, max, transform, stroke, dim_alpha);
            }
            Cube {
                center,
                half_extent,
                rotation,
                color,
                ..
            } => {
                self.cube(center, half_extent, rotation, color, dim_alpha);
            }
        }
    }

    fn orientation(&mut self, right: Vec3, up: Vec3, forward: Vec3, scale: f32) {
        let Some(layout) = orientation_triad_layout(self.half_size_px * 2.0, scale, right, up)
        else {
            return;
        };
        let size = self.half_size_px;
        let clip = |point: Vec2| {
            (point / size * Vec2::new(1., -1.) + Vec2::new(-1., 1.))
                .extend(0.5)
                .extend(1.)
        };
        let ink = Color::from_hex(0x14171B);
        let center = layout.center;
        self.disc(clip(center), 41.0 * scale, Color::from_hex_rgba(0x14171BDD));

        // Project all twelve edges in the same screen basis as the clickable axes.
        let extent = Vec3::splat(9.0 * scale);
        let corners = box_corners(-extent, extent).map(|corner| {
            let screen = center + Vec2::new(right.dot(corner), -up.dot(corner));
            (clip(screen), forward.dot(corner))
        });
        for (i, (from, depth)) in corners.into_iter().enumerate() {
            for bit in [1, 2, 4] {
                if i & bit == 0 {
                    let (to, other_depth) = corners[i | bit];
                    let edge = if depth + other_depth > 0.0 {
                        Color::from_hex_rgba(0x7D879666)
                    } else {
                        Color::from_hex_rgba(0xA4ADB9DD)
                    };
                    self.line_clip([from, to], OverlayStroke::new(edge, scale), 0.0);
                }
            }
        }

        let colors = [0xE89797, 0xA2D09C, 0x96BAED].map(Color::from_hex);
        let mut axes = [0, 1, 2];
        axes.sort_unstable_by(|&a, &b| forward[b].total_cmp(&forward[a]).then(a.cmp(&b)));
        for axis in axes {
            self.line_clip(
                [clip(center), clip(layout.endpoints[axis])],
                OverlayStroke::new(colors[axis], 2.75 * scale),
                0.0,
            );
        }
        // Paint caps after every stem so a foreshortened axis stays legible.
        for axis in axes {
            let end = layout.endpoints[axis];
            self.disc(clip(end), layout.hit_radius, ink);
            self.disc(clip(end), layout.hit_radius - scale, colors[axis]);
            let glyph: &[[[f32; 2]; 2]] = match axis {
                0 => &[[[-3., -4.], [3., 4.]], [[-3., 4.], [3., -4.]]],
                1 => &[
                    [[-3., -4.], [0., 0.]],
                    [[3., -4.], [0., 0.]],
                    [[0., 0.], [0., 4.]],
                ],
                _ => &[
                    [[-3.5, -3.5], [3.5, -3.5]],
                    [[3., -3.5], [-3., 3.5]],
                    [[-3.5, 3.5], [3.5, 3.5]],
                ],
            };
            for segment in glyph {
                self.line_clip(
                    segment.map(|point| clip(end + Vec2::from_array(point) * scale)),
                    OverlayStroke::new(ink, 1.65 * scale),
                    0.0,
                );
            }
        }
    }

    fn disc(&mut self, center: Vec4, radius: f32, color: Color) {
        let Some(color) = premultiplied(color) else {
            return;
        };
        // Interpolate radial distance for the same one-pixel AA fringe as line_clip.
        let vertex = |point: Vec4, distance| Vertex {
            edge: [distance, 2.0 * radius],
            ..filled_vertex(point, color, 0.0)
        };
        let origin = vertex(center, 0.0);
        let outer = radius + 0.5;
        let rim = |index: usize| {
            let direction = Vec2::from_angle(TAU * index as f32 / 48.0);
            let offset = direction * outer / self.half_size_px;
            vertex(center + offset.extend(0.0).extend(0.0), outer)
        };
        let first = rim(0);
        let mut previous = first;
        for index in 1..48 {
            let next = rim(index);
            self.vertices.extend([origin, previous, next]);
            previous = next;
        }
        self.vertices.extend([origin, previous, first]);
    }

    fn project(&self, point: Vec3) -> Vec4 {
        self.world_to_clip * point.extend(1.0)
    }

    fn line(&mut self, points: [Vec3; 2], style: OverlayStroke, dim_alpha: f32) {
        self.line_clip(points.map(|point| self.project(point)), style, dim_alpha);
    }

    fn line_clip(&mut self, clip: [Vec4; 2], style: OverlayStroke, dim_alpha: f32) {
        let Some((color, width)) = stroke(style) else {
            return;
        };
        let radius = width * 0.5 + 0.5;
        let bounds = Vec2::ONE + Vec2::splat(radius) / self.half_size_px;
        let Some([start, end]) = clip_line(clip, bounds) else {
            return;
        };
        let Some(direction) = ((end - start).truncate() * self.half_size_px).try_normalize() else {
            return;
        };
        let lateral = direction.perp() * radius / self.half_size_px;
        let vertex = |point: Vec3, side: f32| Vertex {
            clip: (point + (lateral * side).extend(0.0))
                .extend(1.0)
                .to_array(),
            color,
            edge: [radius * side, width],
            dim_alpha,
        };
        let quad = [
            vertex(start, -1.0),
            vertex(end, -1.0),
            vertex(end, 1.0),
            vertex(start, 1.0),
        ];
        self.vertices.extend(QUAD_INDICES.map(|i| quad[i]));
    }

    fn fill<const N: usize>(&mut self, points: [Vec3; N], color: Color, dim_alpha: f32) {
        let Some(color) = premultiplied(color) else {
            return;
        };
        let clip = points.map(|point| self.project(point));
        if clip.into_iter().all(Vec4::is_finite) {
            self.vertices
                .extend(clip.map(|point| filled_vertex(point, color, dim_alpha)));
        }
    }

    fn front_triangle(&mut self, clip: [Vec4; 3], color: [f32; 4], dim_alpha: f32) {
        // Test winding in homogeneous XYW, including triangles crossing the near plane.
        let [a, b, c] = clip.map(|p| Vec3::new(p.x, p.y, p.w).as_dvec3());
        if clip.into_iter().all(Vec4::is_finite) && a.dot(b.cross(c)) > 0.0 {
            self.vertices
                .extend(clip.map(|point| filled_vertex(point, color, dim_alpha)));
        }
    }

    fn arrow(
        &mut self,
        origin: Vec3,
        direction: Vec3,
        size: [f32; 3],
        shaft: OverlayStroke,
        dim_alpha: f32,
    ) {
        let [length, head_length, head_radius] = size;
        if !size.into_iter().all(|size| size.is_finite() && size > 0.0) {
            return;
        }
        let Some(direction) = direction.try_normalize() else {
            return;
        };
        let tip = origin + direction * length;
        let base = origin + direction * (length - head_length.min(length));
        let Some(rim) = circle::<12>(base, direction, head_radius) else {
            return;
        };
        let Some(fill) = premultiplied(shaft.color) else {
            return;
        };
        self.line([origin, base], shaft, dim_alpha);
        let rim = rim.map(|point| self.project(point));
        let tip = self.project(tip);
        let base = self.project(base);
        for (i, a) in rim.into_iter().enumerate() {
            let b = rim[(i + 1) % rim.len()];
            self.front_triangle([a, b, tip], fill, dim_alpha);
            self.front_triangle([b, a, base], fill, dim_alpha);
        }
    }

    fn cube(&mut self, center: Vec3, half: f32, rotation: Quat, color: Color, dim_alpha: f32) {
        if !half.is_finite() || half <= 0.0 {
            return;
        }
        let length = rotation.length();
        if !length.is_finite() || length <= f32::MIN_POSITIVE {
            return;
        }
        let rotation = rotation / length;
        let Some(color) = premultiplied(color) else {
            return;
        };
        let half = Vec3::splat(half);
        let clip = box_corners(-half, half).map(|corner| self.project(center + rotation * corner));
        for [a, b, c, d] in CUBE_FACES {
            self.front_triangle([clip[a], clip[b], clip[c]], color, dim_alpha);
            self.front_triangle([clip[a], clip[c], clip[d]], color, dim_alpha);
        }
    }

    fn box_wire(
        &mut self,
        min: Vec3,
        max: Vec3,
        transform: Mat4,
        stroke: OverlayStroke,
        dim_alpha: f32,
    ) {
        let to_clip = self.world_to_clip * transform;
        let corners = box_corners(min, max).map(|corner| to_clip * corner.extend(1.0));
        for (i, corner) in corners.into_iter().enumerate() {
            for axis in [1, 2, 4] {
                if i & axis == 0 {
                    self.line_clip([corner, corners[i | axis]], stroke, dim_alpha);
                }
            }
        }
    }
}

fn filled_vertex(clip: Vec4, color: [f32; 4], dim_alpha: f32) -> Vertex {
    Vertex {
        clip: clip.to_array(),
        color,
        edge: [0.0, 1.0],
        dim_alpha,
    }
}

fn box_corners(min: Vec3, max: Vec3) -> [Vec3; 8] {
    std::array::from_fn(|i| {
        let axis = |coordinate: usize| {
            if i & (1usize << coordinate) == 0 {
                min[coordinate]
            } else {
                max[coordinate]
            }
        };
        Vec3::new(axis(0), axis(1), axis(2))
    })
}

fn circle<const N: usize>(center: Vec3, normal: Vec3, radius: f32) -> Option<[Vec3; N]> {
    if !center.is_finite() || !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let normal = normal.try_normalize()?;
    let (right, up) = normal.any_orthonormal_pair();
    Some(std::array::from_fn(|i| {
        let (sin, cos) = (i as f32 * TAU / N as f32).sin_cos();
        center + (right * cos + up * sin) * radius
    }))
}

/// Clip the centerline in homogeneous coordinates before widening it in screen pixels.
fn clip_line(points: [Vec4; 2], bounds: Vec2) -> Option<[Vec3; 2]> {
    if !bounds.is_finite() || !points.into_iter().all(Vec4::is_finite) {
        return None;
    }
    let [mut from, mut to] = points.map(|point| point.as_dvec4());
    let [x, y] = bounds.to_array().map(f64::from);
    for (axis, edge, inward) in [
        (0, -x, 1.0),
        (0, x, -1.0),
        (1, -y, 1.0),
        (1, y, -1.0),
        (2, 0.0, 1.0),
        (2, 1.0, -1.0),
    ] {
        let start = (from[axis] - edge * from.w) * inward;
        let end = (to[axis] - edge * to.w) * inward;
        if start >= 0.0 && end >= 0.0 {
            continue;
        }
        if start <= 0.0 && end <= 0.0 {
            return None;
        }
        let numerator = (from * to[axis] - to * from[axis]) - edge * (from * to.w - to * from.w);
        let mut intersection = numerator / ((end - start) * inward);
        intersection[axis] = edge * intersection.w;
        if start < 0.0 {
            from = intersection;
        } else {
            to = intersection;
        }
    }
    if from.w <= 0.0 || to.w <= 0.0 {
        return None;
    }
    let ndc = [from, to].map(|p| (p.truncate() / p.w).as_vec3());
    ndc.into_iter().all(Vec3::is_finite).then_some(ndc)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use nara_core::camera::rh::{proj::directx, view::look_at_mat4};

    use super::*;

    #[test]
    fn orientation_hit_testing_does_not_confuse_overflow_with_a_hit() {
        let layout = orientation_triad_layout(Vec2::splat(1e25), 1e22, Vec3::X, Vec3::Y).unwrap();
        assert_eq!(layout.hit_test(Vec2::ZERO), None);
        assert_eq!(layout.hit_test(layout.endpoints[1]), Some(1));
        assert_eq!(layout.hit_test(Vec2::splat(f32::NAN)), None);
    }

    #[test]
    fn orientation_layout_drives_axis_endpoint_hit_regions() {
        let layout =
            orientation_triad_layout(Vec2::new(800.0, 520.0), 1.0, Vec3::X, Vec3::Y).unwrap();
        assert_eq!(layout.center, Vec2::new(754.0, 46.0));
        assert_eq!(layout.endpoints[0], Vec2::new(784.0, 46.0));
        assert_eq!(layout.endpoints[1], Vec2::new(754.0, 16.0));
        for scale in [1., 1.5, 2.] {
            let scaled =
                orientation_triad_layout(Vec2::new(800., 520.) * scale, scale, Vec3::X, Vec3::Y)
                    .unwrap();
            for axis in 0..3 {
                assert_eq!(scaled.endpoints[axis], layout.endpoints[axis] * scale);
                assert_eq!(scaled.hit_test(scaled.endpoints[axis]), Some(axis));
            }
            assert_eq!(scaled.hit_test(Vec2::ZERO), None);
        }
        for size in [Vec2::splat(50.), Vec2::splat(f32::NAN)] {
            assert!(orientation_triad_layout(size, 1., Vec3::X, Vec3::Y).is_none());
        }
    }

    #[test]
    fn line_crossing_camera_keeps_the_near_plane_intersection() {
        let projection = directx::perspective_infinite_reverse(FRAC_PI_2, 1.0, 0.1);
        let points = [Vec3::new(-0.1, 0.0, 1.0), Vec3::new(0.1, 0.0, -1.0)];
        let clip = points.map(|point| projection * point.extend(1.0));
        let [near, far] = clip_line(clip, Vec2::ONE).unwrap();
        assert!(near.abs_diff_eq(Vec3::new(0.1, 0.0, 1.0), 1.0e-6));
        assert!(far.abs_diff_eq(Vec3::new(0.1, 0.0, 0.1), 1.0e-6));
        assert!(clip_line([clip[0]; 2], Vec2::ONE).is_none());
    }

    #[test]
    fn orthographic_grid_uses_the_ground_hit_even_with_a_distant_far_plane() {
        let eye = Vec3::new(12.0, 28.0, 44.0);
        let focus = Vec3::new(3.0, 0.0, 6.0);
        let projection = directx::orthographic(-4.0, 4.0, -3.0, 3.0, 65_536.0, 0.1);
        let mapping = ViewMapping3d::new(projection * look_at_mat4(eye, focus, Vec3::Y)).unwrap();
        let (center, height, sine) = grid_anchor(mapping).unwrap();
        assert!(
            center.abs_diff_eq(Vec2::new(focus.x, focus.z), 0.02),
            "{center:?}"
        );
        assert_eq!(height, 0.0);
        assert!((sine - (focus - eye).normalize().y.abs()).abs() < 1.0e-6);
    }

    #[test]
    fn orthographic_grid_uses_the_near_plane_when_the_ground_is_behind_or_parallel() {
        let eye = Vec3::new(1.0, 3.0, 9.0);
        let projection = directx::orthographic(-4.0, 4.0, -3.0, 3.0, 64.0, 0.1);
        for direction in [Vec3::NEG_Z, Vec3::new(0.0, 1.0, -1.0)] {
            let mapping =
                ViewMapping3d::new(projection * look_at_mat4(eye, eye + direction, Vec3::Y))
                    .unwrap();
            let near = mapping.ray(Vec2::ZERO).unwrap().origin();
            let (center, ..) = grid_anchor(mapping).unwrap();
            assert_eq!(center, Vec2::new(near.x, near.z));
        }
    }

    #[test]
    fn grid_rejects_tiny_minor_or_major_spacing() {
        let projection = directx::orthographic(-4.0, 4.0, -3.0, 3.0, 10.0, 0.1);
        let view = look_at_mat4(Vec3::new(0.0, 4.0, 4.0), Vec3::ZERO, Vec3::Y);
        let mapping = ViewMapping3d::new(projection * view).unwrap();
        let viewport = ViewportRect::new(8, 8, 128, 96).unwrap();
        for tiny in [f32::from_bits(1), f32::MIN_POSITIVE, MIN_GRID_SPACING * 0.5] {
            let minor = OverlayGrid3d {
                minor_spacing: tiny,
                ..Default::default()
            };
            let major = OverlayGrid3d {
                major_spacing: tiny,
                ..Default::default()
            };
            assert!(grid_vertices(mapping, viewport, minor).is_none());
            assert!(grid_vertices(mapping, viewport, major).is_none());
        }
        let grid = OverlayGrid3d {
            minor_spacing: MIN_GRID_SPACING,
            ..Default::default()
        };
        assert!(grid_vertices(mapping, viewport, grid).is_some());
    }

    #[test]
    fn box_wire_keeps_projective_frustum_edges_with_corners_at_infinity() {
        let projection = directx::perspective_infinite_reverse(FRAC_PI_2, 1.0, 0.1);
        let transform = projection.inverse();
        assert_eq!((transform * Vec4::new(0.25, 0.25, 0.0, 1.0)).w, 0.0);
        let primitive = OverlayPrimitive3d::BoxWire {
            min: Vec3::new(-0.25, -0.25, 0.0),
            max: Vec3::new(0.25, 0.25, 1.0),
            transform,
            stroke: OverlayStroke::new(Color::WHITE, 1.0),
            depth: DepthMode3d::DepthTested,
        };
        let view = projection * Mat4::from_translation(Vec3::new(0.02, 0.01, 0.0));
        let viewport = ViewportRect::new(0, 0, 128, 96).unwrap();
        let mut vertices = Vec::new();
        let [tested, _, _] = collect([primitive].iter(), view, viewport, &mut vertices);
        assert_eq!(tested.len(), 12 * 6);
        assert!(vertices.iter().any(|vertex| vertex.clip[2].abs() < 1.0e-6));
        assert!(
            vertices
                .iter()
                .any(|vertex| (vertex.clip[2] - 1.0).abs() < 1.0e-6)
        );
    }

    #[test]
    fn spatial_diff_segment_tessellates_in_the_dimmed_batch_at_its_original_depth() {
        use super::super::{OverlayState3d, RenderViewId};

        let state = OverlayState3d::default();
        let view = RenderViewId::try_acquire().unwrap();
        let from = Vec3::new(-0.5, 0.0, 0.75);
        let to = Vec3::new(0.5, 0.0, 0.25);
        let color = Color::rgba(0.5, 1.0, 0.25, 0.5);
        state.update_spatial_diffs([(view, vec![(from, to, color), (from, from, color)])]);

        let snapshot = state.snapshot();
        let viewport = ViewportRect::new(0, 0, 128, 96).unwrap();
        let mut vertices = Vec::new();
        let batches = collect(
            snapshot.spatial_diffs_for(view).iter(),
            Mat4::IDENTITY,
            viewport,
            &mut vertices,
        );
        assert_eq!(batches, [0..0, 0..6, 6..6]);
        let [first, second, third, ..] = vertices.as_slice() else {
            panic!("expected a tessellated line");
        };
        let half_width = 1.5 / 48.0;
        assert_eq!(first.clip, [from.x, -half_width, from.z, 1.0]);
        assert_eq!(second.clip, [to.x, -half_width, to.z, 1.0]);
        assert_eq!(third.clip, [to.x, half_width, to.z, 1.0]);
        assert!(vertices.iter().all(|vertex| {
            vertex.color == [0.25, 0.5, 0.125, 0.5]
                && vertex.dim_alpha == 0.25
                && vertex.edge[1] == 2.0
        }));
    }
}
