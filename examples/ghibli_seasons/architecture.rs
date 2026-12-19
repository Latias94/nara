//! Irimoya mill, wheel and village. Every static assembly is merged once per finish.
use crate::{
    DemoResult,
    materials::Finish::*,
    seasons::{SeasonClimate, SeasonController},
    world_layout::*,
};
use nara::prelude::*;
use std::f32::consts::{PI, TAU};
#[path = "joinery.rs"]
mod joinery;
use joinery::Model;

#[derive(Resource)]
pub struct VillageArchitectureRig {
    waterwheel_entity: Entity,
    lanterns: [Entity; 8],
    lantern_intensity: f32,
}
const fn v(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3::new(x, y, z)
}
const X: Vec3 = Vec3::X;
const Y: Vec3 = Vec3::Y;
const Z: Vec3 = Vec3::Z;
fn foot(p: Vec3) -> Vec3 {
    v(p.x, terrain_height(p.x, p.z) - 0.38, p.z)
}
fn pier(m: &mut Model, top: Vec3, r: f32) -> DemoResult<()> {
    let a = foot(top);
    m.beam(Granite, a, a + Y * 0.68, r * 1.6, r * 1.6)?;
    m.beam(Cedar, a + Y * 0.57, top, r, r)
}

fn workshop(m: &mut Model) -> DemoResult<()> {
    let center = v(MILL_XZ.x, 0.0, MILL_XZ.y);
    let floor = terrain_height(center.x, center.z) + 0.65;
    let p = |x, y, z| center + v(x, y, z);
    m.block(Granite, p(0.0, 0.82, 0.0), v(10.62, 2.48, 8.82))?;
    m.block(Oak, p(0.0, floor - 0.13, 0.0), v(11.2, 0.28, 9.4))?;
    for i in 0..6 {
        let x = -5.25 + 2.1 * i as f32;
        pier(m, p(x, floor - 0.12, 5.62), 0.23)?;
        m.block(Cedar, p(x, floor - 0.16, 4.85), v(0.19, 0.2, 2.24))?;
    }
    for i in 0..6 {
        m.block(
            Cedar,
            p(0.0, floor - 0.03, 4.77 + i as f32 * 0.215),
            v(11.2, 0.11, 0.209),
        )?;
    }
    for i in 0..4 {
        m.block(
            Granite,
            p(0.0, floor - 0.19 - i as f32 * 0.16, 6.14 + i as f32 * 0.33),
            v(2.52, 0.29, 0.42),
        )?;
    }
    // Open paper bays are recessed between solid plaster aprons and lintels.
    for (tangent, out, n, width) in [
        (X, Z, 5, 2.1),
        (-X, -Z, 5, 2.1),
        (Z, -X, 4, 2.14),
        (-Z, X, 4, 2.14),
    ] {
        let base = center + out * if n == 5 { 4.28 } else { 5.25 };
        let at = |d: f32, h: f32, f: f32| base + tangent * d + Y * h + out * f;
        let span = n as f32 * width;
        for i in 0..=n {
            let d = i as f32 * width - 0.5 * span;
            m.beam(Cedar, at(d, floor, 0.0), at(d, 8.35, 0.0), 0.25, 0.25)?;
            if i == n {
                continue;
            }
            for story in 0..2 {
                let y = floor + story as f32 * 2.96;
                let door = out == Z && i == 2 && story == 0;
                let bottom = if door { y + 0.11 } else { y + 0.68 };
                let top = y + 2.47;
                let size = |w, h, depth| tangent.abs() * w + Y * h + out.abs() * depth;
                if !door {
                    m.block(
                        Lime,
                        at(d + width * 0.5, y + 0.34, -0.04),
                        size(width, 0.72, 0.15),
                    )?;
                }
                m.block(
                    Lime,
                    at(d + width * 0.5, y + 2.73, -0.04),
                    size(width, 0.54, 0.15),
                )?;
                if (out == -X && story == 0 && (1..=2).contains(&i)) || (out == -Z && i % 2 == 0) {
                    m.block(
                        Lime,
                        at(d + width * 0.5, (bottom + top) * 0.5, -0.04),
                        size(width, top - bottom, 0.17),
                    )?;
                    m.beam(
                        Cedar,
                        at(d, bottom, 0.08),
                        at(d + width, top, 0.08),
                        0.14,
                        0.14,
                    )?;
                } else {
                    m.panel(Shoji, [1, 1], Vec2::ONE, |s, t| {
                        at(d + width * s, lerp(top, bottom, t), 0.015)
                    })?;
                    for j in 1..6 {
                        let x = d + width * j as f32 / 6.0;
                        m.beam(
                            Cedar,
                            at(x, bottom, 0.055),
                            at(x, top, 0.055),
                            if j == 3 { 0.082 } else { 0.038 },
                            0.05,
                        )?;
                    }
                    for j in 0..=5 {
                        let h = lerp(bottom, top, j as f32 / 5.0);
                        m.block(
                            Cedar,
                            at(d + width * 0.5, h, 0.068),
                            size(width, if j % 5 == 0 { 0.105 } else { 0.034 }, 0.062),
                        )?;
                    }
                }
            }
        }
        for y in [floor, floor + 2.96, 8.08] {
            m.beam(
                Oak,
                at(-span * 0.5 - 0.31, y, 0.12),
                at(span * 0.5 + 0.31, y, 0.12),
                0.25,
                0.29,
            )?;
        }
        if out == Z || out == -X {
            let deck = floor + 2.96;
            for y in [deck, deck + 0.46, deck + 0.95] {
                m.beam(
                    Cedar,
                    at(-span * 0.5, y, 0.83),
                    at(span * 0.5, y, 0.83),
                    0.11,
                    0.12,
                )?;
            }
            for i in 0..=n * 4 {
                let d = span * (i as f32 / (n * 4) as f32 - 0.5);
                m.beam(
                    Cedar,
                    at(d, deck, 0.83),
                    at(d, deck + 1.0, 0.83),
                    0.075,
                    0.075,
                )?;
                if i % 4 == 0 {
                    m.beam(
                        Oak,
                        at(d, deck - 0.7, 0.06),
                        at(d, deck, 0.82),
                        0.135,
                        0.135,
                    )?;
                }
            }
            m.block(
                Cedar,
                at(0.0, deck, 0.48),
                tangent.abs() * span + out.abs() * 0.96 + Y * 0.16,
            )?;
        }
    }
    m.block(Cedar, p(0.0, 5.08, 0.0), v(10.51, 0.13, 8.56))?;
    roof(m, center)?;
    let stack = p(2.98, 0.0, -1.72);
    m.block(Granite, stack + Y * 10.3, v(1.04, 3.12, 0.97))?;
    m.block(Granite, stack + Y * 11.87, v(1.23, 0.22, 1.17))?;
    m.rod(Iron, stack + Y * 11.9, stack + Y * 12.95, 0.29)?;
    m.turned(
        Copper,
        stack + Y * 12.95,
        &[(0.46, 0.0), (0.46, 0.09), (0.0, 0.32)],
    )?;
    Ok(())
}

fn roof(m: &mut Model, center: Vec3) -> DemoResult<()> {
    // The upper gable holds its width until the break. The lower four skirts turn up
    // at the corners. Matching samples along the hips avoid cracks at every snow depth.
    let roof_point = |side: f32, u: f32, t: f32| {
        let skirt = ((t - 0.49) / 0.51).max(0.0);
        let y = 8.08 + 3.68 * (1.0 - t).powf(1.6) + 0.61 * u.powi(4) * t * t;
        center + v(side * t * 6.63, y, u * (3.83 + 1.92 * skirt))
    };
    for side in [-1.0, 1.0] {
        for (a, b) in [(0.0, 0.49), (0.49, 1.0)] {
            m.panel(Tile, [40, 12], Vec2::new(6.0, 2.0), |s, t| {
                roof_point(side, (2.0 * s - 1.0) * side, lerp(a, b, t))
            })?;
        }
        // A rolled fascia on all four edges. UV.y anchors its foot under the last tile.
        for end in [false, true] {
            m.panel(
                Eave,
                [if end { 36 } else { 40 }, 4],
                Vec2::new(6.0, 1.0),
                |s, t| {
                    let u = (s * 2.0 - 1.0) * side;
                    let mut p = roof_point(side, u, 1.0);
                    let out = if end {
                        p.x = center.x - u * 6.63;
                        p.z = center.z + side * 5.75;
                        Z
                    } else {
                        X
                    };
                    p + out * (side * 0.075 * (t * PI).sin()) - Y * (0.15 * t)
                },
            )?;
        }
        for j in 0..32 {
            let u = j as f32 / 16.0 - 1.0;
            let a = roof_point(side, u, 1.0);
            let b = roof_point(side, u + 0.0625, 1.0);
            m.beam(Oak, a - Y * 0.12, b - Y * 0.12, 0.22, 0.28)?;
            m.rod(
                Tile,
                a - Y * 0.025,
                a + X * (0.16 * side) - Y * 0.025,
                0.115,
            )?;
            m.beam(
                Cedar,
                a - Y * 0.2,
                roof_point(side, u, 0.72) - Y * 0.21,
                0.105,
                0.14,
            )?;
        }
        m.panel(Tile, [36, 12], Vec2::new(7.0, 2.0), |s, t| {
            let u = (1.0 - 2.0 * s) * side;
            let r = lerp(0.49, 1.0, t);
            let edge = roof_point(1.0, side, r);
            v(
                center.x + 6.63 * u * r,
                edge.y - 0.61 * (1.0 - u.powi(4)) * r * r,
                edge.z,
            )
        })?;
        for sign in [-1.0, 1.0] {
            for j in 0..16 {
                let at = |i: f32| {
                    roof_point(
                        sign,
                        side,
                        if i <= 8.0 {
                            0.49 * i / 8.0
                        } else {
                            0.49 + 0.51 * (i - 8.0) / 8.0
                        },
                    )
                };
                let a = at(j as f32);
                let b = at(j as f32 + 1.0);
                m.rod(Tile, a + Y * 0.055, b + Y * 0.055, 0.14)?;
                m.beam(Oak, a - Y * 0.15, b - Y * 0.15, 0.24, 0.24)?;
            }
        }
        let g = center + Z * (side * 3.81);
        for j in -10..=10 {
            let x = j as f32 * 0.3;
            let h = roof_point(1.0, side, x.abs() / 6.63).y;
            m.block(
                Lime,
                g + v(x, (h + 9.0) * 0.5, 0.0),
                v(0.307, h - 9.0, 0.14),
            )?;
        }
        for i in -4..=4 {
            m.block(
                Cedar,
                g + v(i as f32 * 0.61, 9.92, side * 0.14),
                v(0.13, 1.58 - 0.24 * (i as f32).abs(), 0.16),
            )?;
        }
        m.block(Cedar, g + v(0.0, 9.53, side * 0.13), v(6.6, 0.23, 0.24))?;
        let tip = g + v(0.0, 11.97, side * 0.39);
        m.rod(Tile, tip - Z * 0.13, tip + Z * 0.13, 0.41)?;
        m.rod(Copper, tip, tip + Z * (side * 0.166), 0.18)?;
        for sign in [-1.0, 1.0] {
            m.beam(
                Tile,
                tip + X * sign * 0.18,
                tip + v(sign * 0.46, 0.44, 0.0),
                0.16,
                0.2,
            )?;
        }
    }
    m.rod(
        Tile,
        center + v(0.0, 11.86, -4.25),
        center + v(0.0, 11.86, 4.25),
        0.24,
    )?;
    // Small west-facing clerestory, sheltered under a second flared cap.
    let dorm = center + v(-4.04, 9.63, 0.0);
    m.block(Oak, dorm + X * 0.92, v(1.98, 1.24, 3.54))?;
    m.panel(Shoji, [1, 1], Vec2::ONE, |s, t| {
        dorm + v(-0.08, 0.46 - t, 3.18 * (s - 0.5))
    })?;
    for j in -6..=6 {
        m.block(
            Cedar,
            dorm + v(-0.12, 0.0, j as f32 * 0.267),
            v(0.1, 1.08, 0.065),
        )?;
    }
    m.panel(Tile, [16, 8], Vec2::new(2.0, 1.0), |s, t| {
        dorm + v(
            -0.51 + t * 2.92,
            0.58 + 0.22 * (s * 2.0 - 1.0).powi(4) + 0.64 * t,
            4.1 * (s - 0.5),
        )
    })?;
    Ok(())
}
fn wheel(m: &mut Model) -> DemoResult<()> {
    let radius = WATERWHEEL_RADIUS;
    let polar = |x: f32, r: f32, t: f32| v(x, r * t.cos(), r * t.sin());
    m.rod(Oak, -X * 0.92, X * 2.75, 0.255)?;
    m.rod(Cedar, -X * 0.78, X * 0.78, 0.52)?;
    for side in [-1.0, 1.0] {
        let x = side * 0.59;
        m.rod(Copper, X * (x - 0.11), X * (x + 0.11), 0.566)?;
        // Face plate and concentric bearing lips catch grazing light in the close shot.
        for (a, b, r) in [
            (0.776, 0.803, 0.49),
            (0.802, 0.832, 0.299),
            (0.916, 0.952, 0.264),
        ] {
            m.rod(Copper, X * (a * side), X * (b * side), r)?;
        }
        m.rod(Iron, X * (side * 0.943), X * (side * 0.99), 0.162)?;
        for j in 0..12 {
            let a = TAU * j as f32 / 12.0;
            m.rotated(
                Oak,
                polar(x, 1.74, a),
                v(0.155, 2.71, 0.185),
                Quat::from_rotation_x(a),
            )?;
            let bolt = polar(x + side * 0.12, 0.397, a);
            m.rod(Iron, bolt, bolt + X * (side * 0.15), 0.049)?;
            m.rod(
                Copper,
                polar(x, 2.98, a),
                polar(x + side * 0.16, 2.98, a),
                0.067,
            )?;
        }
        for j in 0..48 {
            let a = TAU * (j as f32 + 0.5) / 48.0;
            m.rotated(
                Cedar,
                polar(x, 2.98, a),
                v(0.18, 0.29, 0.41),
                Quat::from_rotation_x(a),
            )?;
            m.rotated(
                Iron,
                polar(x + side * 0.094, 3.04, a),
                v(0.02, 0.075, 0.409),
                Quat::from_rotation_x(a),
            )?;
        }
    }
    for j in 0..24 {
        let a = TAU * j as f32 / 24.0;
        let q = Quat::from_rotation_x(a + 0.22);
        m.rotated(Oak, polar(0.0, radius - 0.27, a), v(1.43, 0.52, 0.082), q)?;
        m.rotated(
            Cedar,
            polar(0.0, 2.91, a - 0.052),
            v(1.34, 0.084, 0.38),
            Quat::from_rotation_x(a - 0.06),
        )?;
        for side in [-1.0, 1.0] {
            m.rotated(
                Cedar,
                polar(side * 0.656, 3.18, a - 0.044),
                v(0.075, 0.32, 0.31),
                q,
            )?;
        }
    }
    Ok(())
}

fn flume(m: &mut Model) -> DemoResult<()> {
    let curve = |t: f32| {
        let a = AQUEDUCT_START.lerp(v(4.4, 7.4, -24.0), t);
        let b = v(4.4, 7.4, -24.0).lerp(v(3.56, 6.76, -14.0), t);
        let c = v(3.56, 6.76, -14.0).lerp(AQUEDUCT_SPOUT, t);
        a.lerp(b, t).lerp(b.lerp(c, t), t)
    };
    let rail = |t: f32| Y.cross(curve(t + 0.001) - curve(t - 0.001)).normalize();
    for j in 0..40 {
        let t = j as f32 / 40.0;
        let t1 = t + 0.025;
        let a = curve(t);
        let b = curve(t1);
        let q = Quat::from_rotation_y((b.x - a.x).atan2(b.z - a.z))
            * Quat::from_rotation_x((a.y - b.y).atan2((b - a).length()));
        let length = a.distance(b) + 0.042;
        m.rotated(Oak, (a + b) * 0.5 - Y * 0.068, v(1.17, 0.135, length), q)?;
        for s in [-1.0, 1.0] {
            m.rotated(
                Cedar,
                (a + b) * 0.5 + q * v(s * 0.527, 0.161, 0.0),
                v(0.111, 0.4, length),
                q,
            )?;
        }
        if j % 5 == 0 || j == 36 {
            let span = rail(t);
            m.beam(Oak, a - span - Y * 0.22, a + span - Y * 0.22, 0.22, 0.2)?;
            for s in [-1.0, 1.0] {
                let top = a + span * s * 0.67 - Y * 0.21;
                let base = foot(top + span * s * 0.58);
                m.beam(Granite, base, base + Y * 0.71, 0.52, 0.52)?;
                m.beam(Cedar, base + Y * 0.54, top, 0.225, 0.225)?;
                m.beam(
                    Oak,
                    base.lerp(top, 0.32),
                    a - span * s * 0.61 - Y * 0.29,
                    0.146,
                    0.146,
                )?;
                m.beam(Iron, top, top + Y * 0.59, 0.082, 0.15)?;
            }
        }
    }
    m.panel(Race, [6, 80], Vec2::new(1.0, 24.0), |u, t| {
        curve(t) + rail(t) * (u - 0.5) * 0.95 + Y * (0.19 + 0.012 * (t * 140.0 + u * 8.0).sin())
    })?;
    m.panel(Race, [12, 16], Vec2::new(1.0, 1.0), |s, t| {
        AQUEDUCT_SPOUT
            + v(
                (s - 0.5) * (0.93 - 0.23 * t),
                0.19 - 1.57 * t * t,
                1.13 * t + 0.023 * (s * 28.0).sin(),
            )
    })?;
    Ok(())
}

fn bridge(m: &mut Model) -> DemoResult<()> {
    let z = BRIDGE_XZ.y;
    let center = river_center_x(z);
    let arch = |x: f32| v(center + x, 2.19 - 1.22 * (x / 5.5).powi(2), z);
    let vault = |x: f32| v(center + x, 1.68 - 2.03 * (x / 5.5).powi(2), z);
    for i in 0..25 {
        let a = (i as f32 - 12.5) * 0.44;
        let b = a + 0.44;
        let p = vault(a);
        let q = vault(b);
        let thickness = if i == 12 { 0.52 } else { 0.407 };
        m.rotated(
            Granite,
            (p + q) * 0.5 + Y * 0.14,
            v(p.distance(q) + 0.013, thickness, 3.27),
            Quat::from_rotation_z((q.y - p.y).atan2(0.44)),
        )?;
        let h = arch(a + 0.22).y;
        let lower = vault(a + 0.22).y + 0.19;
        m.block(
            Granite,
            v(center + a + 0.22, (lower + h) * 0.5, z),
            v(0.46, h - lower, 3.04),
        )?;
        m.block(
            Granite,
            v(center + a + 0.22, h + 0.018 * (i as f32 * 2.0).sin(), z),
            v(0.447, 0.218, 3.4),
        )?;
    }
    for sign in [-1.0, 1.0] {
        let bank = arch(5.5 * sign);
        m.block(Granite, bank - Y * 1.13, v(1.53, 2.29, 3.52))?;
        for j in 0..6 {
            let x = bank.x + sign * (0.47 + 0.39 * j as f32);
            let top = lerp(
                bank.y + 0.12,
                terrain_height(x, z) + 0.05,
                (j + 1) as f32 / 6.0,
            );
            m.block(Granite, v(x, top - 0.44, z), v(0.44, 0.91, 3.37))?;
        }
        for j in 0..=10 {
            let a = (j as f32 - 5.0) * 1.1;
            let post = arch(a) + Z * sign * 1.48;
            m.turned(
                Cedar,
                post,
                &[
                    (0.135, 0.0),
                    (0.135, 0.25),
                    (0.078, 0.31),
                    (0.068, 0.79),
                    (0.104, 0.89),
                    (0.119, 1.015),
                    (0.0, 1.065),
                ],
            )?;
            m.turned(
                Copper,
                post,
                &[(0.128, 0.97), (0.128, 1.027), (0.055, 1.101), (0.0, 1.137)],
            )?;
            if j < 10 {
                for h in [0.5, 0.92] {
                    m.beam(
                        Cedar,
                        post + Y * h,
                        arch(a + 1.1) + Z * sign * 1.48 + Y * h,
                        0.103,
                        0.105,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn shed(m: &mut Model) -> DemoResult<()> {
    let c = v(
        DRYING_SHED_XZ.x,
        terrain_height(DRYING_SHED_XZ.x, DRYING_SHED_XZ.y),
        DRYING_SHED_XZ.y,
    );
    for side in [-1.0, 1.0] {
        let eave = c + v(0.0, 3.46 - 0.36 * side, side * 2.16);
        m.block(Oak, eave, v(9.17, 0.22, 0.22))?;
        for i in -1..=1 {
            let p = eave + X * i as f32 * 4.07;
            pier(m, p, 0.195)?;
            m.beam(Cedar, p - Y * 0.93, p - X * i as f32 * 0.95, 0.148, 0.148)?;
        }
        let cord = c + v(0.0, 2.53, side * 1.38);
        for s in [-1.0, 1.0] {
            pier(m, cord + X * (s * 3.88), 0.11)?;
        }
        m.rod(Oak, cord - X * 3.96, cord + X * 3.96, 0.023)?;
        for j in -2..=2 {
            let p = cord + X * (j as f32 * 1.48 + 0.14 * side);
            m.panel(Sheet, [9, 12], Vec2::ONE, |u, t| {
                p + v(
                    1.22 * (u - 0.5),
                    -(1.88 + 0.07 * j as f32) * t,
                    0.056 * t * (u * 10.0 + side).sin(),
                )
            })?;
            for s in [-1.0, 1.0] {
                m.block(Cedar, p + X * (s * 0.48), v(0.069, 0.195, 0.062))?;
            }
        }
    }
    m.rotated(
        Tile,
        c + Y * 3.62,
        v(9.43, 0.22, 5.55),
        Quat::from_rotation_x(0.165),
    )?;
    for i in -8..=8 {
        m.rotated(
            Cedar,
            c + v(0.55 * i as f32, 3.45, 0.0),
            v(0.095, 0.132, 5.6),
            Quat::from_rotation_x(0.165),
        )?;
    }
    Ok(())
}
fn lantern(m: &mut Model, p: Vec3, i: usize) -> DemoResult<()> {
    let hook = p + Y * 0.58;
    if i < 3 || i == 6 {
        let arm = if i == 1 { Z * 0.65 } else { X * 0.48 };
        let post = hook + arm;
        let base = if i == 1 {
            v(post.x, 2.25, post.z)
        } else {
            foot(post)
        };
        m.beam(Oak, base, post + Y * 0.15, 0.153, 0.153)?;
        m.beam(Cedar, post + arm * 0.3, hook - arm * 0.3, 0.092, 0.108)?;
        m.beam(Cedar, post - Y * 0.38, hook, 0.061, 0.061)?;
        if i == 0 {
            m.block(Cedar, base + Y * 0.99, v(0.57, 0.55, 0.37))?;
            m.block(Iron, base + v(0.0, 1.12, 0.184), v(0.39, 0.048, 0.036))?;
            m.rotated(
                Oak,
                base + Y * 1.32,
                v(0.69, 0.074, 0.54),
                Quat::from_rotation_x(0.19),
            )?;
        }
    } else if i == 7 {
        m.rod(Iron, hook, p + Y * 1.94, 0.018)?;
    } else {
        m.beam(
            Cedar,
            hook,
            hook + if i == 5 {
                -Z * 1.3
            } else {
                X * 0.68 + if i == 3 { -Z * 0.74 } else { Z * 0.54 }
            },
            0.115,
            0.135,
        )?;
    }
    m.rod(Iron, p + Y * 0.33, hook, 0.016)?;
    let radius = |t: f32| 0.166 + 0.099 * (t * PI).sin();
    let shade = |s: f32, t: f32| {
        p + v(
            radius(t) * (s * TAU).cos(),
            0.36 - 0.72 * t,
            radius(t) * (s * TAU).sin(),
        )
    };
    m.panel(Lantern, [24, 12], Vec2::ONE, shade)?;
    for j in 0..=10 {
        let t = j as f32 * 0.1;
        let r = radius(t) + 0.006;
        let center = p + Y * (0.36 - 0.72 * t);
        if j == 0 || j == 10 {
            m.rod(Oak, center - Y * 0.035, center + Y * 0.035, r + 0.022)?;
        } else {
            m.turned(
                Cedar,
                center,
                &[
                    (r - 0.01, -0.006),
                    (r, -0.006),
                    (r, 0.006),
                    (r - 0.01, 0.006),
                ],
            )?;
        }
    }
    for j in 0..6 {
        for h in 0..4 {
            let at = |y: f32| shade(j as f32 / 6.0, y * 0.25);
            m.rod(Cedar, at(h as f32), at(h as f32 + 1.0), 0.009)?;
        }
    }
    m.rod(Copper, p - Y * 0.38, p - Y * 0.5, 0.029)?;
    Ok(())
}

fn props(m: &mut Model) -> DemoResult<()> {
    // Open staved tubs with an inner wall, hoop lips and a bail.
    for (i, (x, z, r, h)) in [
        (7.05, 2.56, 0.58, 0.78),
        (8.37, 2.75, 0.27, 0.47),
        (13.5, 2.65, 0.35, 0.53),
        (16.09, 11.38, 0.42, 0.54),
        (17.05, 11.53, 0.35, 0.48),
    ]
    .into_iter()
    .enumerate()
    {
        let p = v(
            x,
            if i < 3 {
                2.2
            } else {
                terrain_height(x, z) - 0.035
            },
            z,
        );
        m.turned(
            Cedar,
            p,
            &[
                (0.0, 0.0),
                (0.86 * r, 0.0),
                (r, h),
                (r - 0.046, h),
                (0.86 * r - 0.045, 0.07),
                (0.0, 0.07),
            ],
        )?;
        for j in 1..=if i < 3 { 2 } else { 6 } {
            let f = j as f32 / if i < 3 { 2.35 } else { 6.6 };
            let a = (0.86 + f * 0.14) * r + 0.018;
            m.turned(
                if i < 3 { Copper } else { Oak },
                p + Y * h * f,
                &[(a - 0.025, 0.0), (a, 0.0), (a, 0.04), (a - 0.02, 0.04)],
            )?;
        }
        if i == 0 {
            m.rod(Race, p + Y * 0.55, p + Y * 0.57, r - 0.061)?;
        } else {
            for j in 0..10 {
                let at = |a: f32| {
                    p + v(
                        r * (a * PI / 10.0).cos(),
                        h + r * (a * PI / 10.0).sin(),
                        0.0,
                    )
                };
                m.rod(Oak, at(j as f32), at(j as f32 + 1.0), 0.014)?;
            }
        }
    }
    for row in 0..4 {
        for col in 0..(7 - row) {
            let p = v(
                14.43 + 0.24 * col as f32 + 0.12 * row as f32,
                2.32 + 0.21 * row as f32,
                2.05,
            );
            let end = p + Z * (0.91 + 0.08 * (col as f32 * 3.7).sin());
            m.rod(Oak, p, end, 0.121)?;
            m.rod(Cedar, end, end + Z * 0.018, 0.106)?;
        }
    }
    for z in [4.7, 6.08] {
        for x in [2.09, 4.45, 6.84] {
            let top = v(x, 0.93, z);
            m.rod(Oak, foot(top) - Y * 0.6, top, 0.135)?;
        }
    }
    for i in 0..17 {
        m.block(
            Cedar,
            v(1.86 + 0.31 * i as f32, 0.77, 5.39),
            v(0.302, 0.155, 1.78),
        )?;
    }
    let stone = geometry::icosphere(1.0, 1)?;
    let mut attributes = stone.attributes().clone();
    attributes.tex_coords_0 = Some(
        stone
            .positions()
            .iter()
            .map(|p| Vec2::new(p.x + p.z * 0.54, p.y + 0.12 * p.z))
            .collect(),
    );
    attributes.tangents = None;
    let rock = nara::asset::model::MeshAsset::new(
        stone
            .positions()
            .iter()
            .map(|p| {
                let jut = 1.0 + 0.13 * (p.x * 8.0 + p.z * 5.0).sin();
                v(p.x * jut, p.y.clamp(-0.71, 0.68) + p.x * 0.1, p.z * jut)
            })
            .collect(),
        stone.indices().iter().collect(),
        attributes,
    )?;
    // Broken terraces of river stone where the steep cut meets the drying yard.
    for row in 0..3 {
        for i in 0..14 {
            let a = i as f32 * 1.46 + row as f32 * 0.71;
            let x = 19.4 + a * 0.41 + row as f32 * 0.83;
            let z = -9.1 + a * 0.89;
            let p = v(x, terrain_height(x, z) - 0.24, z);
            m.add(
                Granite,
                &rock,
                p,
                Quat::from_rotation_y(a * 0.24),
                v(1.12, 1.03 + 0.46 * (3.1 * a).sin(), 1.34),
            )?;
        }
    }
    // Buttress roots disappear into the knoll beneath the procedural cherry trunk.
    let root = v(
        HERO_SAKURA_XZ.x,
        terrain_height(HERO_SAKURA_XZ.x, HERO_SAKURA_XZ.y),
        HERO_SAKURA_XZ.y,
    );
    for i in 0..9 {
        let turn = Quat::from_rotation_y(i as f32 * TAU / 9.0);
        let joint = root + turn * v(0.76, 0.23, 0.0);
        m.rod(Oak, root + v(0.17, 0.94, 0.0), joint, 0.225)?;
        m.rod(Oak, joint, foot(root + turn * v(1.82, 0.0, 0.26)), 0.14)?;
    }
    for i in 0..172 {
        let k = i as f32;
        let z = -36.0 + k * 0.45;
        let s = if i % 2 == 0 { 1.0 } else { -1.0 };
        let x = river_center_x(z) + s * (river_half_width(z) + 0.98 * (k * 17.07).sin());
        if (s > 0.0 && (-7.0..7.0).contains(&z)) || (z - BRIDGE_XZ.y).abs() < 2.3 {
            continue;
        }
        let radius = 0.19 + 0.86 * (0.5 + 0.5 * (k * 8.74).cos()).powi(3);
        let p = v(x, terrain_height(x, z) - 0.07, z);
        m.add(
            Granite,
            &rock,
            p,
            Quat::from_rotation_y(k * 3.1) * Quat::from_rotation_x(0.21 * (k * 3.7).cos()),
            v(1.23, 0.77, 0.96) * radius,
        )?;
    }
    for i in 0..7 {
        let x = -8.2 + i as f32 * 0.79;
        let z = 4.8 + (x * 1.7).cos() * 0.26;
        let h = terrain_height(x, z);
        let top = h.max(0.0) + 0.18;
        m.add(
            Granite,
            &rock,
            v(x, h - 0.16, z),
            Quat::from_rotation_y(x),
            v(0.56, (top - h + 0.16) / 0.68, 0.53),
        )?;
    }
    // A shallow cascade hides the upstream grade change. Leave the race open in the middle.
    for i in -7..=7 {
        if i == 1 || i == 2 {
            continue;
        }
        let z = -30.0 + 0.37 * (i as f32 * 2.8).sin();
        let x = river_center_x(z) + 0.64 * i as f32;
        let h = terrain_height(x, z);
        let p = v(x, h - 0.15, z);
        m.add(
            Granite,
            &rock,
            p,
            Quat::from_rotation_y(i as f32),
            v(0.62, (h.max(0.0) - h + 0.51) / 0.68, 0.86),
        )?;
    }
    Ok(())
}

pub fn spawn_architecture(world: &mut World, climate: &SeasonClimate) -> DemoResult<()> {
    let waterwheel_entity = world
        .spawn(Transform3d::from_translation(WATERWHEEL_HUB))
        .id();
    let mut rotor = Model::default();
    wheel(&mut rotor)?;
    rotor.finish(world, Some(waterwheel_entity))?;
    let mut m = Model::default();
    workshop(&mut m)?;
    flume(&mut m)?;
    bridge(&mut m)?;
    shed(&mut m)?;
    props(&mut m)?;
    let mut lanterns = [Entity::PLACEHOLDER; 8];
    for (i, &p) in LANTERN_ANCHORS.iter().enumerate() {
        lantern(&mut m, p, i)?;
        let color = Color::rgb(1.0, 0.405, 0.115);
        let radius = if i == 7 { 5.5 } else { 2.85 };
        lanterns[i] = world
            .spawn((
                Transform3d::from_translation(p),
                PointLight {
                    color,
                    range: radius * 1.86,
                    ..Default::default()
                },
                GiEmissiveProxy3d {
                    color,
                    shape: GiEmissiveProxyShape3d::Sphere {
                        radius: if i == 7 { 0.69 } else { 0.34 },
                    },
                    ..Default::default()
                },
                SurfaceAccumulationWarmSource3d {
                    radius,
                    ..Default::default()
                },
            ))
            .id();
    }
    m.finish(world, None)?;
    world.insert_resource(VillageArchitectureRig {
        waterwheel_entity,
        lanterns,
        lantern_intensity: climate.lantern_intensity,
    });
    illuminate(world, lanterns, climate);
    Ok(())
}
fn illuminate(world: &mut World, ids: [Entity; 8], climate: &SeasonClimate) {
    for (i, id) in ids.into_iter().enumerate() {
        let power = climate.lantern_intensity * if i == 7 { 1.35 } else { 0.46 };
        if let Some(mut light) = world.get_mut::<PointLight>(id)
            && light.intensity != power
        {
            light.intensity = power;
        }
        if let Some(mut gi) = world.get_mut::<GiEmissiveProxy3d>(id)
            && gi.intensity != power * 0.85
        {
            gi.intensity = power * 0.85;
        }
        if let Some(mut heat) = world.get_mut::<SurfaceAccumulationWarmSource3d>(id)
            && heat.melt_strength != (power * 0.09).min(1.0)
        {
            heat.melt_strength = (power * 0.09).min(1.0);
        }
    }
}
pub fn sync_architecture(world: &mut World, ctrl: &SeasonController, climate: &SeasonClimate) {
    let &VillageArchitectureRig {
        waterwheel_entity,
        lanterns,
        lantern_intensity,
    } = world.resource::<VillageArchitectureRig>();
    let rotation = Quat::from_rotation_x(ctrl.wheel_angle_rad);
    if let Some(mut transform) = world.get_mut::<Transform3d>(waterwheel_entity)
        && transform.rotation != rotation
    {
        transform.rotation = rotation;
    }
    if lantern_intensity != climate.lantern_intensity {
        illuminate(world, lanterns, climate);
        world
            .resource_mut::<VillageArchitectureRig>()
            .lantern_intensity = climate.lantern_intensity;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "world_tests.rs"]
mod tests;
