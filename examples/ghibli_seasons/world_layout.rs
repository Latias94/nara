//! Deterministic valley topography, S-curve creek hydrology, landmark anchors, and camera presets
//! shared across all modules of *The Mill of Four Winds* (`examples/ghibli_seasons/`).

#![allow(dead_code)]

use nara::prelude::*;

/// Full valley extent in meters (1.2 km x 1.2 km).
pub const VALLEY_SIZE_M: f32 = 1_200.0;
/// Flat central millpond / bridge basin elevation so single-submission planar reflections
/// mirror the workshop, stone arch bridge, cherry blossoms, and cumulus sky cleanly.
pub const BASIN_WATER_Y: f32 = 0.0;
/// Waterwheel diameter (meters) and axle hub anchor on the creek-facing west wall of the workshop.
pub const WATERWHEEL_RADIUS: f32 = 3.4;
pub const WATERWHEEL_HUB: Vec3 = Vec3::new(4.1, 2.55, -2.5);

/// Core landmark XZ anchors (ground elevation derived via [`terrain_height`]).
pub const MILL_XZ: Vec2 = Vec2::new(11.4, -2.5);
pub const BRIDGE_XZ: Vec2 = Vec2::new(-3.2, 13.5);
pub const HERO_SAKURA_XZ: Vec2 = Vec2::new(-12.2, 7.6);
pub const DRYING_SHED_XZ: Vec2 = Vec2::new(18.8, 9.6);
pub const AQUEDUCT_START: Vec3 = Vec3::new(30.0, 8.1, -26.0);
pub const AQUEDUCT_SPOUT: Vec3 = Vec3::new(4.2, 6.25, -2.5);

/// Warm paper lantern & interior hearth anchors (world XYZ).
pub const LANTERN_ANCHORS: &[Vec3] = &[
    Vec3::new(-9.6, 2.35, 13.0), // West bridge approach post lantern
    Vec3::new(-3.2, 3.05, 11.4), // Stone bridge north-side lantern
    Vec3::new(3.8, 2.55, 12.6),  // East bridge landing lantern
    Vec3::new(6.0, 4.45, 2.4),   // Workshop south-west eaves lantern
    Vec3::new(6.0, 4.45, -7.2),  // Workshop north-west eaves lantern
    Vec3::new(11.4, 3.40, 2.8),  // Workshop front door lantern
    Vec3::new(16.6, 3.35, 8.8),  // Drying shed warm eaves lantern
    Vec3::new(11.4, 3.10, -2.5), // Workshop interior warm core (shoji + off-screen GI bounce)
];

/// Curated camera presets for *The Mill of Four Winds*.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CameraShotKind {
    /// 28 mm wide composition: foreground creek & cherry branch -> bridge -> mill -> towering cumulus.
    #[default]
    HeroPanorama,
    /// 40 mm eye-level walk across the stone arch bridge beneath cherry blossoms toward the workshop.
    CreekWalk,
    /// 85 mm shallow-DoF close-up on wet waterwheel paddles, hanging paper lantern, and riverside ice.
    IntimateCloseup,
    /// 35 mm locked reference pose & fixed exposure for pure 4-season & transition comparison.
    SeasonWitness,
    /// Interactive 360-degree orbit camera centered on the mill crossing.
    FreeOrbit,
}

impl CameraShotKind {
    pub const ALL: [Self; 5] = [
        Self::HeroPanorama,
        Self::CreekWalk,
        Self::IntimateCloseup,
        Self::SeasonWitness,
        Self::FreeOrbit,
    ];

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::HeroPanorama => "panorama",
            Self::CreekWalk => "creek_walk",
            Self::IntimateCloseup => "closeup",
            Self::SeasonWitness => "witness",
            Self::FreeOrbit => "orbit",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::HeroPanorama => "Hero Panorama (28mm)",
            Self::CreekWalk => "Creek Walk (40mm)",
            Self::IntimateCloseup => "Intimate Close-up (85mm)",
            Self::SeasonWitness => "Season Witness (35mm)",
            Self::FreeOrbit => "Free Orbit",
        }
    }

    #[must_use]
    pub fn from_index(index: usize) -> Self {
        Self::ALL[index % Self::ALL.len()]
    }

    #[must_use]
    pub fn pose(self) -> (Vec3, Vec3, f32) {
        match self {
            Self::HeroPanorama => (Vec3::new(-21.0, 6.8, 33.8), Vec3::new(3.4, 6.0, -5.0), 28.0),
            Self::CreekWalk => (Vec3::new(-13.8, 3.0, 17.8), Vec3::new(5.2, 3.1, 0.8), 40.0),
            Self::IntimateCloseup => (Vec3::new(-2.4, 3.0, 6.2), Vec3::new(4.6, 2.9, -2.0), 85.0),
            Self::SeasonWitness => (Vec3::new(-18.5, 7.2, 29.5), Vec3::new(3.0, 4.0, -3.2), 35.0),
            Self::FreeOrbit => (Vec3::new(-16.0, 9.5, 28.0), Vec3::new(3.5, 3.4, 0.5), 35.0),
        }
    }
}

/// Smooth S-curve creek centerline X coordinate as a function of Z.
/// Flows from north-east (`z < 0`) through the millpond (`z in [-28, 36]`) toward south-west (`z > 0`).
#[must_use]
pub fn river_center_x(z: f32) -> f32 {
    -3.2 * (z * 0.032).sin() - 2.4 * ((z - 14.0) * 0.017).cos()
        + 0.045 * (z + 6.0).clamp(-160.0, 160.0)
}

/// Half-width (meters) of the creek channel at Z, widening gracefully into the millpond near `z = 0`.
#[must_use]
pub fn river_half_width(z: f32) -> f32 {
    let pond = (-((z + 1.5) / 17.0).powi(2)).exp();
    let bridge_pinch = (-((z - BRIDGE_XZ.y) / 9.0).powi(2)).exp();
    (4.6 + 3.0 * pond - 0.9 * bridge_pinch).clamp(3.6, 8.2)
}

/// Water surface height at Z: flat `BASIN_WATER_Y` through the hero millpond & bridge basin
/// (`z in [-30, 40]`) so planar reflection aligns cleanly, gently rising upstream and falling downstream.
#[must_use]
pub fn river_water_y(z: f32) -> f32 {
    if z < -30.0 {
        let up = (-30.0 - z).min(180.0);
        BASIN_WATER_Y + 0.022 * up + 0.00018 * up * up
    } else if z > 40.0 {
        let down = (z - 40.0).min(180.0);
        BASIN_WATER_Y - 0.016 * down
    } else {
        BASIN_WATER_Y
    }
}

/// Channel depth at centerline (meters).
#[must_use]
pub fn river_depth_m(z: f32) -> f32 {
    let pond = (-((z + 1.5) / 18.0).powi(2)).exp();
    1.15 + 0.85 * pond
}

/// Downstream flow speed (m/s) at Z; faster in upstream cascades & narrows, calmer in millpond.
#[must_use]
pub fn river_flow_speed(z: f32) -> f32 {
    let pond = (-((z + 1.5) / 18.0).powi(2)).exp();
    let upstream = smoothstep(-28.0, -55.0, z);
    0.72 + 1.15 * upstream - 0.28 * pond
}

/// Deterministic analytical valley heightfield (`y` in meters) over the 1.2 km basin.
/// Includes carved creek bed, leveled workshop terrace, bridge approaches, terraced meadows,
/// mid-ground maple/cedar hills, and five layered distant mountain ridges.
#[must_use]
pub fn terrain_height(x: f32, z: f32) -> f32 {
    let rx = river_center_x(z);
    let dx = (x - rx).abs();
    let half_w = river_half_width(z);
    let water_y = river_water_y(z);

    // Gently rising pastoral valley walls away from the creek corridor, saturating cleanly
    // so distant layered ridges and towering Ghibli cumulus clouds fill the upper skyline.
    let bank_dist = (dx - half_w).max(0.0);
    let valley_slope = 12.0 * smoothstep(0.0, 95.0, bank_dist) + 0.022 * bank_dist.min(180.0);
    let east_terrace = 1.6 * smoothstep(2.0, 20.0, x - rx);
    let west_meadow = 1.2 * smoothstep(2.0, 22.0, rx - x);

    // Rolling pastoral hill undulations (deterministic multi-octave trigonometric FBM).
    let hills = 4.6 * (x * 0.014 + 0.4).sin() * (z * 0.013 - 0.2).cos()
        + 2.4 * (x * 0.031 - z * 0.024).sin()
        + 0.9 * (x * 0.068 + z * 0.057).cos();
    let hill_mask = smoothstep(half_w + 3.0, half_w + 26.0, dx);

    // Five layered distant mountain ridges behind the workshop (z < -120) and flanking the valley,
    // tapered smoothly inside the 1.2 km heightfield border so square terrain edges never cut the sky.
    let edge_fade =
        (1.0 - smoothstep(440.0, 590.0, x.abs())) * (1.0 - smoothstep(440.0, 590.0, z.abs()));
    let north_back = smoothstep(-90.0, -420.0, z);
    let ridge_1 =
        20.0 * (-((z + 165.0) / 52.0).powi(2)).exp() * (0.65 + 0.35 * (x * 0.016 + 0.6).cos());
    let ridge_2 =
        36.0 * (-((z + 285.0) / 68.0).powi(2)).exp() * (0.60 + 0.40 * (x * 0.011 - 0.9).sin());
    let ridge_3 =
        54.0 * (-((z + 405.0) / 82.0).powi(2)).exp() * (0.58 + 0.42 * (x * 0.0085 + 1.4).cos());
    let ridge_4 =
        74.0 * (-((z + 490.0) / 86.0).powi(2)).exp() * (0.55 + 0.45 * (x * 0.007 - 0.3).sin());
    let flank_walls =
        34.0 * smoothstep(140.0, 390.0, x.abs()) * (0.68 + 0.32 * (z * 0.012 + x * 0.009).cos());
    let mountains = ((ridge_1 + ridge_2 + ridge_3 + ridge_4) * (0.35 + 0.65 * north_back)
        + flank_walls * (0.4 + 0.6 * smoothstep(80.0, -240.0, z)))
        * edge_fade;

    let mut h = water_y
        + 1.15
        + (east_terrace + west_meadow + valley_slope + hills * hill_mask)
            * (0.15 + 0.85 * edge_fade)
        + mountains;

    // Level the east riverbank terrace for the paper workshop & drying courtyard.
    let mill_dist = (Vec2::new(x, z) - MILL_XZ).length();
    let mill_pad = 1.0 - smoothstep(8.5, 16.5, mill_dist);
    h = lerp(h, BASIN_WATER_Y + 1.55, mill_pad);

    let shed_dist = (Vec2::new(x, z) - DRYING_SHED_XZ).length();
    let shed_pad = 1.0 - smoothstep(4.5, 11.0, shed_dist);
    h = lerp(h, BASIN_WATER_Y + 1.75, shed_pad);

    // Gentle earthen knoll for the century-old Yamazakura beside the west bridgehead.
    let sakura_dist = (Vec2::new(x, z) - HERO_SAKURA_XZ).length();
    let sakura_pad = 1.0 - smoothstep(3.5, 9.5, sakura_dist);
    h = lerp(h, BASIN_WATER_Y + 1.65, sakura_pad);

    // Carve the S-curve creek channel and submerged pebble bed.
    let channel_t = (dx / (half_w + 2.8)).clamp(0.0, 1.0);
    let bank_blend = smoothstep(0.55, 1.0, channel_t);
    let bed_profile = (1.0 - (dx / half_w).min(1.0).powi(2)).max(0.0);
    let bed_y = water_y - river_depth_m(z) * bed_profile - 0.12;
    let carved = lerp(bed_y, h, bank_blend);
    // Excavate a dedicated wheel-race pocket beneath the 6.8 m waterwheel so bottom paddles
    // sweep through clear water with comfortable clearance above the pebble bed.
    let pit_d = Vec2::new((x - WATERWHEEL_HUB.x) / 2.2, (z - WATERWHEEL_HUB.z) / 4.2).length();
    let pit_mask = 1.0 - smoothstep(0.65, 1.35, pit_d);
    lerp(carved, BASIN_WATER_Y - 1.55, pit_mask)
}

/// Finite-difference surface normal of [`terrain_height`].
#[must_use]
pub fn terrain_normal(x: f32, z: f32) -> Vec3 {
    let e = 0.35;
    let hx = terrain_height(x + e, z) - terrain_height(x - e, z);
    let hz = terrain_height(x, z + e) - terrain_height(x, z - e);
    Vec3::new(-hx, 2.0 * e, -hz).normalize_or(Vec3::Y)
}

/// True when `(x, z)` lies inside the creek water corridor (with margin `pad_m`).
#[must_use]
pub fn in_river_corridor(x: f32, z: f32, pad_m: f32) -> bool {
    (x - river_center_x(z)).abs() <= river_half_width(z) + pad_m
}

/// Returns `true` if `(x, z)` is clear of core hero structures, roads, and camera sightlines.
#[must_use]
pub fn is_forest_clear(x: f32, z: f32) -> bool {
    if in_river_corridor(x, z, 4.2) {
        return false;
    }
    let p = Vec2::new(x, z);
    if p.distance(MILL_XZ) < 16.5
        || p.distance(BRIDGE_XZ) < 11.5
        || p.distance(HERO_SAKURA_XZ) < 7.5
        || p.distance(DRYING_SHED_XZ) < 9.5
    {
        return false;
    }
    // Keep hero panorama foreground sightline open without blocking the left creek bend.
    let cam = Vec2::new(-20.8, 33.8);
    let focus = Vec2::new(3.4, -5.0);
    let seg = focus - cam;
    let t = ((p - cam).dot(seg) / seg.length_squared()).clamp(0.0, 1.0);
    let corridor = if z > 10.0 { 11.5 } else { 7.8 };
    !(p.distance(cam + seg * t) < corridor && z > -6.0)
}

#[inline]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
