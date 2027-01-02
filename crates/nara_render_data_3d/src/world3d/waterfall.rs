use nara_core::{Color, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_render_data::RenderLayers;

/// One authored control point along a [`Waterfall3d`] crest lip (absolute world coordinates).
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct WaterfallCrestPoint3d {
    /// World-space crest lip position.
    pub position: Vec3,
    /// Horizontal launch direction normal to the cliff lip (normalized internally).
    pub launch_direction: Vec3,
    /// Horizontal launch speed `v0` at the lip (m/s).
    pub launch_speed: f32,
    /// Water sheet thickness `delta0` at the lip (m).
    pub sheet_thickness: f32,
    /// Target plunge pool elevation `y_plunge` (world Y, meters).
    pub plunge_y: f32,
}

impl Default for WaterfallCrestPoint3d {
    fn default() -> Self {
        Self {
            position: Vec3::new(0.0, 8.0, 0.0),
            launch_direction: Vec3::Z,
            launch_speed: 2.5,
            sheet_thickness: 0.35,
            plunge_y: 0.0,
        }
    }
}

/// Sample along a ballistic waterfall sheet at normalized crest coordinate `u` and flight time `tau`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterfallSheetSample3d {
    /// Position relative to the waterfall's crest anchor (`f64`-anchored for floating-origin safety).
    pub relative_position: Vec3,
    /// 3D velocity vector at flight time `tau` (m/s).
    pub velocity: Vec3,
    /// Continuity-thinned sheet thickness `delta(tau) = delta0 * v0 / |v(tau)|` (m).
    pub thickness: f32,
    /// Exponential air entrainment fraction in `[0, 1]`.
    pub aeration: f32,
    /// Cumulative arc-length traveled from the crest lip (m).
    pub arc_length: f32,
    /// Total flight time from lip to plunge target (s).
    pub flight_time: f32,
}

/// Plunge-pool impact point used for 4-way coupling into wakes, shallow water, foam, and wetness.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterfallPlungeImpact3d {
    /// Absolute world-space impact position (`f64`).
    pub world_position: [f64; 3],
    /// 3D impact velocity vector at plunge (m/s).
    pub velocity: Vec3,
    /// Effective impact radius (m).
    pub radius: f32,
    /// Volumetric inflow rate represented by this plunge station (m^3/s).
    pub flow_rate_m3_s: f32,
    /// Foam & mist intensity multiplier in `[0, 4]`.
    pub strength: f32,
}

/// Analytic ballistic waterfall sheet with continuity thinning, gravity-accelerated streaks,
/// and 4-way plunge-pool coupling into wakes, shallow water, foam history, and shoreline wetness.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Waterfall3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct Waterfall3d {
    /// Ordered crest lip points spanning the waterfall width (at least 2 points).
    pub crest: Vec<WaterfallCrestPoint3d>,
    /// Gravitational acceleration (m/s^2, default 9.81).
    pub gravity: f32,
    /// Exponential air entrainment rate (1/s, default 1.4).
    pub aeration_rate: f32,
    /// Linear base water tint.
    pub water_color: Color,
    /// Linear aerated foam / mist tint.
    pub foam_color: Color,
    /// Plunge-pool wake, foam, and shoreline wetness coupling strength.
    pub plunge_strength: f32,
    /// Radius of plunge-pool shoreline wetness and mist zone (m).
    pub plunge_wetness_radius: f32,
    pub enabled: bool,
    pub render_layers: RenderLayers,
}

impl Default for Waterfall3d {
    fn default() -> Self {
        Self {
            crest: vec![
                WaterfallCrestPoint3d {
                    position: Vec3::new(-2.5, 8.0, 0.0),
                    ..Default::default()
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(2.5, 8.0, 0.0),
                    ..Default::default()
                },
            ],
            gravity: super::GRAVITY,
            aeration_rate: 1.4,
            water_color: Color::rgb(0.10, 0.48, 0.46),
            foam_color: Color::rgb(0.92, 0.97, 0.98),
            plunge_strength: 1.0,
            plunge_wetness_radius: 4.5,
            enabled: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

impl Waterfall3d {
    /// Canonical gravity floor shared identically by CPU evaluation and `waterfall.wesl`.
    pub const MIN_GRAVITY: f32 = 0.1;

    /// Resolved finite gravitational acceleration shared by CPU and GPU.
    #[must_use]
    pub fn resolved_gravity(&self) -> f32 {
        if self.gravity.is_finite() && self.gravity >= Self::MIN_GRAVITY {
            self.gravity.clamp(Self::MIN_GRAVITY, 40.0)
        } else {
            super::GRAVITY
        }
    }

    /// Validates and normalizes all crest control points, rejecting any non-finite inputs.
    #[must_use]
    pub fn normalized_crest_points(&self) -> Option<Vec<WaterfallCrestPoint3d>> {
        if !self.enabled || self.crest.len() < 2 {
            return None;
        }
        let mut out = Vec::with_capacity(self.crest.len());
        for pt in &self.crest {
            if !pt.position.is_finite()
                || !pt.launch_direction.is_finite()
                || !pt.launch_speed.is_finite()
                || !pt.sheet_thickness.is_finite()
                || !pt.plunge_y.is_finite()
            {
                return None;
            }
            let dir = Vec3::new(pt.launch_direction.x, 0.0, pt.launch_direction.z)
                .try_normalize()
                .unwrap_or(Vec3::Z);
            out.push(WaterfallCrestPoint3d {
                position: pt.position,
                launch_direction: dir,
                launch_speed: pt.launch_speed.clamp(0.1, 40.0),
                sheet_thickness: pt.sheet_thickness.clamp(0.01, 8.0),
                plunge_y: pt.plunge_y,
            });
        }
        Some(out)
    }

    /// Absolute `f64` crest anchor (first crest point) for floating-origin stability.
    #[must_use]
    pub fn anchor(&self) -> Option<[f64; 3]> {
        let first = self.crest.first()?;
        first
            .position
            .is_finite()
            .then(|| first.position.as_dvec3().to_array())
    }

    /// Evaluates the exact flight time `tau_hit >= 0` for a free-falling parcel launching horizontally
    /// from `y_start` to `y_target` under `gravity`.
    #[must_use]
    pub fn flight_time_to_height(y_start: f32, y_target: f32, gravity: f32) -> f32 {
        let g = if gravity.is_finite() && gravity >= Self::MIN_GRAVITY {
            gravity.clamp(Self::MIN_GRAVITY, 40.0)
        } else {
            super::GRAVITY
        };
        let drop = (y_start - y_target).max(0.0);
        (2.0 * drop / g).sqrt()
    }

    /// Exact parabolic arc-length `int_0^tau sqrt(v0^2 + (g * t)^2) dt`.
    #[must_use]
    pub fn ballistic_arc_length(v0: f32, gravity: f32, tau: f32) -> f32 {
        let v0 = v0.max(0.05);
        let g = gravity.max(Self::MIN_GRAVITY);
        let gt = g * tau.max(0.0);
        let speed = v0.hypot(gt);
        0.5 * (gt * speed + v0 * v0 * (gt / v0).asinh()) / g
    }

    /// Continuity-conserving sheet thickness `delta(tau) = delta0 * v0 / |v(tau)|`.
    #[must_use]
    pub fn sheet_thickness(delta0: f32, v0: f32, gravity: f32, tau: f32) -> f32 {
        let v0 = v0.max(0.05);
        let speed = v0.hypot(gravity.max(Self::MIN_GRAVITY) * tau.max(0.0));
        (delta0.max(0.005) * v0 / speed).max(0.002)
    }

    /// Interpolates a crest control point at normalized span parameter `u` in `[0, 1]`.
    /// Matches `waterfall.wesl` control-point interpolation bit-for-bit.
    #[must_use]
    pub fn sample_crest(&self, u: f32) -> Option<WaterfallCrestPoint3d> {
        if !self.enabled || self.crest.len() < 2 || !u.is_finite() {
            return None;
        }
        let spans = self.crest.len() - 1;
        let scaled = u.clamp(0.0, 1.0) * spans as f32;
        let i = (scaled.floor() as usize).min(spans - 1);
        let t = scaled - i as f32;
        let a = self.crest[i];
        let b = self.crest[i + 1];
        if !a.position.is_finite()
            || !b.position.is_finite()
            || !a.launch_direction.is_finite()
            || !b.launch_direction.is_finite()
            || !a.launch_speed.is_finite()
            || !b.launch_speed.is_finite()
            || !a.sheet_thickness.is_finite()
            || !b.sheet_thickness.is_finite()
            || !a.plunge_y.is_finite()
            || !b.plunge_y.is_finite()
        {
            return None;
        }
        let dir_a = Vec3::new(a.launch_direction.x, 0.0, a.launch_direction.z)
            .try_normalize()
            .unwrap_or(Vec3::Z);
        let dir_b = Vec3::new(b.launch_direction.x, 0.0, b.launch_direction.z)
            .try_normalize()
            .unwrap_or(Vec3::Z);
        let lerp = |x: f32, y: f32| x + (y - x) * t;
        let position = a.position.lerp(b.position, t);
        let dir = Vec3::new(lerp(dir_a.x, dir_b.x), 0.0, lerp(dir_a.z, dir_b.z))
            .try_normalize()
            .unwrap_or(Vec3::Z);
        let speed_a = a.launch_speed.clamp(0.1, 40.0);
        let speed_b = b.launch_speed.clamp(0.1, 40.0);
        let thick_a = a.sheet_thickness.clamp(0.01, 8.0);
        let thick_b = b.sheet_thickness.clamp(0.01, 8.0);
        let point = WaterfallCrestPoint3d {
            position,
            launch_direction: dir,
            launch_speed: lerp(speed_a, speed_b),
            sheet_thickness: lerp(thick_a, thick_b),
            plunge_y: lerp(a.plunge_y, b.plunge_y),
        };
        point.position.is_finite().then_some(point)
    }

    /// Evaluates the ballistic waterfall sheet at normalized coordinates `(u, v)` in `[0, 1]^2`.
    #[must_use]
    pub fn sample_sheet(&self, u: f32, v: f32) -> Option<WaterfallSheetSample3d> {
        let anchor = self.anchor()?;
        let lip = self.sample_crest(u)?;
        let g = self.resolved_gravity();
        let aeration_rate = if self.aeration_rate.is_finite() && self.aeration_rate >= 0.0 {
            self.aeration_rate
        } else {
            1.4
        };
        let flight_time = Self::flight_time_to_height(lip.position.y, lip.plunge_y, g);
        let tau = v.clamp(0.0, 1.0) * flight_time;
        let lip_rel = Vec3::new(
            (f64::from(lip.position.x) - anchor[0]) as f32,
            (f64::from(lip.position.y) - anchor[1]) as f32,
            (f64::from(lip.position.z) - anchor[2]) as f32,
        );
        let relative_position = lip_rel + lip.launch_direction * (lip.launch_speed * tau)
            - Vec3::Y * (0.5 * g * tau * tau);
        let velocity = lip.launch_direction * lip.launch_speed - Vec3::Y * (g * tau);
        let thickness = Self::sheet_thickness(lip.sheet_thickness, lip.launch_speed, g, tau);
        let aeration = (1.0 - (-aeration_rate * tau).exp()).clamp(0.0, 1.0);
        let arc_length = Self::ballistic_arc_length(lip.launch_speed, g, tau);
        Some(WaterfallSheetSample3d {
            relative_position,
            velocity,
            thickness,
            aeration,
            arc_length,
            flight_time,
        })
    }

    /// Computes a conservative anchor-relative AABB covering every crest segment's lip and full
    /// parabolic trajectory (including bulging intermediate control points).
    #[must_use]
    pub fn ballistic_bounds_local(&self, anchor: [f64; 3]) -> Option<(Vec3, Vec3)> {
        let pts = self.normalized_crest_points()?;
        let g = self.resolved_gravity();
        let mut min_p = Vec3::splat(f32::INFINITY);
        let mut max_p = Vec3::splat(f32::NEG_INFINITY);
        let mut include = |p: Vec3, pad: f32| {
            min_p = min_p.min(p - Vec3::splat(pad));
            max_p = max_p.max(p + Vec3::splat(pad));
        };
        for seg in pts.windows(2) {
            for &sub in &[0.0_f32, 0.5_f32, 1.0_f32] {
                let pos = seg[0].position.lerp(seg[1].position, sub);
                let dir = Vec3::new(
                    seg[0].launch_direction.x
                        + (seg[1].launch_direction.x - seg[0].launch_direction.x) * sub,
                    0.0,
                    seg[0].launch_direction.z
                        + (seg[1].launch_direction.z - seg[0].launch_direction.z) * sub,
                )
                .try_normalize()
                .unwrap_or(Vec3::Z);
                let speed = seg[0].launch_speed + (seg[1].launch_speed - seg[0].launch_speed) * sub;
                let thick = seg[0].sheet_thickness
                    + (seg[1].sheet_thickness - seg[0].sheet_thickness) * sub;
                let plunge_y = seg[0].plunge_y + (seg[1].plunge_y - seg[0].plunge_y) * sub;
                let flight = Self::flight_time_to_height(pos.y, plunge_y, g);
                let lip_rel = Vec3::new(
                    (f64::from(pos.x) - anchor[0]) as f32,
                    (f64::from(pos.y) - anchor[1]) as f32,
                    (f64::from(pos.z) - anchor[2]) as f32,
                );
                let pad = thick.max(0.25);
                include(lip_rel, pad);
                // Mid-trajectory and plunge endpoints bound the convex parabola.
                let mid_tau = 0.5 * flight;
                let mid_p =
                    lip_rel + dir * (speed * mid_tau) - Vec3::Y * (0.5 * g * mid_tau * mid_tau);
                let hit_p =
                    lip_rel + dir * (speed * flight) - Vec3::Y * (0.5 * g * flight * flight);
                include(mid_p, pad);
                include(hit_p, pad);
            }
        }
        (min_p.is_finite() && max_p.is_finite()).then_some((min_p, max_p))
    }

    /// Computes representative plunge-pool impact stations distributed uniformly by horizontal crest
    /// arc length along the waterfall bottom edge.
    #[must_use]
    pub fn plunge_impacts(&self, stations: usize) -> Vec<WaterfallPlungeImpact3d> {
        if stations == 0 {
            return Vec::new();
        }
        let Some(pts) = self.normalized_crest_points() else {
            return Vec::new();
        };
        let Some(anchor) = self.anchor() else {
            return Vec::new();
        };
        let spans = pts.len() - 1;
        let mut cum_len = Vec::with_capacity(pts.len());
        cum_len.push(0.0_f32);
        let mut total_width = 0.0_f32;
        for w in pts.windows(2) {
            let d = w[1].position - w[0].position;
            let seg_len = d.x.hypot(d.z);
            total_width += seg_len;
            cum_len.push(total_width);
        }
        if !total_width.is_finite() || total_width <= 0.01 {
            return Vec::new();
        }
        let station_width = total_width / stations as f32;
        let strength = if self.plunge_strength.is_finite() {
            self.plunge_strength.clamp(0.0, 4.0)
        } else {
            1.0
        };
        let mut out = Vec::with_capacity(stations);
        for i in 0..stations {
            let target_s = (i as f32 + 0.5) * station_width;
            let mut seg_idx = 0usize;
            while seg_idx + 1 < spans && cum_len[seg_idx + 1] < target_s {
                seg_idx += 1;
            }
            let seg_start = cum_len[seg_idx];
            let seg_len = (cum_len[seg_idx + 1] - seg_start).max(1.0e-6);
            let local_t = ((target_s - seg_start) / seg_len).clamp(0.0, 1.0);
            let u = (seg_idx as f32 + local_t) / spans as f32;
            let Some(lip) = self.sample_crest(u) else {
                continue;
            };
            let Some(sample) = self.sample_sheet(u, 1.0) else {
                continue;
            };
            let world_position = [
                anchor[0] + f64::from(sample.relative_position.x),
                anchor[1] + f64::from(sample.relative_position.y),
                anchor[2] + f64::from(sample.relative_position.z),
            ];
            let radius = (0.5 * station_width + sample.thickness * 2.5).clamp(0.35, 6.0);
            let flow_rate_m3_s = (station_width * lip.sheet_thickness * lip.launch_speed).max(0.0);
            out.push(WaterfallPlungeImpact3d {
                world_position,
                velocity: sample.velocity,
                radius,
                flow_rate_m3_s,
                strength,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ballistic_waterfall_conserves_continuity_and_hits_plunge_elevation() {
        let wf = Waterfall3d {
            crest: vec![
                WaterfallCrestPoint3d {
                    position: Vec3::new(-3.0, 12.0, 0.0),
                    launch_direction: Vec3::Z,
                    launch_speed: 3.0,
                    sheet_thickness: 0.4,
                    plunge_y: 2.0,
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(3.0, 12.0, 0.0),
                    launch_direction: Vec3::Z,
                    launch_speed: 3.0,
                    sheet_thickness: 0.4,
                    plunge_y: 2.0,
                },
            ],
            gravity: 9.81,
            aeration_rate: 1.5,
            ..Default::default()
        };
        let anchor = wf.anchor().unwrap();
        let top = wf.sample_sheet(0.5, 0.0).unwrap();
        let mid = wf.sample_sheet(0.5, 0.5).unwrap();
        let bot = wf.sample_sheet(0.5, 1.0).unwrap();

        // Exact plunge elevation hit: y0 - 0.5*g*tau^2 == plunge_y.
        let hit_y = anchor[1] + f64::from(bot.relative_position.y);
        assert!((hit_y - 2.0).abs() < 1.0e-5, "hit_y={hit_y}");
        assert!((top.thickness - 0.4).abs() < 1.0e-6);

        // Volumetric continuity along the falling sheet: delta(tau) * |v(tau)| == delta0 * v0.
        let q0 = top.thickness * top.velocity.length();
        for s in [mid, bot] {
            let q = s.thickness * s.velocity.length();
            assert!((q - q0).abs() < 1.0e-4, "continuity drift: q={q} q0={q0}");
        }
        assert!(bot.thickness < mid.thickness && mid.thickness < top.thickness);
        assert!(bot.aeration > mid.aeration && mid.aeration > top.aeration);
        assert!(bot.arc_length > mid.arc_length && mid.arc_length > 0.0);

        // Plunge impacts conserve total discharge across stations.
        let impacts = wf.plunge_impacts(6);
        assert_eq!(impacts.len(), 6);
        let total_flow: f32 = impacts.iter().map(|i| i.flow_rate_m3_s).sum();
        let expected_flow = 6.0 * 0.4 * 3.0; // width * delta0 * v0
        assert!((total_flow - expected_flow).abs() < 1.0e-4);
    }

    #[test]
    fn uneven_drop_arc_length_bounds_and_nan_rejection() {
        // P1-8: uneven drop heights (2m vs 18m) must hit exact interpolated plunge_y at every u.
        let wf = Waterfall3d {
            crest: vec![
                WaterfallCrestPoint3d {
                    position: Vec3::new(0.0, 20.0, 0.0),
                    launch_direction: Vec3::Z,
                    launch_speed: 2.5,
                    sheet_thickness: 0.3,
                    plunge_y: 18.0, // 2m drop
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(10.0, 20.0, 0.0),
                    launch_direction: Vec3::Z,
                    launch_speed: 2.5,
                    sheet_thickness: 0.3,
                    plunge_y: 2.0, // 18m drop
                },
            ],
            gravity: 0.08, // below MIN_GRAVITY=0.1 -> falls back cleanly to GRAVITY
            ..Default::default()
        };
        assert_eq!(wf.resolved_gravity(), super::super::GRAVITY);
        let anchor = wf.anchor().unwrap();
        for &u in &[0.0_f32, 0.25, 0.375, 0.5, 0.75, 1.0] {
            let bot = wf.sample_sheet(u, 1.0).unwrap();
            let hit_y = anchor[1] + f64::from(bot.relative_position.y);
            let expected_y = 18.0 + (2.0 - 18.0) * u as f64;
            assert!(
                (hit_y - expected_y).abs() < 1.0e-4,
                "u={u}: hit_y={hit_y} vs expected={expected_y}"
            );
        }

        // P2-17: 1m + 99m non-uniform crest distributes 4 stations by horizontal arc length
        // (12.5m, 37.5m, 62.5m, 87.5m along the 100m span, not half on the 1m stub!).
        let skewed = Waterfall3d {
            crest: vec![
                WaterfallCrestPoint3d {
                    position: Vec3::new(0.0, 10.0, 0.0),
                    launch_direction: Vec3::Z,
                    launch_speed: 2.0,
                    sheet_thickness: 0.2,
                    plunge_y: 0.0,
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(1.0, 10.0, 20.0), // 20m bulge!
                    launch_direction: Vec3::Z,
                    launch_speed: 2.0,
                    sheet_thickness: 0.2,
                    plunge_y: 0.0,
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(100.0, 10.0, 0.0),
                    launch_direction: Vec3::Z,
                    launch_speed: 2.0,
                    sheet_thickness: 0.2,
                    plunge_y: 0.0,
                },
            ],
            ..Default::default()
        };
        let impacts = skewed.plunge_impacts(4);
        assert_eq!(impacts.len(), 4);
        // Only the first station lies in the first quarter (~30m); stations 2..4 lie well past x=20.
        assert!(impacts[1].world_position[0] > 20.0);
        // Conservative ballistic AABB must include the z=+20m bulging intermediate control point.
        let (min_b, max_b) = skewed
            .ballistic_bounds_local(skewed.anchor().unwrap())
            .unwrap();
        assert!(max_b.z >= 20.0, "bulge excluded from AABB: max_b={max_b:?}");
        assert!(min_b.y <= -10.0, "plunge floor excluded: min_b={min_b:?}");

        // P2-9 / P2-17: NaN launch_speed must be rejected cleanly.
        let mut bad = wf;
        bad.crest[0].launch_speed = f32::NAN;
        assert!(bad.sample_crest(0.5).is_none());
        assert!(bad.plunge_impacts(4).is_empty());
    }
}
