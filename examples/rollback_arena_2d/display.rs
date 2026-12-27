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

const LEFT: Vec2 = Vec2::new(-306., 14.);
const RIGHT: Vec2 = Vec2::new(306., 14.);
const STROKE: Color = Color::rgb(0.052, 0.095, 0.18);
const CAPACITY: usize = 24576;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudAction {
    NoLag,
    AddLag,
    Turn,
    Slow,
    Reset,
    ToggleControl,
    Diagnostics,
    CycleLag,
    LagSpike,
    ToggleGhosts,
}
use HudAction::*;

#[derive(Clone, Copy)]
struct ButtonRect {
    action: HudAction,
    center: Vec2,
    width: f32,
}
impl ButtonRect {
    const fn new(action: HudAction, x: f32, y: f32, width: f32) -> Self {
        Self {
            action,
            center: Vec2::new(x, y),
            width,
        }
    }
    fn height(self) -> f32 {
        if self.center.y > 200. { 48. } else { 36. }
    }
}
const BUTTONS: [ButtonRect; 7] = [
    ButtonRect::new(NoLag, -460., 218., 280.),
    ButtonRect::new(AddLag, -160., 218., 292.),
    ButtonRect::new(Turn, 150., 218., 304.),
    ButtonRect::new(Slow, 458., 218., 284.),
    ButtonRect::new(Reset, -535., -307., 130.),
    ButtonRect::new(ToggleControl, -334., -307., 244.),
    ButtonRect::new(Diagnostics, 464., -307., 272.),
];
const ADVANCED: [ButtonRect; 3] = [
    ButtonRect::new(CycleLag, 112., -82., 180.),
    ButtonRect::new(LagSpike, 306., -82., 184.),
    ButtonRect::new(ToggleGhosts, 500., -82., 180.),
];
fn buttons(diagnostics: bool) -> impl Iterator<Item = ButtonRect> {
    BUTTONS
        .into_iter()
        .chain(ADVANCED.into_iter().filter(move |_| diagnostics))
}
pub fn hit_test_button(pos: Vec2, diagnostics: bool) -> Option<HudAction> {
    buttons(diagnostics).find_map(|button| {
        let d = (pos - button.center).abs();
        (d.x <= button.width * 0.5 && d.y <= button.height() * 0.5).then_some(button.action)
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
    fn ghost(&mut self, center: Vec2, target: Vec2, color: Color) {
        self.dashed_line(center, target, 4., 5., 3., color);
        for k in 0..8 {
            self.arc(center, 38., k as f32 * TAU / 8., TAU / 14., 3., color);
        }
        for side in [-1., 1.] {
            let wing = center + Vec2::new(19., 19. * side);
            self.line(wing, center - Vec2::X * 26., 2.6, color);
            self.line(wing, center + Vec2::X * 8., 2.6, color);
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
        let p = rect.center;
        let h = rect.height();
        let border = if hovered {
            WHITE
        } else if active {
            accent
        } else {
            STROKE
        };
        self.rect(p, rect.width, h, border);
        self.rect(
            p,
            rect.width - 4.,
            h - 4.,
            if hovered {
                PANEL_HOVER
            } else if active {
                accent
            } else {
                PANEL
            },
        );
        let color = if hovered {
            WHITE
        } else if active {
            INK
        } else {
            accent
        };
        let scale = if h > 40. { 2. } else { 1.8 };
        let scale = f32::min(scale, (rect.width - 24.) / (label.len() as f32 * 6.));
        self.centered(p.x, p.y, scale, color, label);
    }
    fn centered(&mut self, x: f32, y: f32, s: f32, color: Color, label: &str) {
        self.text(
            x - (label.chars().count() as f32 * 6. - 1.) * s * 0.5,
            y,
            s,
            color,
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

    fn place(&mut self, start: usize, center: Vec2) {
        for quad in &mut self.0[start..] {
            quad.translation = center + (quad.translation - ORIGIN) * 0.5;
            quad.scale *= 0.5;
        }
    }

    fn arena(&mut self, center: Vec2, game: &arena::Combat, prediction: Option<&Match>) {
        let start = self.0.len();
        let project = |p: Vec2| ORIGIN + p * SCALE;
        for p in &game.pulses {
            let pos = project(p.pos);
            let dir = p.velocity.normalize_or_zero();
            for i in 0..6 {
                let tip = pos - dir * i as f32 * 6.;
                let fade = 1. - i as f32 / 6.;
                self.line(
                    tip,
                    tip - dir * 7.,
                    fade * 10.,
                    TEAM[p.seat].with_alpha(fade),
                );
            }
            self.line(pos + dir * 3., pos - dir * 14., 4., WHITE);
        }
        if let Some(duel) = prediction.filter(|d| d.show_ghosts) {
            let predicted = project(game.ship_position(1));
            let actual = project(duel.reference().ship_position(1));
            if predicted.distance(actual) > 8. {
                self.ghost(actual, predicted, GHOST.with_alpha(0.85));
            }
            if let Some(c) = duel.correction {
                let age = (game.tick - c.received) as f32;
                let fade = 1. - age / 32.;
                if fade > 0. && c.before.distance(c.after) > 0.08 {
                    self.ghost(project(c.before), project(c.after), GOLD.with_alpha(fade));
                    self.arc(
                        project(c.after),
                        57. + age,
                        0.,
                        TAU,
                        5.,
                        GOLD.with_alpha(fade),
                    );
                }
            }
        }
        for seat in 0..2 {
            let pos = game.ship_position(seat);
            let angle = (game.ship_position(1 - seat) - pos).to_angle();
            let age = game.hit_at[seat].map_or(100., |at| (game.tick - at) as f32);
            self.ship(project(pos), angle, seat, game.tick as f32 / 60., age);
        }
        // Keep particles inside their own frame even when a hit lands at the rail.
        // Preserve painter order so engine plumes never cover the cockpit.
        self.0
            .extract_if(start.., |q| {
                (q.translation - ORIGIN).abs().cmpgt(EDGE).any()
            })
            .for_each(drop);
        self.place(start, center);
    }

    fn diagnostics(&mut self, duel: &Match) {
        let tick = duel.game().tick;
        self.rect(RIGHT, 588., 234., PANEL);
        self.text(28., 108., 1.8, DIM, "CONFIRMED HASHES");
        if duel.confirmed > 0 {
            for (i, digest) in duel.digests.iter().enumerate() {
                let hash = u32::from_be_bytes(digest[..4].try_into().unwrap());
                self.text(
                    245. + i as f32 * 180.,
                    108.,
                    2.,
                    if duel.desynced() { TEAM[1] } else { MINT },
                    &format!("{hash:08X}"),
                );
            }
        } else {
            self.text(245., 108., 1.8, DIM, "WAITING FOR CONFIRMATION");
        }
        let replay = duel.last_replay.map_or_else(
            || "NO REPLAY YET".to_string(),
            |(from, end)| format!("CHECKPOINT {}   REPLAY {}-{}", from - 1, from, end),
        );
        self.text(28., 77., 1.8, WHITE, &replay);
        self.text(
            28.,
            48.,
            1.7,
            DIM,
            &format!(
                "CHANGED PILOTS {} / {}    CONFIRMED SFX {}",
                duel.reference().changed,
                duel.game().changed,
                duel.delivered.iter().sum::<u64>()
            ),
        );
        let x = |ago: u64| 580. - ago as f32 * 9.;
        for ago in 0..tick.min(62) {
            let color = if tick - ago > duel.confirmed {
                GOLD
            } else {
                TEAM[0]
            };
            self.rect(
                Vec2::new(x(ago), -14.),
                6.,
                if ago % 6 == 0 { 16. } else { 9. },
                color,
            );
        }
        for &(start, end) in &duel.arcs {
            if tick - start >= 62 {
                continue;
            }
            let a = x(tick - start);
            let b = x(tick - end);
            let point = |i: f32| Vec2::new(a + (b - a) * i, -4. + 28. * (i * PI).sin());
            for i in 0..14 {
                self.line(point(i as f32 / 14.), point((i + 1) as f32 / 14.), 2., GOLD);
            }
            self.line(point(0.), point(0.) + Vec2::new(10., 2.), 2., GOLD);
        }
        self.text(28., -41., 1.7, TEAM[0], "CONFIRMED");
        self.text(180., -41., 1.7, GOLD, "PREDICTED / REWIND ARC");
        self.text(450., -41., 1.7, DIM, &format!("TICK {tick}"));
    }

    fn metrics(&mut self, duel: &Match) {
        let n = duel.confirmed;
        let k = duel.in_flight();
        let ms = (k as f64 * FixedTime::DEFAULT_TIMESTEP.as_secs_f64() * 1000.).round() as u64;
        let good = if n == 0 {
            DIM
        } else if duel.desynced() {
            TEAM[1]
        } else {
            MINT
        };
        self.rect(Vec2::new(0., -222.), 1200., 88., PANEL);
        let values = [
            (
                "CONFIRMED FRAMES",
                if n == 0 {
                    "WAITING".into()
                } else {
                    n.to_string()
                },
                WHITE,
            ),
            (
                "STATE MATCH",
                if n == 0 {
                    "--".into()
                } else {
                    format!("{} / {n}", duel.matching())
                },
                good,
            ),
            (
                "IN-FLIGHT DELAY",
                format!("{k} TICKS ({ms} MS)"),
                if k > 0 { GOLD } else { WHITE },
            ),
            ("CORRECTIONS", duel.rewinds.to_string(), WHITE),
            (
                "DUPLICATE SFX",
                duel.duplicates.to_string(),
                if duel.duplicates > 0 { TEAM[1] } else { good },
            ),
        ];
        for (i, (label, value, color)) in values.into_iter().enumerate() {
            let x = -480. + i as f32 * 240.;
            if i > 0 {
                self.rect(Vec2::new(x - 120., -222.), 2., 48., STROKE);
            }
            self.centered(x, -204., 1.8, DIM, label);
            let scale = (212. / (value.len() as f32 * 6.)).min(3.);
            self.centered(x, -239., scale, color, &value);
        }
    }

    fn hud(&mut self, duel: &Match, controls: &Controls) {
        let lag = duel.lag_ms;
        let pending = duel.forced_turn.is_some_and(|t| t > duel.confirmed);
        let diverged = duel
            .game()
            .ship_position(1)
            .distance(duel.reference().ship_position(1))
            > 8. / SCALE;
        for x in [-598., -579.] {
            for side in [-1., 1.] {
                self.line(
                    Vec2::new(x, 318.),
                    Vec2::new(x + 15., 318. + side * 15.),
                    6.,
                    MINT,
                );
            }
        }
        self.text(-543., 318., 5., WHITE, "ROLLBACK ARENA");
        self.text(64., 318., 2., DIM, "SAME MATCH");
        self.text(230., 318., 2., TEAM[0], "BLUE / YOU");
        self.text(404., 318., 2., TEAM[1], "RED / OPPONENT");
        const GOAL: &str = "Instant local controls, even when remote input arrives late — rewind & replay fixes mispredictions with zero duplicate SFX.";
        self.text(-600., 273., 1.6, DIM, GOAL);
        if controls.diagnostics {
            self.text(-600., 160., 2.4, WHITE, "YOUR PREDICTION");
            self.text(-350., 160., 1.9, GHOST, "· REFERENCE OVERLAY");
            self.text(12., 160., 2.4, WHITE, "DIAGNOSTICS");
            self.text(245., 160., 1.9, DIM, &format!("· REMOTE DELAYED {lag} MS"));
            self.diagnostics(duel);
        } else {
            self.text(-600., 160., 2.4, WHITE, "REFERENCE");
            self.text(-440., 160., 1.9, MINT, "· ALL INPUTS KNOWN");
            self.text(12., 160., 2.4, WHITE, "YOUR PREDICTION");
            self.text(
                248.,
                160.,
                1.9,
                if lag > 0 { GOLD } else { MINT },
                &format!("· REMOTE DELAYED {lag} MS"),
            );
        }
        let (hint, color) = if duel.desynced() {
            ("STATE MISMATCH · [R] RESET", TEAM[1])
        } else if duel.confirmed == 0 {
            ("WAITING FOR CONFIRMATION", DIM)
        } else if pending || diverged {
            ("RED TURNED · WAITING FOR INPUT", GOLD)
        } else if controls.diagnostics {
            ("[J] CHANGE DELAY · [L] HOLD 4 TICKS", GHOST)
        } else if lag == 0 && duel.in_flight() == 0 {
            ("BOTH VIEWS AGREE · TRY [2] TO ADD LAG", MINT)
        } else if duel.forced_turn.is_none() {
            ("PRESS [3] TO TURN THE RED SHIP", GOLD)
        } else {
            (
                if controls.slow {
                    "PRESS [3] TO TURN AGAIN IN SLOW MOTION"
                } else {
                    "TRY [4] THEN [3] TO WATCH IN SLOW MOTION"
                },
                GHOST,
            )
        };
        self.text(-600., -143., 2., color, hint);
        if diverged && duel.show_ghosts {
            self.text(12., -143., 1.8, GHOST, "DOTTED SHIP = REFERENCE POSITION");
        } else if let Some((from, end)) = duel.last_replay {
            self.text(
                12.,
                -143.,
                1.8,
                GOLD,
                &format!(
                    "LATE INPUT ARRIVED -> REWOUND {} TICKS & REPLAYED",
                    end + 1 - from
                ),
            );
        } else {
            self.text(
                12.,
                -143.,
                1.8,
                DIM,
                if controls.diagnostics {
                    "[G] SHOW OR HIDE REFERENCE & CORRECTION"
                } else {
                    "YOUR BLUE SHIP RESPONDS IN BOTH VIEWS"
                },
            );
        }
        self.metrics(duel);
        for button in buttons(controls.diagnostics) {
            let (label, accent, active) = match button.action {
                NoLag => ("[1] NO LAG (0 MS)", MINT, lag == 0),
                AddLag => ("[2] ADD 160 MS LAG", GOLD, lag == 160),
                Turn => ("[3] FORCE SUDDEN TURN", WHITE, pending),
                Slow => ("[4] SLOW MOTION (0.25X)", GHOST, controls.slow),
                Reset => ("[R] RESET", WHITE, false),
                ToggleControl => (
                    if duel.is_manual() {
                        "[C] CONTROL / WASD"
                    } else {
                        "[C] CONTROL / AUTO"
                    },
                    TEAM[0],
                    duel.is_manual(),
                ),
                Diagnostics => (
                    if duel.is_manual() {
                        "[SHIFT+D] DIAGNOSTICS"
                    } else {
                        "[D] DIAGNOSTICS"
                    },
                    GHOST,
                    controls.diagnostics,
                ),
                CycleLag => ("[J] CYCLE LAG", WHITE, false),
                LagSpike => ("[L] LAG SPIKE", GOLD, duel.burst > 0),
                ToggleGhosts => ("[G] GHOSTS", GHOST, duel.show_ghosts),
            };
            self.button(
                button,
                label,
                accent,
                controls.hovered == Some(button.action),
                active,
            );
        }
        self.centered(
            58.,
            -307.,
            1.8,
            DIM,
            if duel.is_manual() {
                "WASD MOVE · SPACE FIRE"
            } else {
                "PRESS [C] FOR WASD · SPACE TO FIRE"
            },
        );
    }
}

pub fn install(world: &mut World) -> DemoResult {
    let mut city = Canvas::default();
    for center in [LEFT, RIGHT] {
        let start = city.0.len();
        city.skyline();
        city.place(start, center);
    }
    let batch = |quads| -> DemoResult<MultiMesh2d> {
        Ok(MultiMesh2d::default()
            .with_instances(MultiMesh2dInstances::new(quads)?)
            .with_size(Vec2::ONE)
            .with_lit(false))
    };
    world.spawn(batch(city.0)?);
    world.spawn((
        Foreground,
        batch(vec![Quad::default(); CAPACITY])?.with_layer(2),
    ));
    Ok(())
}
#[derive(Component)]
pub struct Foreground;

impl Canvas {
    fn compose(&mut self, duel: &Match, controls: &Controls) {
        self.0.clear();
        if controls.diagnostics {
            self.arena(LEFT, duel.game(), Some(duel));
            self.rect(RIGHT, 612., 250., INK);
        } else {
            self.arena(LEFT, duel.reference(), None);
            self.arena(RIGHT, duel.game(), Some(duel));
        }
        self.hud(duel, controls);
    }
}

pub(crate) fn draw(
    duel: NonSend<Match>,
    controls: Res<Controls>,
    mut mesh: Single<&mut MultiMesh2d, With<Foreground>>,
    mut canvas: Local<Canvas>,
) -> SystemResult {
    canvas.compose(&duel, &controls);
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
        '-' | '—' => [8, 8, 8, 8, 8],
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

#[cfg(test)]
#[test]
fn visible_buttons_hit_only_their_own_targets() {
    for diagnostics in [false, true] {
        for button in buttons(diagnostics) {
            assert_eq!(
                hit_test_button(button.center, diagnostics),
                Some(button.action)
            );
        }
        assert_eq!(hit_test_button(Vec2::ZERO, diagnostics), None);
    }
    for button in ADVANCED {
        assert_eq!(hit_test_button(button.center, false), None);
    }
}

#[cfg(test)]
#[test]
fn hud_fits_both_presentations_before_and_after_confirmation() {
    let mut duel = Match::new().unwrap();
    let mut canvas = Canvas::default();
    for tick in 0..65 {
        if tick == 20 {
            duel.force_turn();
        }
        for diagnostics in [false, true] {
            canvas.compose(
                &duel,
                &Controls {
                    diagnostics,
                    ..Default::default()
                },
            );
            assert!(canvas.0.len() <= CAPACITY);
            assert!(
                canvas
                    .0
                    .iter()
                    .all(|q| q.translation.x.abs() <= 610. && q.translation.y.abs() < 350.)
            );
        }
        duel.advance(Vec2::ZERO, false).unwrap();
    }
}
