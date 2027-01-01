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
        if !self.origin_offset.into_iter().all(f64::is_finite)
            || !self.world_from_local.is_finite()
            || !self.water.size.is_finite()
            || (!self.water.infinite_ocean
                && (self.water.size.x <= 0.0 || self.water.size.y <= 0.0))
        {
            return None;
        }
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
    /// Containing footprints always outrank dry distances. Inside water, higher surface Y
    /// wins (matching `sample_mean_water`), then smaller bank distance. Outside water,
    /// smaller bank distance wins, then higher surface Y. Remaining ties break by anchor.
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
                let anchor_cmp = || {
                    key[1]
                        .total_cmp(&anchor[1])
                        .then_with(|| anchor[0].total_cmp(&key[0]))
                        .then_with(|| anchor[2].total_cmp(&key[2]))
                };
                b.inside_water
                    .cmp(&s.inside_water)
                    .then_with(|| {
                        if s.inside_water {
                            b.water_surface_y
                                .total_cmp(&s.water_surface_y)
                                .then_with(|| s.distance.total_cmp(&b.distance))
                        } else {
                            s.distance
                                .total_cmp(&b.distance)
                                .then_with(|| b.water_surface_y.total_cmp(&s.water_surface_y))
                        }
                    })
                    .then_with(anchor_cmp)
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
        // River footprint is the exact union of segment trapezoids and interior station joint
        // disks, with flat caps only at the first and last stations. Outside distance is the
        // exact Euclidean distance to that union; inside distance is the maximum clearance to
        // exterior edges across containing primitives, vanishing identically on the shoreline.
        let mut strips = self.segments.as_slice();
        while let Some(first) = strips.first() {
            let n = strips.partition_point(|s| s.river == first.river);
            let (river, rest) = strips.split_at(n);
            strips = rest;
            let [x, y, z] = self.anchors[first.river];
            let q = [p[0] - x, p[1] - z];
            let q_vec = Vec2::ZERO.as_dvec2().with_x(q[0]).with_y(q[1]);
            let mut inside_water = false;
            let mut max_inside_clearance = 0.0_f64;
            let mut nearest_inside_axis = f64::INFINITY;
            let mut inside_surface_y = y;
            let mut min_outside_dist = f64::INFINITY;
            let mut outside_surface_y = y;
            for (i, s) in river.iter().enumerate() {
                let [a, b] = s.points;
                let [start, end] = [a, b].map(|v| horizontal(v.position).as_dvec2());
                let [wa, wb] = [a, b].map(|v| f64::from(v.half_width.max(0.01)));
                let height = |t: f64| {
                    y + f64::from(a.position.y)
                        + t * (f64::from(b.position.y) - f64::from(a.position.y))
                };
                let seg = end - start;
                let len = seg.length();
                let dir = s.dir.as_dvec2();
                let normal = dir.perp();
                let rel = q_vec - start;
                let s_along = rel.dot(dir);
                let lat = rel.dot(normal);
                let a_l = (start - normal * wa).to_array();
                let a_r = (start + normal * wa).to_array();
                let b_l = (end - normal * wb).to_array();
                let b_r = (end + normal * wb).to_array();

                let in_strip = len > 0.0
                    && (0.0..=len).contains(&s_along)
                    && lat.abs() <= wa + (s_along / len) * (wb - wa);
                if in_strip {
                    let t = (s_along / len).clamp(0.0, 1.0);
                    let mut clearance = edge(q, a_l, b_l).0.min(edge(q, a_r, b_r).0);
                    if i == 0 {
                        clearance = clearance.min(edge(q, a_l, a_r).0);
                    }
                    if i + 1 == n {
                        clearance = clearance.min(edge(q, b_l, b_r).0);
                    }
                    inside_water = true;
                    max_inside_clearance = max_inside_clearance.max(clearance);
                    let axis = lat.abs();
                    if axis < nearest_inside_axis
                        || (axis == nearest_inside_axis && height(t) > inside_surface_y)
                    {
                        nearest_inside_axis = axis;
                        inside_surface_y = height(t);
                    }
                } else {
                    for (p0, p1, cap) in [
                        (a_l, b_l, None),
                        (a_r, b_r, None),
                        (a_l, a_r, Some(0.0)),
                        (b_l, b_r, Some(1.0)),
                    ] {
                        let (dist, t) = edge(q, p0, p1);
                        if dist < min_outside_dist {
                            min_outside_dist = dist;
                            outside_surface_y = height(cap.unwrap_or(t));
                        }
                    }
                }
                if i > 0 {
                    // Only the outer bend sector between adjacent strips (`rel · d_prev >= 0`
                    // and `rel · d_curr <= 0`) needs a circular joint cap, preventing short
                    // subdivided strips from protruding past flat river endpoints.
                    let prev_dir = river[i - 1].dir.as_dvec2();
                    if rel.dot(prev_dir) >= 0.0 && rel.dot(dir) <= 0.0 {
                        let d_center = rel.length();
                        let joint_y = height(0.0);
                        if d_center <= wa {
                            inside_water = true;
                            max_inside_clearance = max_inside_clearance.max(wa - d_center);
                            if d_center < nearest_inside_axis
                                || (d_center == nearest_inside_axis && joint_y > inside_surface_y)
                            {
                                nearest_inside_axis = d_center;
                                inside_surface_y = joint_y;
                            }
                        } else {
                            let dist = d_center - wa;
                            if dist < min_outside_dist {
                                min_outside_dist = dist;
                                outside_surface_y = joint_y;
                            }
                        }
                    }
                }
            }
            let sample = if inside_water {
                WaterProximitySample {
                    distance: max_inside_clearance,
                    inside_water: true,
                    water_surface_y: inside_surface_y,
                }
            } else {
                WaterProximitySample {
                    distance: min_outside_dist,
                    inside_water: false,
                    water_surface_y: outside_surface_y,
                }
            };
            consider([x, y, z], sample);
        }
        best.map(|(_, sample)| sample)
    }
}
