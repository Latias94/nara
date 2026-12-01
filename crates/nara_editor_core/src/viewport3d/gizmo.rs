use std::f64::consts::{FRAC_1_SQRT_2, TAU};

use nara_core::{Quat, Vec2, Vec3};

use super::{PanelPoint, ViewportCamera3D, ViewportProjection3D, intersect_view_depth};

#[cfg(test)]
mod tests;

const AXIS_PIXELS: f64 = 72.0;
const VIEW_RING_PIXELS: f64 = 84.0;
const HEAD_LENGTH_PIXELS: f64 = 15.0;
const HEAD_RADIUS_PIXELS: f64 = 5.0;
const PLANE_INNER_PIXELS: f64 = 20.0;
const PLANE_OUTER_PIXELS: f64 = 36.0;
const HANDLE_HALF_PIXELS: f64 = 6.0;
const HIT_TOLERANCE_PIXELS: f64 = 6.0;
const PLANE_HIDE_COS: f64 = 0.17;
const AXIS_HIDE_SIN: f64 = 0.08;
const RING_HIDE_COS: f64 = 0.08;
const MIN_DRAG_SINE: f64 = 0.02;
const MIN_SCALE_FACTOR: f64 = 0.01;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GizmoSpace {
    #[default]
    World,
    Local,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GizmoMode3D {
    #[default]
    Translate,
    Rotate,
    Scale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GizmoHandle3D {
    TranslateX,
    TranslateY,
    TranslateZ,
    TranslateXY,
    TranslateXZ,
    TranslateYZ,
    TranslateView,
    RotateX,
    RotateY,
    RotateZ,
    RotateView,
    ScaleX,
    ScaleY,
    ScaleZ,
    ScaleUniform,
}

impl GizmoHandle3D {
    #[must_use]
    pub const fn mode(self) -> GizmoMode3D {
        match self {
            Self::TranslateX
            | Self::TranslateY
            | Self::TranslateZ
            | Self::TranslateXY
            | Self::TranslateXZ
            | Self::TranslateYZ
            | Self::TranslateView => GizmoMode3D::Translate,
            Self::RotateX | Self::RotateY | Self::RotateZ | Self::RotateView => GizmoMode3D::Rotate,
            Self::ScaleX | Self::ScaleY | Self::ScaleZ | Self::ScaleUniform => GizmoMode3D::Scale,
        }
    }

    fn is_center(self) -> bool {
        matches!(self, Self::TranslateView | Self::ScaleUniform)
    }
}

/// A positive, finite grid spacing in world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSnap3D(f32);

impl GridSnap3D {
    #[must_use]
    pub fn new(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(step))
    }

    #[must_use]
    pub const fn step(self) -> f32 {
        self.0
    }

    /// Snaps all three world coordinates, with halfway cases rounded away from zero.
    #[must_use]
    pub fn snap_point(self, point: Vec3) -> Option<Vec3> {
        let point = point
            .as_dvec3()
            .map(|value| self.snap_distance(value))
            .as_vec3();
        point.is_finite().then_some(point)
    }

    fn snap_distance(self, distance: f64) -> f64 {
        snap_to_step(distance, f64::from(self.0))
    }
}

/// A positive, finite angular step stored in radians.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AngleSnap3D(f64);

impl AngleSnap3D {
    #[must_use]
    pub fn from_radians(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(f64::from(step)))
    }

    #[must_use]
    pub fn from_degrees(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(f64::from(step).to_radians()))
    }

    #[must_use]
    pub const fn step_radians(self) -> f64 {
        self.0
    }
}

/// A positive, finite step between multiplicative scale factors. A step of 0.1 gives 10% steps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScaleSnap3D(f32);

impl ScaleSnap3D {
    #[must_use]
    pub fn new(step: f32) -> Option<Self> {
        (step.is_finite() && step > 0.0).then_some(Self(step))
    }

    #[must_use]
    pub const fn step(self) -> f32 {
        self.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct GizmoSnap3D {
    pub grid: Option<GridSnap3D>,
    pub angle: Option<AngleSnap3D>,
    pub scale: Option<ScaleSnap3D>,
}

fn snap_to_step(value: f64, step: f64) -> f64 {
    (value / step).round() * step
}

fn scale_factor(ratio: f64, snap: Option<ScaleSnap3D>) -> Option<f32> {
    let ratio = snap.map_or(ratio, |snap| snap_to_step(ratio, f64::from(snap.step())));
    if !ratio.is_finite() {
        return None;
    }
    let factor = (1.0 + ratio).max(MIN_SCALE_FACTOR) as f32;
    factor.is_finite().then_some(factor)
}

/// World-space handle geometry sized in logical pixels at the pivot. The same shapes drive hits.
#[derive(Debug, Clone, PartialEq)]
pub struct GizmoGeometry3D {
    pub world_radius: f32,
    pub handles: Vec<GizmoHandleGeometry3D>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GizmoHandleGeometry3D {
    pub handle: GizmoHandle3D,
    pub state: GizmoHandleState3D,
    pub shape: GizmoShape3D,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GizmoHandleState3D {
    Idle,
    Hovered,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GizmoShape3D {
    Arrow {
        origin: Vec3,
        direction: Vec3,
        length: f32,
        head_length: f32,
        head_radius: f32,
    },
    Quad {
        corners: [Vec3; 4],
    },
    Ring {
        center: Vec3,
        normal: Vec3,
        radius: f32,
    },
    Cube {
        center: Vec3,
        half_extent: f32,
        rotation: Quat,
        /// Axis shaft from the pivot to the cube center. The uniform handle has no shaft.
        shaft_origin: Option<Vec3>,
    },
}

/// A world-space pivot and the orthonormal basis of the current tool.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gizmo3D {
    pivot: Vec3,
    rotation: Quat,
    space: GizmoSpace,
    mode: GizmoMode3D,
}

impl Gizmo3D {
    /// In local space `rotation` is the selected frame's orientation in world coordinates.
    /// The caller supplies the pivot in world coordinates in both modes.
    #[must_use]
    pub fn new(pivot: Vec3, rotation: Quat, space: GizmoSpace, mode: GizmoMode3D) -> Option<Self> {
        if !pivot.is_finite()
            || !rotation.is_finite()
            || rotation.as_dquat().length_squared() == 0.0
        {
            return None;
        }
        let rotation = match space {
            GizmoSpace::World => Quat::IDENTITY,
            GizmoSpace::Local => rotation.as_dquat().normalize().as_quat(),
        };
        Some(Self {
            pivot,
            rotation,
            space,
            mode,
        })
    }

    #[must_use]
    pub const fn pivot(self) -> Vec3 {
        self.pivot
    }

    #[must_use]
    pub const fn rotation(self) -> Quat {
        self.rotation
    }

    #[must_use]
    pub const fn space(self) -> GizmoSpace {
        self.space
    }

    #[must_use]
    pub const fn mode(self) -> GizmoMode3D {
        self.mode
    }

    #[must_use]
    pub fn world_radius(self, camera: &ViewportCamera3D) -> Option<f32> {
        let units = f64::from(camera.world_units_per_pixel(self.pivot)?);
        let radius = (units * AXIS_PIXELS) as f32;
        let max_offset = Vec3::splat((units * (VIEW_RING_PIXELS + HANDLE_HALF_PIXELS)) as f32);
        let min_offset = Vec3::splat((units * HEAD_RADIUS_PIXELS) as f32);
        ((self.pivot - max_offset).is_finite()
            && (self.pivot + max_offset).is_finite()
            && (self.pivot - min_offset).cmplt(self.pivot).all()
            && (self.pivot + min_offset).cmpgt(self.pivot).all())
        .then_some(radius)
    }

    #[must_use]
    pub fn geometry(
        self,
        camera: &ViewportCamera3D,
        hovered: Option<GizmoHandle3D>,
        active: Option<GizmoHandle3D>,
    ) -> Option<GizmoGeometry3D> {
        use GizmoHandle3D::*;

        let world_radius = self.world_radius(camera)?;
        let units = f64::from(camera.world_units_per_pixel(self.pivot)?);
        let length = |pixels| (units * pixels) as f32;
        let [x, y, z] = self.axes();
        let view_direction = camera.view_direction_at(self.pivot)?;
        let axis_visible =
            |axis: Vec3| axis.as_dvec3().cross(view_direction.into()).length() >= AXIS_HIDE_SIN;
        let facing = |normal: Vec3| normal.as_dvec3().dot(view_direction.into()).abs();
        let mut handles = Vec::with_capacity(match self.mode {
            GizmoMode3D::Translate => 7,
            GizmoMode3D::Rotate | GizmoMode3D::Scale => 4,
        });
        let mut add = |handle, shape| {
            let state = if active == Some(handle) {
                GizmoHandleState3D::Active
            } else if hovered == Some(handle) {
                GizmoHandleState3D::Hovered
            } else {
                GizmoHandleState3D::Idle
            };
            handles.push(GizmoHandleGeometry3D {
                handle,
                state,
                shape,
            });
        };
        let quad = |u: Vec3, v: Vec3, inner: f32, outer: f32| {
            let corners = [
                [inner, inner],
                [outer, inner],
                [outer, outer],
                [inner, outer],
            ]
            .map(|[s, t]| self.pivot + u * s + v * t);
            GizmoShape3D::Quad { corners }
        };
        match self.mode {
            GizmoMode3D::Translate => {
                for (handle, direction) in [(TranslateX, x), (TranslateY, y), (TranslateZ, z)] {
                    if !axis_visible(direction) {
                        continue;
                    }
                    add(
                        handle,
                        GizmoShape3D::Arrow {
                            origin: self.pivot,
                            direction,
                            length: world_radius,
                            head_length: length(HEAD_LENGTH_PIXELS),
                            head_radius: length(HEAD_RADIUS_PIXELS),
                        },
                    );
                }
                let inner = length(PLANE_INNER_PIXELS);
                let outer = length(PLANE_OUTER_PIXELS);
                for (handle, u, v) in [
                    (TranslateXY, x, y),
                    (TranslateXZ, x, z),
                    (TranslateYZ, y, z),
                ] {
                    if facing(u.cross(v)) >= PLANE_HIDE_COS {
                        add(handle, quad(u, v, inner, outer));
                    }
                }
                let half = length(HANDLE_HALF_PIXELS);
                add(
                    TranslateView,
                    quad(camera.right(), camera.up(), -half, half),
                );
            }
            GizmoMode3D::Rotate => {
                for (handle, normal) in [(RotateX, x), (RotateY, y), (RotateZ, z)] {
                    if facing(normal) >= RING_HIDE_COS {
                        add(
                            handle,
                            GizmoShape3D::Ring {
                                center: self.pivot,
                                normal,
                                radius: world_radius,
                            },
                        );
                    }
                }
                add(
                    RotateView,
                    GizmoShape3D::Ring {
                        center: self.pivot,
                        normal: -camera.forward(),
                        radius: length(VIEW_RING_PIXELS),
                    },
                );
            }
            GizmoMode3D::Scale => {
                for (handle, direction) in [
                    (ScaleX, x),
                    (ScaleY, y),
                    (ScaleZ, z),
                    (ScaleUniform, Vec3::ZERO),
                ] {
                    if !handle.is_center() && !axis_visible(direction) {
                        continue;
                    }
                    add(
                        handle,
                        GizmoShape3D::Cube {
                            center: self.pivot + direction * world_radius,
                            half_extent: length(HANDLE_HALF_PIXELS),
                            rotation: self.rotation,
                            shaft_origin: (!handle.is_center()).then_some(self.pivot),
                        },
                    );
                }
            }
        }
        Some(GizmoGeometry3D {
            world_radius,
            handles,
        })
    }

    /// Acquires a handle only inside the pane. Hits inside a center handle take priority. Other
    /// hits favor the smallest screen distance in half-pixel steps, then the nearer view depth.
    #[must_use]
    pub fn hit_test(self, camera: &ViewportCamera3D, cursor: PanelPoint) -> Option<GizmoHandle3D> {
        if !camera.contains(cursor) {
            return None;
        }
        let geometry = self.geometry(camera, None, None)?;
        let projection = HitProjection {
            camera,
            cursor: cursor.0.as_dvec2().to_array(),
            perspective: matches!(
                camera.projection(),
                ViewportProjection3D::Perspective { .. }
            ),
        };
        let mut best: Option<(GizmoHandle3D, ScreenHit)> = None;
        for item in geometry.handles {
            let Some(hit) = projection.shape(item.shape) else {
                continue;
            };
            if hit.distance_squared > HIT_TOLERANCE_PIXELS.powi(2)
                || DragOperation::begin(self, camera, item.handle, cursor, geometry.world_radius)
                    .is_none()
            {
                continue;
            }
            if item.handle.is_center() && hit.distance_squared == 0.0 {
                return Some(item.handle);
            }
            if best.is_none_or(|(_, old)| hit.compare_handles(old).is_lt()) {
                best = Some((item.handle, hit));
            }
        }
        best.map(|(handle, _)| handle)
    }

    #[must_use]
    pub fn begin_drag(self, camera: &ViewportCamera3D, cursor: PanelPoint) -> Option<GizmoDrag3D> {
        GizmoDrag3D::begin(self, camera, self.hit_test(camera, cursor)?, cursor)
    }

    fn axes(self) -> [Vec3; 3] {
        [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| self.rotation * axis)
    }
}

#[derive(Clone, Copy)]
struct ScreenHit {
    distance_squared: f64,
    depth: f64,
}

impl ScreenHit {
    fn compare_handles(self, other: Self) -> std::cmp::Ordering {
        let bucket = |squared: f64| (squared.sqrt() * 2.0).round();
        bucket(self.distance_squared)
            .total_cmp(&bucket(other.distance_squared))
            .then_with(|| self.depth.total_cmp(&other.depth))
            .then_with(|| self.distance_squared.total_cmp(&other.distance_squared))
    }
}

fn nearer_hit(best: &mut Option<ScreenHit>, candidate: Option<ScreenHit>) {
    if let Some(hit) = candidate
        && best.is_none_or(|old| {
            hit.distance_squared
                .total_cmp(&old.distance_squared)
                .then_with(|| hit.depth.total_cmp(&old.depth))
                .is_lt()
        })
    {
        *best = Some(hit);
    }
}

type ViewPoint = [f64; 3];
type ScreenPoint = ([f64; 2], f64);

struct HitProjection<'a> {
    camera: &'a ViewportCamera3D,
    cursor: [f64; 2],
    perspective: bool,
}

impl HitProjection<'_> {
    fn shape(&self, shape: GizmoShape3D) -> Option<ScreenHit> {
        let mut best = None;
        match shape {
            GizmoShape3D::Arrow {
                origin,
                direction,
                length,
                head_length,
                head_radius,
            } => {
                let base = origin + direction * (length - head_length);
                let tip = self.point(origin + direction * length);
                best = self.segment([self.point(origin), self.point(base)]);
                self.circle(base, direction, head_radius, 12, |a, b| {
                    nearer_hit(&mut best, self.triangle([tip, a, b]));
                });
            }
            GizmoShape3D::Quad { corners } => {
                let [a, b, c, d] = corners.map(|point| self.point(point));
                best = self.triangle([a, b, c]);
                nearer_hit(&mut best, self.triangle([a, c, d]));
            }
            GizmoShape3D::Ring {
                center,
                normal,
                radius,
            } => {
                self.circle(center, normal, radius, 64, |a, b| {
                    nearer_hit(&mut best, self.segment([a, b]));
                });
            }
            GizmoShape3D::Cube {
                center,
                half_extent,
                rotation,
                shaft_origin,
            } => {
                if let Some(origin) = shaft_origin {
                    best = self.segment([self.point(origin), self.point(center)]);
                }
                let corners: [_; 8] = std::array::from_fn(|index| {
                    let sign = |bit| if index & bit == 0 { -1.0 } else { 1.0 };
                    let offset = Vec3::new(sign(1), sign(2), sign(4)) * half_extent;
                    self.point(center + rotation * offset)
                });
                for [a, b, c, d] in [
                    [0, 1, 3, 2],
                    [4, 5, 7, 6],
                    [0, 1, 5, 4],
                    [2, 3, 7, 6],
                    [0, 2, 6, 4],
                    [1, 3, 7, 5],
                ] {
                    nearer_hit(
                        &mut best,
                        self.triangle([corners[a], corners[b], corners[c]]),
                    );
                    nearer_hit(
                        &mut best,
                        self.triangle([corners[a], corners[c], corners[d]]),
                    );
                }
            }
        }
        best
    }

    fn point(&self, world: Vec3) -> ViewPoint {
        self.camera.world_to_view_f64(world.as_dvec3().to_array())
    }

    fn project(&self, view: ViewPoint) -> Option<ScreenPoint> {
        Some((self.camera.project_view_f64(view)?, view[2]))
    }

    fn circle(
        &self,
        center: Vec3,
        normal: Vec3,
        radius: f32,
        segments: u32,
        mut visit: impl FnMut(ViewPoint, ViewPoint),
    ) {
        let (u, v) = normal.as_dvec3().normalize().any_orthonormal_pair();
        let point = |index| {
            let (sin, cos) = (f64::from(index) * TAU / f64::from(segments)).sin_cos();
            let world = center.as_dvec3() + f64::from(radius) * (u * cos + v * sin);
            self.camera.world_to_view_f64(world.to_array())
        };
        let first = point(0);
        let mut previous = first;
        for index in 1..segments {
            let next = point(index);
            visit(previous, next);
            previous = next;
        }
        visit(previous, first);
    }

    fn depth(&self, points: &[ScreenPoint], weights: &[f64]) -> f64 {
        if self.perspective {
            points
                .iter()
                .zip(weights)
                .map(|((_, depth), weight)| weight / depth)
                .sum::<f64>()
                .recip()
        } else {
            points
                .iter()
                .zip(weights)
                .map(|((_, depth), weight)| weight * depth)
                .sum()
        }
    }

    fn segment(&self, [a, b]: [ViewPoint; 2]) -> Option<ScreenHit> {
        let (first, last) = if a[2] <= b[2] { (a, b) } else { (b, a) };
        let (near, far) = self.camera.depth_range();
        if last[2] < near || far.is_some_and(|far| first[2] > far) {
            return None;
        }
        let start = if first[2] < near {
            intersect_view_depth(first, last, near)
        } else {
            first
        };
        let end = match far {
            Some(far) if last[2] > far => intersect_view_depth(first, last, far),
            _ => last,
        };
        self.screen_segment(self.project(start)?, self.project(end)?)
    }

    fn screen_segment(&self, a: ScreenPoint, b: ScreenPoint) -> Option<ScreenHit> {
        let difference =
            |[x, y]: [f64; 2]| Vec2::ZERO.as_dvec2().with_x(x - a.0[0]).with_y(y - a.0[1]);
        let offset = difference(self.cursor);
        let edge = difference(b.0);
        let length = edge.length_squared();
        let along = if length > 0.0 {
            (offset.dot(edge) / length).clamp(0.0, 1.0)
        } else if a.1 <= b.1 {
            0.0
        } else {
            1.0
        };
        let distance_squared = (offset - edge * along).length_squared();
        distance_squared.is_finite().then(|| ScreenHit {
            distance_squared,
            depth: self.depth(&[a, b], &[1.0 - along, along]),
        })
    }

    fn triangle(&self, points: [ViewPoint; 3]) -> Option<ScreenHit> {
        // One clipping plane can add at most one vertex to a convex polygon.
        let (near, far) = self.camera.depth_range();
        let mut near_clipped = [[0.0; 3]; 5];
        let mut far_clipped = [[0.0; 3]; 5];
        let vertices = clip_polygon_depth(&points, &mut near_clipped, near, |z| z >= near);
        let vertices = match far {
            Some(far) => clip_polygon_depth(vertices, &mut far_clipped, far, |z| z <= far),
            None => vertices,
        };
        let mut projected = [([0.0; 2], 0.0); 5];
        let screen = &mut projected[..vertices.len()];
        for (point, &view) in screen.iter_mut().zip(vertices) {
            *point = self.project(view)?;
        }
        let (&first, rest) = screen.split_first()?;
        for edge in rest.windows(2) {
            if let Some(hit) = self.triangle_interior(first, edge[0], edge[1]) {
                return Some(hit);
            }
        }
        let mut best = None;
        for (&a, &b) in screen.iter().zip(screen.iter().cycle().skip(1)) {
            nearer_hit(&mut best, self.screen_segment(a, b));
        }
        best
    }

    fn triangle_interior(
        &self,
        a: ScreenPoint,
        b: ScreenPoint,
        c: ScreenPoint,
    ) -> Option<ScreenHit> {
        let difference = |to: [f64; 2]| {
            Vec2::ZERO
                .as_dvec2()
                .with_x(to[0] - a.0[0])
                .with_y(to[1] - a.0[1])
        };
        let ab = difference(b.0);
        let ac = difference(c.0);
        let offset = difference(self.cursor);
        let area = ab.perp_dot(ac);
        if area.abs() <= 1e-12 {
            return None;
        }
        let b_weight = offset.perp_dot(ac) / area;
        let c_weight = ab.perp_dot(offset) / area;
        let a_weight = 1.0 - b_weight - c_weight;
        (a_weight >= 0.0 && b_weight >= 0.0 && c_weight >= 0.0).then(|| ScreenHit {
            distance_squared: 0.0,
            depth: self.depth(&[a, b, c], &[a_weight, b_weight, c_weight]),
        })
    }
}

fn clip_polygon_depth<'a>(
    vertices: &[ViewPoint],
    clipped: &'a mut [ViewPoint; 5],
    depth: f64,
    inside: impl Fn(f64) -> bool,
) -> &'a [ViewPoint] {
    let Some(&last) = vertices.last() else {
        return &[];
    };
    let mut previous = last;
    let mut count = 0;
    for &next in vertices {
        if previous[2].min(next[2]) < depth && depth < previous[2].max(next[2]) {
            clipped[count] = intersect_view_depth(previous, next, depth);
            count += 1;
        }
        if inside(next[2]) {
            clipped[count] = next;
            count += 1;
        }
        previous = next;
    }
    &clipped[..count]
}

/// Cumulative change relative to the press. Translation and the rotation axis are world-space.
/// Scale factors are along the gizmo's captured basis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GizmoDelta3D {
    Translation(Vec3),
    Rotation { axis: Vec3, radians: f64 },
    Scale(Vec3),
}

/// A pointer drag using the camera and gizmo frame from the press.
#[derive(Debug)]
pub struct GizmoDrag3D {
    gizmo: Gizmo3D,
    camera: ViewportCamera3D,
    handle: GizmoHandle3D,
    operation: DragOperation,
    delta: GizmoDelta3D,
}

impl GizmoDrag3D {
    /// Starts a drag with a previously acquired handle. Use `Gizmo3D::begin_drag` to acquire one
    /// with hit testing. A grazing ray or a rotation press too close to the pivot is rejected.
    #[must_use]
    pub fn begin(
        gizmo: Gizmo3D,
        camera: &ViewportCamera3D,
        handle: GizmoHandle3D,
        cursor: PanelPoint,
    ) -> Option<Self> {
        if handle.mode() != gizmo.mode() || !camera.contains(cursor) {
            return None;
        }
        let radius = gizmo.world_radius(camera)?;
        let operation = DragOperation::begin(gizmo, camera, handle, cursor, radius)?;
        Some(Self {
            gizmo,
            camera: *camera,
            handle,
            delta: operation.initial_delta(),
            operation,
        })
    }

    #[must_use]
    pub const fn gizmo(&self) -> Gizmo3D {
        self.gizmo
    }

    #[must_use]
    pub const fn handle(&self) -> GizmoHandle3D {
        self.handle
    }

    /// The last valid delta, initially the identity of the captured tool.
    #[must_use]
    pub const fn delta(&self) -> GizmoDelta3D {
        self.delta
    }

    /// Samples pane-local pixels, including off-pane positions during capture. Translation snaps
    /// relative to the press along the constraint axes. Rotation keeps its unsnapped accumulated
    /// angle. Scale snaps relative to one and clamps to positive factors of at least 0.01.
    pub fn update(&mut self, cursor: PanelPoint, snap: GizmoSnap3D) -> Option<GizmoDelta3D> {
        let ray = RelativeRay::new(&self.camera, cursor, self.gizmo.pivot)?;
        let delta = self.operation.sample(cursor, ray, snap)?;
        self.delta = delta;
        Some(delta)
    }
}

#[derive(Debug)]
enum DragOperation {
    TranslateAxis {
        axis: Vec3,
        start: f64,
    },
    TranslatePlane {
        u: Vec3,
        normal: Vec3,
        start: [f64; 3],
    },
    Rotate {
        axis: Vec3,
        previous: Option<[f64; 3]>,
        radians: f64,
        dead_zone: f64,
    },
    ScaleAxis {
        axis: Vec3,
        affected: Vec3,
        start: f64,
        radius: f64,
    },
    ScaleUniform {
        start: PanelPoint,
    },
}

impl DragOperation {
    fn begin(
        gizmo: Gizmo3D,
        camera: &ViewportCamera3D,
        handle: GizmoHandle3D,
        cursor: PanelPoint,
        radius: f32,
    ) -> Option<Self> {
        use GizmoHandle3D::*;

        let ray = RelativeRay::new(camera, cursor, gizmo.pivot)?;
        let radius = f64::from(radius);
        let [x, y, z] = gizmo.axes();
        let plane = |u: Vec3, v: Vec3| {
            let normal = u.cross(v);
            Some(Self::TranslatePlane {
                u,
                normal,
                start: ray.plane_offset(normal)?,
            })
        };
        let rotate = |axis| {
            let dead_zone = radius / AXIS_PIXELS;
            Some(Self::Rotate {
                axis,
                previous: Some(ray.rotation_direction(axis, dead_zone)?),
                radians: 0.0,
                dead_zone,
            })
        };
        let move_axis = |axis| {
            Some(Self::TranslateAxis {
                axis,
                start: ray.axis_parameter(axis)?,
            })
        };
        let scale_axis = |axis, affected| {
            Some(Self::ScaleAxis {
                axis,
                affected,
                start: ray.axis_parameter(axis)?,
                radius,
            })
        };
        match handle {
            TranslateX => move_axis(x),
            TranslateY => move_axis(y),
            TranslateZ => move_axis(z),
            TranslateXY => plane(x, y),
            TranslateXZ => plane(x, z),
            TranslateYZ => plane(y, z),
            TranslateView => plane(camera.right(), camera.up()),
            RotateX => rotate(x),
            RotateY => rotate(y),
            RotateZ => rotate(z),
            RotateView => rotate(-camera.forward()),
            ScaleX => scale_axis(x, Vec3::X),
            ScaleY => scale_axis(y, Vec3::Y),
            ScaleZ => scale_axis(z, Vec3::Z),
            ScaleUniform => Some(Self::ScaleUniform { start: cursor }),
        }
    }

    fn initial_delta(&self) -> GizmoDelta3D {
        match *self {
            Self::TranslateAxis { .. } | Self::TranslatePlane { .. } => {
                GizmoDelta3D::Translation(Vec3::ZERO)
            }
            Self::Rotate { axis, .. } => GizmoDelta3D::Rotation { axis, radians: 0.0 },
            Self::ScaleAxis { .. } | Self::ScaleUniform { .. } => GizmoDelta3D::Scale(Vec3::ONE),
        }
    }

    fn sample(
        &mut self,
        cursor: PanelPoint,
        ray: RelativeRay,
        snap: GizmoSnap3D,
    ) -> Option<GizmoDelta3D> {
        let snap_distance = |distance| {
            snap.grid
                .map_or(distance, |grid| grid.snap_distance(distance))
        };
        match self {
            Self::TranslateAxis { axis, start } => {
                let movement = snap_distance(ray.axis_parameter(*axis)? - *start);
                let translation = (axis.as_dvec3().normalize() * movement).as_vec3();
                translation
                    .is_finite()
                    .then_some(GizmoDelta3D::Translation(translation))
            }
            Self::TranslatePlane { u, normal, start } => {
                let next = ray.plane_offset(*normal)?;
                let movement: [f64; 3] = std::array::from_fn(|i| next[i] - start[i]);
                let u = u.as_dvec3().normalize();
                let normal = normal.as_dvec3().normalize();
                let v = normal.cross(u);
                let translation = (u * snap_distance(u.dot(movement.into()))
                    + v * snap_distance(v.dot(movement.into())))
                .as_vec3();
                translation
                    .is_finite()
                    .then_some(GizmoDelta3D::Translation(translation))
            }
            Self::Rotate {
                axis,
                previous,
                radians,
                dead_zone,
            } => {
                let Some(next) = ray.rotation_direction(*axis, *dead_zone) else {
                    *previous = None;
                    return None;
                };
                let (mut from, mut to) = (Vec3::ZERO.as_dvec3(), Vec3::ZERO.as_dvec3());
                *to.as_mut() = next;
                let step = previous.map_or(0.0, |previous| {
                    *from.as_mut() = previous;
                    axis.as_dvec3()
                        .normalize()
                        .dot(from.cross(to))
                        .atan2(from.dot(to))
                });
                let total = *radians + step;
                let angle = snap
                    .angle
                    .map_or(total, |snap| snap_to_step(total, snap.step_radians()));
                if !angle.is_finite() {
                    return None;
                }
                *radians = total;
                *previous = Some(next);
                Some(GizmoDelta3D::Rotation {
                    axis: *axis,
                    radians: angle,
                })
            }
            Self::ScaleAxis {
                axis,
                affected,
                start,
                radius,
            } => {
                let factor =
                    scale_factor((ray.axis_parameter(*axis)? - *start) / *radius, snap.scale)?;
                let factors =
                    Vec3::select(affected.cmpne(Vec3::ZERO), Vec3::splat(factor), Vec3::ONE);
                Some(GizmoDelta3D::Scale(factors))
            }
            Self::ScaleUniform { start } => {
                let [x, y] = (cursor.0.as_dvec2() - start.0.as_dvec2()).to_array();
                let factor = scale_factor((x - y) * FRAC_1_SQRT_2 / AXIS_PIXELS, snap.scale)?;
                Some(GizmoDelta3D::Scale(Vec3::splat(factor)))
            }
        }
    }
}

#[derive(Clone, Copy)]
struct RelativeRay {
    origin: [f64; 3],
    direction: [f64; 3],
}

impl RelativeRay {
    fn new(camera: &ViewportCamera3D, cursor: PanelPoint, pivot: Vec3) -> Option<Self> {
        let (origin, direction) = camera.panel_ray_f64(cursor)?;
        let pivot = pivot.as_dvec3().to_array();
        let origin = std::array::from_fn(|i| origin[i] - pivot[i]);
        (origin.into_iter().all(f64::is_finite) && direction.into_iter().all(f64::is_finite))
            .then_some(Self { origin, direction })
    }

    fn axis_parameter(self, axis: Vec3) -> Option<f64> {
        let axis = axis.as_dvec3().normalize();
        let mut origin = Vec3::ZERO.as_dvec3();
        let mut direction = Vec3::ZERO.as_dvec3();
        *origin.as_mut() = self.origin;
        *direction.as_mut() = self.direction;
        let cross = axis.cross(direction);
        let denominator = cross.length_squared();
        if denominator < MIN_DRAG_SINE.powi(2) {
            return None;
        }
        let ray_t = origin.cross(axis).dot(cross) / denominator;
        let axis_t = origin.cross(direction).dot(cross) / denominator;
        (ray_t >= 0.0 && ray_t.is_finite() && axis_t.is_finite()).then_some(axis_t)
    }

    fn plane_offset(self, normal: Vec3) -> Option<[f64; 3]> {
        let normal = normal.as_dvec3().normalize();
        let denominator = normal.dot(self.direction.into());
        if denominator.abs() < MIN_DRAG_SINE {
            return None;
        }
        let t = -normal.dot(self.origin.into()) / denominator;
        if t < 0.0 || !t.is_finite() {
            return None;
        }
        let offset = std::array::from_fn(|i| self.direction[i].mul_add(t, self.origin[i]));
        offset.into_iter().all(f64::is_finite).then_some(offset)
    }

    fn rotation_direction(self, axis: Vec3, dead_zone: f64) -> Option<[f64; 3]> {
        let mut direction = Vec3::ZERO.as_dvec3();
        *direction.as_mut() = self.plane_offset(axis)?;
        let length = direction.length();
        (length.is_finite() && length > dead_zone).then(|| (direction / length).to_array())
    }
}
