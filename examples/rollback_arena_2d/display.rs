//! All strokes, type, shield segments and plasma trails share a white quad.
use super::*;
use MultiMesh2dInstance as Quad;
use std::f32::consts::{PI, TAU};

const TEAM: [Color; 2] = [Color::rgb(0.015, 1.35, 2.3), Color::rgb(2.45, 0.075, 0.32)];
const GOLD: Color = Color::rgb(1.65, 0.51, 0.055);
const MINT: Color = Color::rgb(0.10, 1., 0.54);
const DIM: Color = Color::rgb(0.30, 0.46, 0.74);
const WHITE: Color = Color::rgb(0.85, 0.94, 1.);
const INK: Color = Color::rgb(0.004, 0.007, 0.024);
const ORIGIN: Vec2 = Vec2::new(0., 28.);
const SCALE: f32 = 49.;
const EDGE: Vec2 = Vec2::new(arena::LIMIT.x * SCALE, arena::LIMIT.y * SCALE);

#[derive(Default)]
pub struct Canvas(Vec<Quad>);
impl Canvas {
    fn rect(&mut self, p: Vec2, w: f32, h: f32, color: Color) {
        self.0.push(Quad {
            translation: p,
            scale: Vec2::new(w, h),
            color,
            ..Default::default()
        });
    }
    fn line(&mut self, a: Vec2, b: Vec2, width: f32, color: Color) {
        let d = b - a;
        self.0.push(Quad {
            translation: (a + b) * 0.5,
            rotation: d.to_angle(),
            scale: Vec2::new(d.length() + 0.4, width),
            color,
            ..Default::default()
        });
    }
    fn arc(&mut self, center: Vec2, r: f32, start: f32, sweep: f32, width: f32, color: Color) {
        let count = (sweep.abs() * r / 6.).ceil() as usize;
        let point = |i| center + r * Vec2::from_angle(start + sweep * i as f32 / count as f32);
        for i in 0..count {
            self.line(point(i), point(i + 1), width, color);
        }
    }
    fn text(&mut self, x: f32, y: f32, s: f32, color: Color, text: &str) {
        for (index, c) in text.chars().enumerate() {
            for (col, bits) in glyph(c).into_iter().enumerate() {
                for row in 0..7 {
                    if bits & (1 << row) != 0 {
                        let p = Vec2::new(
                            x + ((index * 6 + col) as f32 + 0.5) * s,
                            y + (3 - row) as f32 * s,
                        );
                        self.rect(p, s, s, color);
                    }
                }
            }
        }
    }
    fn skyline(&mut self) {
        let mut seed = 173u32;
        let mut rand = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as f32 / 16777216.
        };
        for i in 0..466 {
            let y = i as f32 - 233.;
            let fade = (1. - (y + 31.).abs() / 265.).max(0.).powi(3);
            self.rect(
                ORIGIN + Vec2::Y * y,
                1176.,
                1.,
                Color::rgb(
                    0.009 + 0.15 * fade,
                    0.009 + 0.016 * fade,
                    0.053 + 0.22 * fade,
                ),
            );
        }
        for _ in 0..520 {
            let p = ORIGIN + (Vec2::new(rand(), rand()) * 2. - Vec2::ONE) * EDGE;
            let s = 1. + rand().powi(8) * 2.;
            self.rect(p, s, s, DIM.with_alpha(rand()));
        }
        for i in -116i32..116 {
            let y = i as f32;
            if y > 10. || i.rem_euclid(15) > ((10. - y) * 0.064) as i32 {
                let w = (116. * 116. - y * y).sqrt();
                self.rect(
                    Vec2::new(0., 70. + y),
                    w * 2.,
                    1.,
                    Color::rgb(0.72, 0.035 + (y + 116.) * 0.0015, 0.17),
                );
            }
        }
        for layer in 0..3 {
            for i in -29..=29 {
                let x = i as f32 * 20.;
                let h = 15.
                    + (0.2 + 0.8 * (x / 580.).abs()) * (32. + rand().powi(2) * 157.)
                        / (1. + layer as f32 * 0.48);
                let color = [
                    Color::rgb(0.057, 0.026, 0.158),
                    Color::rgb(0.018, 0.014, 0.082),
                    INK,
                ][layer];
                let roof = h - 28.;
                let w = 16. + rand() * 11.;
                self.rect(Vec2::new(x, roof - h / 2.), w, h, color);
                self.rect(Vec2::new(x, roof + 3.), w * 0.55, 8., color);
                self.rect(Vec2::new(x, roof + 10.), 1., 21., color);
                self.rect(Vec2::new(x, roof + 20.), 2., 2., TEAM[1].with_alpha(0.6));
                for j in 0..(h / 7.) as i32 {
                    if rand() > 0.43 {
                        self.rect(
                            Vec2::new(x, roof - 7. * j as f32),
                            w * 0.52,
                            1.3,
                            TEAM[(i > 0) as usize].with_alpha(rand() * 0.35),
                        );
                    }
                }
            }
        }
        self.rect(
            Vec2::new(0., -117.),
            1176.,
            178.,
            Color::rgb(0.012, 0.008, 0.062),
        );
        let grid = Color::rgb(0.12, 0.045, 0.33);
        for i in -26..=26 {
            let x = i as f32 * 22.;
            let factor = (588. / x.abs()).min(4.);
            self.line(
                Vec2::new(x, -28.),
                Vec2::new(x * factor, -28. - 59. * (factor - 1.)),
                1.4,
                grid,
            );
        }
        for i in 0..=12 {
            self.rect(
                Vec2::new(0., -28. - (i * i) as f32 * 1.22),
                1176.,
                1.3,
                grid,
            );
        }
        for (i, color) in TEAM.into_iter().enumerate() {
            let sign = i as f32 * 2. - 1.;
            self.rect(ORIGIN + Vec2::X * sign * 589., 3., 468., color);
            for side in [-1., 1.] {
                let p = ORIGIN + Vec2::new(sign * 294., side * 234.);
                self.rect(p, 588., 3., color);
                self.rect(p + Vec2::new(sign * 245., side * 7.), 94., 4., color);
                for j in 0..13 {
                    self.rect(
                        p + Vec2::new(sign * (j as f32 * 39. - 274.), side * 7.),
                        14.,
                        2.,
                        color.with_alpha(0.5),
                    );
                }
            }
            for j in -10..=10 {
                self.rect(
                    ORIGIN + Vec2::new(598. * sign, j as f32 * 21.),
                    if j % 5 == 0 { 11. } else { 5. },
                    2.,
                    color,
                );
            }
        }
    }

    fn ship(&mut self, center: Vec2, angle: f32, seat: usize, time: f32, age: f32) {
        let color = TEAM[seat];
        let dir = Vec2::from_angle(angle);
        let point = |x, y| center + dir.rotate(Vec2::new(x, y));
        for k in 0..6 {
            let spin = k as f32 * TAU / 6. + time * (1. - seat as f32 * 2.);
            self.arc(center, 44., spin, 0.88, 4., color);
            self.arc(center, 50., spin + 0.4, 0.35, 1.5, WHITE);
        }
        for side in [-1., 1.] {
            let tip = point(-23., side * 23.);
            self.line(tip, point(20., side * 5.), 10., INK);
            self.line(tip, point(20., side * 5.), 6., color);
            self.line(point(-23., side * 18.), point(-8., side * 6.), 5., WHITE);
            self.line(
                point(-18., side * 12.),
                point(-49. - (time * 32.).sin() * 9., side * 12.),
                5.,
                color,
            );
            self.line(point(-20., side * 12.), point(-35., side * 12.), 2., WHITE);
            self.line(point(-22., side * 8.), point(16., side * 8.), 4., INK);
        }
        self.line(point(-22., 0.), point(32., 0.), 15., INK);
        self.line(point(-15., 0.), point(34., 0.), 9., WHITE);
        self.line(point(-10., 0.), point(10., 0.), 7., color);
        if age < 23. {
            let fade = 1. - age / 23.;
            self.arc(
                center,
                45. + age * 2.,
                0.,
                TAU,
                4. * fade,
                WHITE.with_alpha(fade),
            );
            for j in 0..32 {
                let ray = Vec2::from_angle(j as f32 * 2.4);
                let p = center + ray * (35. + age * (1. + (j % 6) as f32));
                self.line(
                    p,
                    p + ray * fade * 18.,
                    2.5,
                    if j % 2 == 0 { GOLD } else { WHITE },
                );
            }
        }
    }

    fn hud(&mut self, duel: &Match) {
        let game = duel.game();
        for (i, color) in TEAM.into_iter().enumerate() {
            let x = if i == 0 { -590. } else { 340. };
            self.text(x, 321., 3., color, ["PEER A", "PEER B"][i]);
            self.text(
                x + 128.,
                321.,
                5.,
                WHITE,
                &format!("{:02}", duel.delivered[i]),
            );
            self.text(
                x,
                289.,
                2.,
                DIM,
                if i == 0 { "LOCKSTEP" } else { "PREDICTION" },
            );
            self.text(
                x + 128.,
                289.,
                2.,
                MINT,
                &format!(
                    "{:08X}",
                    u32::from_be_bytes(duel.digests[i][..4].try_into().unwrap())
                ),
            );
        }
        self.text(-222., 321., 5., WHITE, "ROLLBACK ARENA");
        self.text(
            -137.,
            287.,
            2.,
            MINT,
            &format!("100% MATCH / TICK {:05}", duel.confirmed),
        );
        let lag = if duel.lag_ms == 0 { MINT } else { GOLD };
        self.text(
            -588.,
            -244.,
            2.,
            lag,
            &format!("JITTER {:03} MS", duel.lag_ms),
        );
        self.text(
            -355.,
            -244.,
            2.,
            WHITE,
            &format!("REWINDS {:04}", duel.rewinds),
        );
        self.text(
            -105.,
            -244.,
            2.,
            DIM,
            &format!("CHANGED<T> {} = {}", duel.reference().changed, game.changed),
        );
        self.text(
            189.,
            -244.,
            2.,
            MINT,
            &format!("1 SFX / HIT    DUPLICATES {}", duel.duplicates),
        );
        let x = |ago: u64| 582. - ago as f32 * 14.;
        for ago in 0..84 {
            let predicted = ago < game.tick - duel.confirmed;
            let y = if ago % 6 == 0 { 18. } else { 10. };
            self.rect(
                Vec2::new(x(ago), -305.),
                10.,
                y,
                if predicted { GOLD } else { TEAM[0] },
            );
        }
        let mut next_end = game.tick;
        for &(start, end) in duel.arcs.iter().rev() {
            if start + 83 < game.tick || end > next_end {
                continue;
            }
            next_end = end.saturating_sub(9);
            let a = x(game.tick - start);
            let b = x(game.tick - end);
            let point = |i: f32| Vec2::new(a + (b - a) * i, -294. + 26. * (i * PI).sin());
            for i in 0..14 {
                self.line(point(i as f32 / 14.), point((i + 1) as f32 / 14.), 2., GOLD);
            }
            self.line(point(0.), point(0.) + Vec2::new(12., 0.), 3., GOLD);
            self.line(point(0.), point(0.) + Vec2::new(2., 11.), 3., GOLD);
        }
        self.text(-588., -337., 2., TEAM[0], "CONFIRMED");
        self.text(-425., -337., 2., GOLD, "PREDICTED");
        self.text(
            46.,
            -337.,
            2.,
            DIM,
            "WASD MOVE   SPACE FIRE   J LATENCY   L STORM",
        );
    }
}

pub fn install(world: &mut World) -> DemoResult {
    let mut city = Canvas::default();
    city.skyline();
    let batch = |quads| -> DemoResult<MultiMesh2d> {
        Ok(MultiMesh2d::default()
            .with_instances(MultiMesh2dInstances::new(quads)?)
            .with_size(Vec2::ONE)
            .with_lit(false))
    };
    world.spawn(batch(city.0)?);
    world.spawn((
        Foreground,
        batch(vec![Quad::default(); 8192])?.with_layer(2),
    ));
    Ok(())
}
#[derive(Component)]
pub struct Foreground;

pub fn draw(
    duel: NonSend<Match>,
    mut mesh: Single<&mut MultiMesh2d, With<Foreground>>,
    mut canvas: Local<Canvas>,
) -> SystemResult {
    let game = duel.game();
    canvas.0.clear();
    for p in &game.pulses {
        let center = ORIGIN + p.pos * SCALE;
        let dir = p.velocity.normalize_or_zero();
        let color = TEAM[p.seat];
        for i in 0..8 {
            let tip = center - dir * i as f32 * 6.;
            let fade = 1. - i as f32 / 8.;
            canvas.line(
                tip,
                tip - dir * 7.,
                fade * 10.,
                color.with_alpha(fade * 0.85),
            );
        }
        canvas.line(center + dir * 3., center - dir * 14., 4., WHITE);
    }
    for seat in 0..2 {
        let pos = game.ships[seat];
        let angle = (game.ships[1 - seat] - pos).to_angle();
        let age = game.hit_at[seat].map_or(100., |at| (game.tick - at) as f32);
        canvas.ship(
            ORIGIN + pos * SCALE,
            angle,
            seat,
            game.tick as f32 / 60.,
            age,
        );
    }
    // Keep sparks and ricochet trails inside the illuminated rail, even at a corner.
    canvas.rect(Vec2::new(0., 316.), 1280., 90., INK);
    canvas.rect(Vec2::new(0., -288.), 1280., 146., INK);
    for side in [-1., 1.] {
        canvas.rect(Vec2::new(side * 623., 28.), 36., 486., INK);
    }
    canvas.hud(&duel);
    mesh.instances.set_range(0, &canvas.0)?;
    mesh.visible_count = Some(canvas.0.len() as u32);
    Ok(())
}

// Five columns, low bit at the top.
fn glyph(c: char) -> [u8; 5] {
    match c {
        'A' => [126, 9, 9, 9, 126],
        'B' => [127, 73, 73, 73, 54],
        'C' => [62, 65, 65, 65, 34],
        'D' => [127, 65, 65, 34, 28],
        'E' => [127, 73, 73, 73, 65],
        'F' => [127, 9, 9, 9, 1],
        'G' => [62, 65, 73, 73, 122],
        'H' => [127, 8, 8, 8, 127],
        'I' => [65, 65, 127, 65, 65],
        'J' => [32, 64, 65, 63, 1],
        'K' => [127, 8, 20, 34, 65],
        'L' => [127, 64, 64, 64, 64],
        'M' => [127, 2, 12, 2, 127],
        'N' => [127, 4, 8, 16, 127],
        'O' => [62, 65, 65, 65, 62],
        'P' => [127, 9, 9, 9, 6],
        'Q' => [62, 65, 81, 33, 94],
        'R' => [127, 9, 25, 41, 70],
        'S' => [38, 73, 73, 73, 50],
        'T' => [1, 1, 127, 1, 1],
        'U' => [63, 64, 64, 64, 63],
        'V' => [31, 32, 64, 32, 31],
        'W' => [127, 32, 24, 32, 127],
        'X' => [99, 20, 8, 20, 99],
        'Y' => [3, 4, 120, 4, 3],
        'Z' => [97, 81, 73, 69, 67],
        '0' => [62, 81, 73, 69, 62],
        '1' => [0, 66, 127, 64, 0],
        '2' => [98, 81, 73, 73, 70],
        '3' => [34, 65, 73, 73, 54],
        '4' => [24, 20, 18, 127, 16],
        '5' => [39, 69, 69, 69, 57],
        '6' => [62, 73, 73, 73, 48],
        '7' => [1, 113, 9, 5, 3],
        '8' => [54, 73, 73, 73, 54],
        '9' => [6, 73, 73, 73, 62],
        '%' => [99, 19, 8, 100, 99],
        '/' => [32, 16, 8, 4, 2],
        '<' => [8, 20, 34, 65, 0],
        '>' => [0, 65, 34, 20, 8],
        '=' => [20; 5],
        _ => [0; 5],
    }
}
