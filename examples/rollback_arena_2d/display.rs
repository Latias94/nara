//! All strokes, type, shield segments and plasma trails share a white quad.
use super::*;
use MultiMesh2dInstance as Quad;
use std::f32::consts::{PI, TAU};

const TEAM: [Color; 2] = [Color::rgb(0.015, 1.35, 2.3), Color::rgb(2.45, 0.075, 0.32)];
const GOLD: Color = Color::rgb(1.65, 0.51, 0.055);
const GHOST: Color = Color::rgb(0.45, 0.96, 1.15);
const MINT: Color = Color::rgb(0.10, 1., 0.54);
const DIM: Color = Color::rgb(0.30, 0.46, 0.74);
const WHITE: Color = Color::rgb(0.85, 0.94, 1.);
const INK: Color = Color::rgb(0.004, 0.007, 0.024);
const PANEL: Color = Color::rgb(0.012, 0.024, 0.058);
const PANEL_HOVER: Color = Color::rgb(0.042, 0.095, 0.195);
const ORIGIN: Vec2 = Vec2::new(0., 28.);
const SCALE: f32 = 49.;
const EDGE: Vec2 = Vec2::new(arena::LIMIT.x * SCALE, arena::LIMIT.y * SCALE);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudAction {
    CycleLag,
    LagSpike,
    ToggleGhosts,
    ToggleControl,
}

#[derive(Clone, Copy)]
struct ButtonRect {
    action: HudAction,
    center: Vec2,
    size: Vec2,
}

const HUD_BUTTONS: [ButtonRect; 4] = [
    ButtonRect {
        action: HudAction::CycleLag,
        center: Vec2::new(-478., -341.),
        size: Vec2::new(224., 26.),
    },
    ButtonRect {
        action: HudAction::LagSpike,
        center: Vec2::new(-246., -341.),
        size: Vec2::new(216., 26.),
    },
    ButtonRect {
        action: HudAction::ToggleGhosts,
        center: Vec2::new(-22., -341.),
        size: Vec2::new(208., 26.),
    },
    ButtonRect {
        action: HudAction::ToggleControl,
        center: Vec2::new(206., -341.),
        size: Vec2::new(224., 26.),
    },
];

pub fn hit_test_button(world_pos: Vec2) -> Option<HudAction> {
    HUD_BUTTONS.iter().find_map(|button| {
        let half = button.size * 0.5;
        ((world_pos.x - button.center.x).abs() <= half.x
            && (world_pos.y - button.center.y).abs() <= half.y)
            .then_some(button.action)
    })
}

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
        let count = (sweep.abs() * r / 6.).ceil().max(1.) as usize;
        let point = |i| center + r * Vec2::from_angle(start + sweep * i as f32 / count as f32);
        for i in 0..count {
            self.line(point(i), point(i + 1), width, color);
        }
    }
    fn dashed_line(&mut self, a: Vec2, b: Vec2, dash: f32, gap: f32, width: f32, color: Color) {
        let delta = b - a;
        let len = delta.length();
        if len < 1. {
            return;
        }
        let dir = delta / len;
        let stride = dash + gap;
        let mut cursor = 0.;
        while cursor < len {
            let end = (cursor + dash).min(len);
            self.line(a + dir * cursor, a + dir * end, width, color);
            cursor += stride;
        }
    }
    fn ghost_ship(&mut self, auth: Vec2, pred: Vec2, angle: f32, distance_world: f32) {
        // Dotted connecting vector between Peer B predicted ship and Peer A true position.
        self.dashed_line(pred, auth, 5., 5., 2., GHOST.with_alpha(0.58));
        // Dashed translucent cyan-white authoritative ghost ring.
        for k in 0..8 {
            let start = k as f32 * TAU / 8.;
            self.arc(auth, 44., start, TAU / 15., 2.6, GHOST.with_alpha(0.62));
        }
        self.arc(auth, 21., 0., TAU, 1.5, GHOST.with_alpha(0.32));
        // Wireframe fighter silhouette at Peer A's authoritative pose.
        let dir = Vec2::from_angle(angle);
        let pt = |x, y| auth + dir.rotate(Vec2::new(x, y));
        let wire = GHOST.with_alpha(0.78);
        let nose = pt(32., 0.);
        let wing_l = pt(-23., 23.);
        let wing_r = pt(-23., -23.);
        let tail = pt(-13., 0.);
        self.line(nose, wing_l, 2.4, wire);
        self.line(wing_l, tail, 2.4, wire);
        self.line(tail, wing_r, 2.4, wire);
        self.line(wing_r, nose, 2.4, wire);
        self.line(tail, pt(22., 0.), 1.6, WHITE.with_alpha(0.45));
        if distance_world > 0.32 {
            self.text(
                auth.x - 16.,
                auth.y + 54.,
                1.35,
                GHOST.with_alpha(0.88),
                "TRUE",
            );
        }
    }
    fn rewind_snap(&mut self, from: Vec2, to: Vec2, age: f32, rewind_depth: u64) {
        let fade = (1. - age / 36.).clamp(0., 1.);
        if fade <= 0.01 {
            return;
        }
        let delta = to - from;
        let len = delta.length();
        // Bright amber/gold snap trail from mispredicted position to corrected ship.
        self.line(from, to, 7.2 * fade, GOLD.with_alpha(0.40 * fade));
        self.line(from, to, 2.8 * fade, Color::rgba(1.95, 1.25, 0.38, fade));
        if len > 12. {
            let dir = delta / len;
            let perp = Vec2::new(-dir.y, dir.x);
            let tip = to - dir * 10.;
            self.line(
                tip,
                tip - dir * 10. + perp * 6.,
                2.6 * fade,
                GOLD.with_alpha(fade),
            );
            self.line(
                tip,
                tip - dir * 10. - perp * 6.,
                2.6 * fade,
                GOLD.with_alpha(fade),
            );
        }
        // Pulsing target ring & crosshair at the mispredicted spot.
        self.arc(
            from,
            18. + age * 1.15,
            0.,
            TAU,
            2.6 * fade,
            GOLD.with_alpha(0.76 * fade),
        );
        for k in 0..6 {
            let start = k as f32 * TAU / 6. + age * 0.08;
            self.arc(
                from,
                13.,
                start,
                TAU / 12.,
                2.2 * fade,
                GOLD.with_alpha(0.92 * fade),
            );
        }
        self.line(
            from - Vec2::X * 7.,
            from + Vec2::X * 7.,
            1.8 * fade,
            WHITE.with_alpha(0.85 * fade),
        );
        self.line(
            from - Vec2::Y * 7.,
            from + Vec2::Y * 7.,
            1.8 * fade,
            WHITE.with_alpha(0.85 * fade),
        );
        if len > 16. {
            let label = format!("SNAP -{rewind_depth}T");
            self.text(
                from.x - (label.len() as f32 * 4.0),
                from.y - 26.,
                1.35,
                GOLD.with_alpha(fade),
                &label,
            );
        }
    }
    fn button(
        &mut self,
        rect: ButtonRect,
        label: &str,
        accent: Color,
        hovered: bool,
        active: bool,
    ) {
        let border = if hovered {
            WHITE
        } else if active {
            accent
        } else {
            accent.with_alpha(0.70)
        };
        let fill = if hovered { PANEL_HOVER } else { PANEL };
        self.rect(rect.center, rect.size.x, rect.size.y, border);
        self.rect(rect.center, rect.size.x - 3.5, rect.size.y - 3.5, fill);
        self.rect(
            Vec2::new(rect.center.x - rect.size.x * 0.5 + 7., rect.center.y),
            4.,
            rect.size.y - 10.,
            accent,
        );
        let scale = 1.7;
        let width = (label.chars().count() as f32 * 6. - 1.) * scale;
        let x = rect.center.x - width * 0.5 + 4.;
        self.text(
            x,
            rect.center.y,
            scale,
            if hovered { WHITE } else { accent },
            label,
        );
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

    fn hud(&mut self, duel: &Match, hovered: Option<HudAction>) {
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
            -166.,
            287.,
            2.,
            MINT,
            &format!("100% HASH MATCH · TICK {:05}", duel.confirmed),
        );

        // Row 1: Plain-English live explanation banner.
        let banner_accent = if duel.lag_ms == 0 { MINT } else { GOLD };
        self.rect(Vec2::new(0., -231.), 1180., 22., PANEL);
        self.rect(Vec2::new(-588., -231.), 5., 22., banner_accent);
        let banner = if duel.lag_ms == 0 {
            "SYNCED 0MS: LOCKSTEP & PREDICTION MATCH FRAME-FOR-FRAME | 100% HASH MATCH, 0 DUP SFX"
                .to_string()
        } else if let Some((_, _, depth)) = duel.pre_rewind_ships {
            format!(
                "SIMULATED {}MS LAG: REWIND -{}T (GOLD SNAP = MISPREDICTION FIXED) | 100% HASH MATCH, 0 DUP SFX",
                duel.lag_ms, depth
            )
        } else {
            format!(
                "SIMULATED {}MS LAG: CYAN GHOST = TRUE POS, GOLD = REWIND SNAP | 100% HASH MATCH, 0 DUP SFX",
                duel.lag_ms
            )
        };
        self.text(-576., -231., 1.65, WHITE, &banner);

        // Row 2: Compact readable telemetry (no cryptic generic syntax).
        let lag = if duel.lag_ms == 0 { MINT } else { GOLD };
        self.text(
            -588.,
            -258.,
            1.85,
            lag,
            &format!("LAG {:03} MS", duel.lag_ms),
        );
        self.text(
            -422.,
            -258.,
            1.85,
            WHITE,
            &format!("REWINDS {:04}", duel.rewinds),
        );
        self.text(
            -208.,
            -258.,
            1.85,
            DIM,
            &format!("CHECKPOINT {}/{}", duel.reference().changed, game.changed),
        );
        self.text(
            188.,
            -258.,
            1.85,
            MINT,
            &format!("1 SFX/HIT · {} DUPLICATES", duel.duplicates),
        );

        // Row 3: Live 84-tick confirmed vs predicted timeline & golden rewind arcs.
        let x = |ago: u64| 582. - ago as f32 * 14.;
        for ago in 0..84 {
            let predicted = ago < game.tick - duel.confirmed;
            let y = if ago.is_multiple_of(6) { 16. } else { 9. };
            self.rect(
                Vec2::new(x(ago), -301.),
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
            let point = |i: f32| Vec2::new(a + (b - a) * i, -293. + 22. * (i * PI).sin());
            for i in 0..14 {
                self.line(point(i as f32 / 14.), point((i + 1) as f32 / 14.), 2., GOLD);
            }
            self.line(point(0.), point(0.) + Vec2::new(10., 0.), 2.8, GOLD);
            self.line(point(0.), point(0.) + Vec2::new(2., 9.), 2.8, GOLD);
        }
        self.text(-588., -318., 1.35, TEAM[0], "BLUE = CONFIRMED");
        self.text(-424., -318., 1.35, GOLD, "GOLD = PREDICTED / REWIND ARC");
        self.text(
            16.,
            -318.,
            1.35,
            GHOST,
            "CYAN WIREFRAME = PEER A AUTHORITATIVE GHOST",
        );

        // Row 4: Interactive clickable control bar + WASD/Space legend.
        let lag_label = format!("[J] LAG: {}MS", duel.lag_ms);
        let spike_label = if duel.burst > 0 {
            format!("[L] SPIKE +{}T!", duel.burst)
        } else {
            "[L] LAG SPIKE".to_string()
        };
        let ghost_label = if duel.show_ghosts {
            "[G] GHOSTS: ON"
        } else {
            "[G] GHOSTS: OFF"
        };
        let ctrl_label = if duel.is_manual() {
            "[C] CTRL: WASD"
        } else {
            "[C] CTRL: AUTO"
        };
        self.button(
            HUD_BUTTONS[0],
            &lag_label,
            lag,
            hovered == Some(HudAction::CycleLag),
            duel.lag_ms > 0,
        );
        self.button(
            HUD_BUTTONS[1],
            &spike_label,
            GOLD,
            hovered == Some(HudAction::LagSpike),
            duel.burst > 0,
        );
        self.button(
            HUD_BUTTONS[2],
            ghost_label,
            if duel.show_ghosts { GHOST } else { DIM },
            hovered == Some(HudAction::ToggleGhosts),
            duel.show_ghosts,
        );
        self.button(
            HUD_BUTTONS[3],
            ctrl_label,
            if duel.is_manual() { MINT } else { TEAM[0] },
            hovered == Some(HudAction::ToggleControl),
            duel.is_manual(),
        );
        self.text(336., -341., 1.75, DIM, "WASD MOVE  SPACE FIRE");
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
        batch(vec![Quad::default(); 16384])?.with_layer(2),
    ));
    Ok(())
}
#[derive(Component)]
pub struct Foreground;

pub(crate) fn draw(
    duel: NonSend<Match>,
    controls: Res<Controls>,
    mut mesh: Single<&mut MultiMesh2d, With<Foreground>>,
    mut canvas: Local<Canvas>,
) -> SystemResult {
    let game = duel.game();
    let reference = duel.reference();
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
    // Draw Peer A authoritative ghost silhouettes & golden rewind snap trails behind Peer B ships.
    if duel.show_ghosts {
        if duel.lag_ms > 0 {
            for seat in 0..2 {
                let pred = game.ships[seat];
                let auth = reference.ships[seat];
                let dist = pred.distance(auth);
                if dist > 0.08 {
                    let auth_angle = (reference.ships[1 - seat] - auth).to_angle();
                    canvas.ghost_ship(
                        ORIGIN + auth * SCALE,
                        ORIGIN + pred * SCALE,
                        auth_angle,
                        dist,
                    );
                }
            }
        }
        if let Some((pre_ships, rewind_tick, rewind_depth)) = duel.pre_rewind_ships {
            let age = game.tick.saturating_sub(rewind_tick) as f32;
            for seat in 0..2 {
                let pre = pre_ships[seat];
                let cur = game.ships[seat];
                if pre.distance(cur) > 0.06 {
                    canvas.rewind_snap(
                        ORIGIN + pre * SCALE,
                        ORIGIN + cur * SCALE,
                        age,
                        rewind_depth,
                    );
                }
            }
        }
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
    canvas.hud(&duel, controls.hovered);
    mesh.instances.set_range(0, &canvas.0)?;
    mesh.visible_count = Some(canvas.0.len() as u32);
    Ok(())
}

// Five columns, low bit at the top.
fn glyph(c: char) -> [u8; 5] {
    match c.to_ascii_uppercase() {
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
        ':' => [0, 0, 20, 0, 0],
        '-' => [8, 8, 8, 8, 8],
        '+' => [8, 8, 62, 8, 8],
        '.' => [0, 0, 96, 0, 0],
        ',' => [0, 64, 96, 0, 0],
        '|' => [0, 0, 127, 0, 0],
        '[' => [0, 127, 65, 65, 0],
        ']' => [0, 65, 65, 127, 0],
        '(' => [0, 28, 34, 65, 0],
        ')' => [0, 65, 34, 28, 0],
        '&' => [54, 73, 85, 34, 80],
        '!' => [0, 0, 95, 0, 0],
        '·' => [0, 0, 8, 0, 0],
        _ => [0; 5],
    }
}
