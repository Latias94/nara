use super::*;

/// Nearest static bank in absolute world space. An unbounded ocean has no edge
/// and reports infinite distance. The footprint test is independent of ground Y.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterProximitySample {
    pub distance: f64,
    pub water_surface_y: f64,
    pub inside_water: bool,
}

impl WaterProximitySample {
    pub fn submersion(self, ground_y: f64) -> f64 {
        (self.water_surface_y - ground_y).max(0.0)
    }
}

// Project in f64 after subtracting the absolute origin. Returns distance and edge fraction.
fn edge(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> (f64, f64) {
    let [x, z] = [p[0] - a[0], p[1] - a[1]];
    let [dx, dz] = [b[0] - a[0], b[1] - a[1]];
    let len2 = dx * dx + dz * dz;
    let t = if len2 > 0.0 {
        ((x * dx + z * dz) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((x - t * dx).hypot(z - t * dz), t)
}

impl HydrologyWaterBody3d {
    fn proximity(self, [x, z]: [f64; 2]) -> Option<WaterProximitySample> {
        let transform = self.world_from_local;
        let center = Vec3::from(transform.translation).as_dvec3();
        let p = Vec2::ZERO
            .as_dvec2()
            .with_x(x - self.origin_offset[0] - center.x)
            .with_y(z - self.origin_offset[2] - center.z);
        let axes = [Vec3::X, Vec3::Z].map(|axis| transform.transform_vector3(axis));
        let [u, v] = axes.map(|a| horizontal(a).as_dvec2());
        let det = u.perp_dot(v);
        if !det.is_finite() || det == 0.0 {
            return None;
        }
        let local = [p.perp_dot(v) / det, u.perp_dot(p) / det];
        let half = self.water.size.as_dvec2() * 0.5;
        let inside_water =
            self.water.infinite_ocean || (local[0].abs() <= half.x && local[1].abs() <= half.y);
        let mut distance = f64::INFINITY;
        let mut at = local;
        if !self.water.infinite_ocean {
            let corners = [
                [-half.x, -half.y],
                [half.x, -half.y],
                [half.x, half.y],
                [-half.x, half.y],
            ];
            let points = corners.map(|[a, b]| (u * a + v * b).to_array());
            for i in 0..4 {
                let j = (i + 1) % 4;
                let (d, t) = edge(p.to_array(), points[i], points[j]);
                if d < distance {
                    distance = d;
                    if !inside_water {
                        at = std::array::from_fn(|k| {
                            corners[i][k] + t * (corners[j][k] - corners[i][k])
                        });
                    }
                }
            }
        }
        let water_surface_y = self.origin_offset[1]
            + center.y
            + at[0] * f64::from(axes[0].y)
            + at[1] * f64::from(axes[1].y);
        water_surface_y.is_finite().then_some(WaterProximitySample {
            distance,
            water_surface_y,
            inside_water,
        })
    }
}

impl HydrologyField3d {
    /// Accepts a DVec2 or [x,z]. Only mean geometry participates, including the
    /// outside of finite footprints. No waves, ice, clocks or dynamic exclusion volumes.
    /// Ties use the body's absolute anchor (higher Y, then lower X/Z). For
    /// coincident anchors prefer higher surface Y, then a containing footprint.
    pub fn distance_to_water_xz(
        &self,
        point_xz: impl Into<[f64; 2]>,
    ) -> Option<WaterProximitySample> {
        let p = point_xz.into();
        if !p.into_iter().all(f64::is_finite) {
            return None;
        }
        let mut best: Option<([f64; 3], WaterProximitySample)> = None;
        let mut consider = |anchor: [f64; 3], s: WaterProximitySample| {
            if best.is_none_or(|(key, b)| {
                s.distance
                    .total_cmp(&b.distance)
                    .then_with(|| key[1].total_cmp(&anchor[1]))
                    .then_with(|| anchor[0].total_cmp(&key[0]))
                    .then_with(|| anchor[2].total_cmp(&key[2]))
                    .then_with(|| b.water_surface_y.total_cmp(&s.water_surface_y))
                    .then_with(|| b.inside_water.cmp(&s.inside_water))
                    .is_lt()
            }) {
                best = Some((anchor, s));
            }
        };
        for body in &self.static_bodies {
            if let Some(sample) = body.proximity(p) {
                let center = body.world_from_local.translation.to_array();
                consider(
                    std::array::from_fn(|i| body.origin_offset[i] + f64::from(center[i])),
                    sample,
                );
            }
        }
        // Only the first and last stations have caps. Interior station edges
        // are shared by neighbouring strips and must never count as shoreline.
        let mut strips = self.segments.as_slice();
        while let Some(first) = strips.first() {
            let n = strips.partition_point(|s| s.river == first.river);
            let (river, rest) = strips.split_at(n);
            strips = rest;
            let [x, y, z] = self.anchors[first.river];
            let q = [p[0] - x, p[1] - z];
            let mut sample = WaterProximitySample {
                distance: f64::INFINITY,
                inside_water: false,
                water_surface_y: y,
            };
            let mut nearest_axis = f64::INFINITY;
            for (i, s) in river.iter().enumerate() {
                let [a, b] = s.points;
                let [start, end] = [a, b].map(|v| horizontal(v.position).as_dvec2());
                let [wa, wb] = [a, b].map(|v| f64::from(v.half_width.max(0.01)));
                let (axis, t) = edge(q, start.to_array(), end.to_array());
                let height = |t: f64| {
                    y + f64::from(a.position.y)
                        + t * (f64::from(b.position.y) - f64::from(a.position.y))
                };
                // At a bend, only extend the strip into the neighbouring
                // cross section. A distant interior strip cannot round a flat cap.
                let offset = Vec2::ZERO.as_dvec2().with_x(q[0]).with_y(q[1]) - start;
                let past_end = offset - (end - start);
                let after_start = offset.dot(s.dir.as_dvec2()) >= 0.0
                    || (i > 0 && offset.dot(river[i - 1].dir.as_dvec2()) >= 0.0);
                let before_end = past_end.dot(s.dir.as_dvec2()) <= 0.0
                    || (i + 1 < n && past_end.dot(river[i + 1].dir.as_dvec2()) <= 0.0);
                if axis <= wa + t * (wb - wa) && after_start && before_end && axis < nearest_axis {
                    nearest_axis = axis;
                    sample.inside_water = true;
                    sample.water_surface_y = height(t);
                }
                let join = |other: Vec2| {
                    (s.dir + other)
                        .try_normalize()
                        .unwrap_or(s.dir)
                        .perp()
                        .as_dvec2()
                };
                let left = join(river[i.saturating_sub(1)].dir) * wa;
                let right = join(river[(i + 1).min(n - 1)].dir) * wb;
                let mut bank = |a, b, cap: Option<f64>| {
                    let (distance, t) = edge(q, a, b);
                    if distance < sample.distance {
                        sample.distance = distance;
                        if !sample.inside_water {
                            sample.water_surface_y = height(cap.unwrap_or(t));
                        }
                    }
                };
                for sign in [-1.0, 1.0] {
                    bank(
                        (start + sign * left).to_array(),
                        (end + sign * right).to_array(),
                        None,
                    );
                }
                if i == 0 {
                    bank(
                        (start - left).to_array(),
                        (start + left).to_array(),
                        Some(0.0),
                    );
                }
                if i + 1 == n {
                    bank(
                        (end - right).to_array(),
                        (end + right).to_array(),
                        Some(1.0),
                    );
                }
            }
            consider([x, y, z], sample);
        }
        best.map(|(_, sample)| sample)
    }
}
