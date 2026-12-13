//! Multi-pass L4 Production Toon / Anime NPR Pipeline (`ToonShrinePipeline: RenderViewPass`)
//! paired with an L2 Shared-Transient Ink Crease + Comic Halftone Post-Process
//! (`InkCreasePostProcess: PostProcessPass`).
//!
//! Compiled RenderGraph steps declared per 3D view:
//! 1. `toon.shadow_map`     — 2048x2048 orthographic directional sun shadow map (`Depth32Float`)
//! 2. `toon.sky_dome`       — Stylized anime sky gradient, sun/moon halo & drifting 2-tone clouds
//! 3. `toon.cel_main`       — Hue-shifted cel ramp + shadow sampling + rim + lanterns + MRT normals
//! 4. `toon.inverted_hull`  — Welded-smooth-normal backface extrusion with colored ink outlines
//! 5. `toon.ink_crease` (L2)— Shared `"3d.depth"` + `"3d.normal"` crease lines + halftone dots

use std::{collections::HashMap, sync::Arc};

use nara::{
    asset::model::MeshAsset,
    core::{Mat3, Mat4, Vec4},
    prelude::*,
    render_core::{
        Extent2d, ExtractedView, RenderFramePacket, RenderTarget, ViewLoadOp, ViewMapping,
        graph::PassId,
    },
    render_wgpu::{
        GraphPass, PooledTextureDescriptor, PostProcessPass, RenderPassContext, RenderViewPass,
        ViewFrameContext3d, ViewGraph, WgpuRenderError, wgpu,
    },
    render3d::Render3dShared,
    scene::spatial::{GlobalTransform3d, InheritedVisibility},
};

use nara::render_wgpu::{GraphResourceKey, ViewPassResources, ViewStepId};

const DEPTH: GraphResourceKey = GraphResourceKey::new("toon", "depth");
const NORMAL: GraphResourceKey = GraphResourceKey::new("toon", "normal");
const SHADOW: GraphResourceKey = GraphResourceKey::new("toon", "shadow_map");
const STEP_SHADOW: ViewStepId = ViewStepId::new("shadow");
const STEP_SKY: ViewStepId = ViewStepId::new("sky");
const STEP_CEL: ViewStepId = ViewStepId::new("cel");
const STEP_OUTLINE: ViewStepId = ViewStepId::new("outline");

const SHADOW_MAP_SIZE: u32 = 2048;
const MAX_POINT_LIGHTS: usize = 8;
const FOG_START: f32 = 14.0;

/// Visual shading mode selectable at runtime (`1` / `2` / `3`) or via CLI `--style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToonStyle {
    /// Crisp 3-band anime cel shading with hue-shifted cool shadows and sharp specular.
    AnimeCel = 0,
    /// Stylized comic / Spider-Verse mode with rotated screen-space Ben-Day halftone dots.
    ComicHalftone = 1,
    /// Soft Ghibli-inspired painterly ramp with gentle transitions and warm bounce light.
    SoftGhibli = 2,
}

impl ToonStyle {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AnimeCel => "Anime Cel (3-Band Hue-Shifted)",
            Self::ComicHalftone => "Comic Halftone (Ben-Day Screentone)",
            Self::SoftGhibli => "Soft Ghibli (Painterly Ramp)",
        }
    }
}

/// Time-of-day atmospheric lighting preset (`D` key or CLI `--preset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeOfDay {
    Noon = 0,
    Sunset = 1,
    Night = 2,
}

impl TimeOfDay {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Noon => "Sunlit Noon (Cerulean Sky)",
            Self::Sunset => "Golden Sunset (Vermilion Twilight)",
            Self::Night => "Moonlit Shrine (Lantern Glow)",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Noon => Self::Sunset,
            Self::Sunset => Self::Night,
            Self::Night => Self::Noon,
        }
    }

    pub fn lighting(self) -> SkyLightingPreset {
        match self {
            Self::Noon => SkyLightingPreset {
                sun_dir: Vec3::new(-0.48, -0.74, -0.46).normalize(),
                sun_color: Vec3::new(1.32, 1.24, 1.05),
                shadow_tint: Vec3::new(0.24, 0.34, 0.68),
                bounce_tint: Vec3::new(0.16, 0.28, 0.14),
                sky_zenith: Vec3::new(0.025, 0.18, 0.72),
                sky_mid: Vec3::new(0.09, 0.44, 0.88),
                sky_horizon: Vec3::new(0.48, 0.76, 0.96),
                cloud_lit: Vec3::new(1.18, 1.15, 1.08),
                cloud_shadow: Vec3::new(0.32, 0.48, 0.78),
                sun_disc_color: Vec3::new(2.6, 2.2, 1.4),
                fog_color: Vec3::new(0.38, 0.68, 0.94),
                fog_density: 0.0085,
                ink_color: Vec3::new(0.018, 0.022, 0.055),
                lantern_scale: 0.35,
                star_strength: 0.0,
            },
            Self::Sunset => SkyLightingPreset {
                sun_dir: Vec3::new(-0.76, -0.30, -0.57).normalize(),
                sun_color: Vec3::new(1.65, 0.72, 0.28),
                shadow_tint: Vec3::new(0.18, 0.10, 0.40),
                bounce_tint: Vec3::new(0.30, 0.11, 0.07),
                sky_zenith: Vec3::new(0.045, 0.032, 0.24),
                sky_mid: Vec3::new(0.46, 0.11, 0.26),
                sky_horizon: Vec3::new(1.32, 0.38, 0.11),
                cloud_lit: Vec3::new(1.55, 0.68, 0.26),
                cloud_shadow: Vec3::new(0.22, 0.09, 0.28),
                sun_disc_color: Vec3::new(3.4, 1.35, 0.35),
                fog_color: Vec3::new(0.74, 0.26, 0.18),
                fog_density: 0.012,
                ink_color: Vec3::new(0.04, 0.014, 0.045),
                lantern_scale: 1.75,
                star_strength: 0.22,
            },
            Self::Night => SkyLightingPreset {
                sun_dir: Vec3::new(0.48, -0.66, -0.58).normalize(),
                sun_color: Vec3::new(0.26, 0.44, 0.92),
                shadow_tint: Vec3::new(0.045, 0.075, 0.22),
                bounce_tint: Vec3::new(0.04, 0.06, 0.13),
                sky_zenith: Vec3::new(0.005, 0.010, 0.042),
                sky_mid: Vec3::new(0.016, 0.034, 0.11),
                sky_horizon: Vec3::new(0.042, 0.075, 0.19),
                cloud_lit: Vec3::new(0.11, 0.18, 0.38),
                cloud_shadow: Vec3::new(0.022, 0.036, 0.095),
                sun_disc_color: Vec3::new(1.75, 2.0, 2.65),
                fog_color: Vec3::new(0.024, 0.048, 0.13),
                fog_density: 0.011,
                ink_color: Vec3::new(0.008, 0.012, 0.035),
                lantern_scale: 3.1,
                star_strength: 1.0,
            },
        }
    }
}

#[derive(Clone, Copy)]
pub struct SkyLightingPreset {
    pub sun_dir: Vec3,
    pub sun_color: Vec3,
    pub shadow_tint: Vec3,
    pub bounce_tint: Vec3,
    pub sky_zenith: Vec3,
    pub sky_mid: Vec3,
    pub sky_horizon: Vec3,
    pub cloud_lit: Vec3,
    pub cloud_shadow: Vec3,
    pub sun_disc_color: Vec3,
    pub fog_color: Vec3,
    pub fog_density: f32,
    pub ink_color: Vec3,
    pub lantern_scale: f32,
    pub star_strength: f32,
}

/// Runtime settings read by both the L4 `ToonShrinePipeline` and L2 `InkCreasePostProcess`.
#[derive(Debug, Clone, Resource)]
pub struct ToonSettings {
    pub style: ToonStyle,
    pub time_of_day: TimeOfDay,
    pub outlines_enabled: bool,
    pub shadows_enabled: bool,
    pub bloom_enabled: bool,
    pub time_seconds: f32,
}

impl ToonSettings {
    pub fn new(style: ToonStyle, time_of_day: TimeOfDay) -> Self {
        Self {
            style,
            time_of_day,
            outlines_enabled: true,
            shadows_enabled: true,
            bloom_enabled: true,
            time_seconds: 2.0,
        }
    }
}

/// Per-entity stylized cel material attached alongside `Mesh3d` and `Transform3d`.
#[derive(Debug, Clone, Component)]
pub struct ToonMaterial {
    pub base_color: Color,
    /// Multiplies and hue-shifts the shadowed side instead of darkening to flat gray.
    pub shadow_color: Color,
    pub emissive: Vec3,
    pub specular_strength: f32,
    pub specular_threshold: f32,
    pub rim_strength: f32,
    /// Colored ink outline tint (dark saturated version of albedo avoids muddy pure black).
    pub outline_color: Color,
    /// Screen-space outline thickness in pixels (0.0 disables inverted-hull extrusion).
    pub outline_width: f32,
    /// Lifts vertex normals toward +Y (0.0..0.85) for fluffy Ghibli-style tree foliage.
    pub foliage_lift: f32,
    pub cast_shadow: bool,
}

impl ToonMaterial {
    pub fn matte(base_color: Color) -> Self {
        Self {
            base_color,
            shadow_color: hue_shifted_shadow(base_color),
            emissive: Vec3::ZERO,
            specular_strength: 0.14,
            specular_threshold: 0.94,
            rim_strength: 0.55,
            outline_color: tinted_ink(base_color),
            outline_width: 2.2,
            foliage_lift: 0.0,
            cast_shadow: true,
        }
    }

    pub fn ceramic(base_color: Color) -> Self {
        Self {
            specular_strength: 0.55,
            specular_threshold: 0.90,
            rim_strength: 0.78,
            outline_width: 2.4,
            ..Self::matte(base_color)
        }
    }

    pub fn foliage(base_color: Color, shadow_color: Color) -> Self {
        Self {
            base_color,
            shadow_color,
            emissive: Vec3::ZERO,
            specular_strength: 0.08,
            specular_threshold: 0.95,
            rim_strength: 0.72,
            outline_color: tinted_ink(shadow_color),
            outline_width: 2.1,
            foliage_lift: 0.62,
            cast_shadow: true,
        }
    }

    pub fn emissive(base_color: Color, emissive: Vec3) -> Self {
        Self {
            base_color,
            shadow_color: base_color,
            emissive,
            specular_strength: 0.25,
            specular_threshold: 0.92,
            rim_strength: 0.35,
            outline_color: tinted_ink(base_color),
            outline_width: 1.4,
            foliage_lift: 0.0,
            cast_shadow: false,
        }
    }

    pub fn with_outline(mut self, width: f32) -> Self {
        self.outline_width = width;
        self
    }

    pub fn with_shadow(mut self, shadow_color: Color) -> Self {
        self.shadow_color = shadow_color;
        self
    }

    pub fn with_emissive(mut self, emissive: Vec3) -> Self {
        self.emissive = emissive;
        self
    }

    pub fn without_shadow_cast(mut self) -> Self {
        self.cast_shadow = false;
        self
    }
}

fn hue_shifted_shadow(base: Color) -> Color {
    // Shift shadows slightly cooler (boost blue/violet relative to red/green) like anime color keys.
    Color::rgb(
        (base.r * 0.52).clamp(0.02, 1.0),
        (base.g * 0.56).clamp(0.03, 1.0),
        (base.b * 0.72 + 0.07).clamp(0.06, 1.0),
    )
}

fn tinted_ink(base: Color) -> Color {
    Color::rgb(
        (base.r * 0.22 + 0.02).clamp(0.02, 0.26),
        (base.g * 0.20 + 0.02).clamp(0.02, 0.24),
        (base.b * 0.28 + 0.05).clamp(0.04, 0.32),
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ToonVertex {
    position: [f32; 3],
    normal: [f32; 3],
    /// Position-welded smooth normal so inverted-hull extrusion never cracks hard cube edges.
    smooth_normal: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GpuPointLight {
    pos_range: [f32; 4],
    color_intensity: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ToonSceneUniform {
    view_proj: [[f32; 4]; 4],
    inv_view_proj: [[f32; 4]; 4],
    view_rot: [[f32; 4]; 4],
    shadow_view_proj: [[f32; 4]; 4],
    camera_pos: [f32; 4],
    sun_dir_shadow: [f32; 4],
    sun_color_style: [f32; 4],
    shadow_tint_time: [f32; 4],
    bounce_tint_fog: [f32; 4],
    fog_color_star: [f32; 4],
    sky_zenith: [f32; 4],
    sky_mid: [f32; 4],
    sky_horizon: [f32; 4],
    cloud_lit: [f32; 4],
    cloud_shadow: [f32; 4],
    sun_disc_color: [f32; 4],
    viewport_counts: [f32; 4],
    lights: [GpuPointLight; MAX_POINT_LIGHTS],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ToonDrawRecord {
    model: [[f32; 4]; 4],
    normal_matrix: [[f32; 4]; 4],
    base_color: [f32; 4],
    shadow_color: [f32; 4],
    emissive_spec: [f32; 4],
    outline_color_width: [f32; 4],
    params: [f32; 4], // x=spec_threshold, y=rim_strength, z=foliage_lift, w=cast_shadow
}

const TOON_SHRINE_WGSL: &str = r#"
struct PointLight {
    pos_range: vec4<f32>,
    color_intensity: vec4<f32>,
};

struct SceneUniform {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    view_rot: mat4x4<f32>,
    shadow_view_proj: mat4x4<f32>,
    camera_pos: vec4<f32>,
    sun_dir_shadow: vec4<f32>,    // xyz = sun dir (towards ground), w = shadows_enabled (0/1)
    sun_color_style: vec4<f32>,   // xyz = sun color, w = style (0=cel, 1=halftone, 2=soft)
    shadow_tint_time: vec4<f32>,  // xyz = global shadow tint, w = time_seconds
    bounce_tint_fog: vec4<f32>,   // xyz = ground bounce, w = fog density
    fog_color_star: vec4<f32>,    // xyz = fog color, w = star strength
    sky_zenith: vec4<f32>,
    sky_mid: vec4<f32>,
    sky_horizon: vec4<f32>,
    cloud_lit: vec4<f32>,
    cloud_shadow: vec4<f32>,
    sun_disc_color: vec4<f32>,
    viewport_counts: vec4<f32>,   // x=width, y=height, z=point_light_count, w=lantern_scale
    lights: array<PointLight, 8>,
};

struct DrawRecord {
    model: mat4x4<f32>,
    normal_matrix: mat4x4<f32>,
    base_color: vec4<f32>,
    shadow_color: vec4<f32>,
    emissive_spec: vec4<f32>,       // xyz=emissive, w=specular_strength
    outline_color_width: vec4<f32>, // xyz=outline_color, w=outline_width_px
    params: vec4<f32>,              // x=spec_threshold, y=rim_strength, z=foliage_lift, w=unused
};

@group(0) @binding(0) var<uniform> scene: SceneUniform;
@group(0) @binding(1) var<storage, read> draws: array<DrawRecord>;

@group(1) @binding(0) var shadow_tex: texture_depth_2d;
@group(1) @binding(1) var shadow_sampler: sampler_comparison;

struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) smooth_normal: vec3<f32>,
};

struct SkyOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct CelOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) @interpolate(flat) draw_index: u32,
};

struct OutlineOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec3<f32>,
    @location(1) world_pos: vec3<f32>,
};

struct CelFragMrt {
    @location(0) color: vec4<f32>,
    @location(1) view_normal: vec4<f32>,
};

// ---------------- PASS 0: ORTHOGRAPHIC SUN SHADOW MAP ----------------

@vertex
fn vs_shadow(input: VertexIn, @builtin(instance_index) draw_index: u32) -> @builtin(position) vec4<f32> {
    let d = draws[draw_index];
    let world = d.model * vec4<f32>(input.position, 1.0);
    return scene.shadow_view_proj * world;
}

// ---------------- PASS 1: STYLIZED ANIME SKY & CEL CLOUDS ----------------

fn hash21(p: vec2<f32>) -> f32 {
    let q = fract(p * vec2<f32>(123.34, 456.21));
    let r = q + dot(q, q + 45.32);
    return fract(r.x * r.y);
}

fn value_noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

fn cloud_fbm(p: vec2<f32>) -> f32 {
    var v = 0.0;
    var a = 0.52;
    var pos = p;
    for (var i = 0u; i < 4u; i += 1u) {
        v += a * value_noise(pos);
        pos = pos * 2.06 + vec2<f32>(7.1, 3.7);
        a *= 0.5;
    }
    return v;
}

@vertex
fn vs_sky(@builtin(vertex_index) vid: u32) -> SkyOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(3.0, 1.0),
    );
    let p = pos[vid];
    var out: SkyOut;
    out.clip = vec4<f32>(p, 0.0, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

@fragment
fn fs_sky(input: SkyOut) -> @location(0) vec4<f32> {
    let ndc = vec2<f32>(input.uv.x * 2.0 - 1.0, 1.0 - input.uv.y * 2.0);
    let world_far = scene.inv_view_proj * vec4<f32>(ndc, 0.001, 1.0);
    let ray = normalize(world_far.xyz / max(abs(world_far.w), 0.0001) - scene.camera_pos.xyz);

    let elev = clamp(ray.y, -0.35, 1.0);
    let t_low = smoothstep(-0.08, 0.24, elev);
    let t_high = smoothstep(0.16, 0.72, elev);
    var sky = mix(scene.sky_horizon.rgb, scene.sky_mid.rgb, t_low);
    sky = mix(sky, scene.sky_zenith.rgb, t_high);

    // Subtle below-horizon mist fade.
    if ray.y < 0.0 {
        sky = mix(sky, scene.sky_horizon.rgb * 0.82, clamp(-ray.y * 2.2, 0.0, 0.65));
    }

    // Crisp anime sun / moon disc + glowing concentric aura.
    let to_sun = normalize(-scene.sun_dir_shadow.xyz);
    let sun_cos = dot(ray, to_sun);
    let disc = smoothstep(0.9968, 0.9980, sun_cos);
    let inner_halo = pow(clamp(sun_cos, 0.0, 1.0), 48.0) * 0.55;
    let outer_halo = pow(clamp(sun_cos, 0.0, 1.0), 6.0) * 0.22;
    sky += scene.sun_disc_color.rgb * (disc * 1.1 + inner_halo + outer_halo);

    // Crisp pinpoint night stars in upper sky.
    let star_strength = scene.fog_color_star.w;
    if star_strength > 0.01 && ray.y > 0.04 {
        let star_coord = vec2<f32>(atan2(ray.z, ray.x), asin(clamp(ray.y, -1.0, 1.0))) * 78.0;
        let cell_id = floor(star_coord);
        let h = hash21(cell_id);
        if h > 0.968 {
            let jitter = vec2<f32>(hash21(cell_id + vec2<f32>(11.3, 4.7)), hash21(cell_id + vec2<f32>(3.1, 19.7))) * 0.56 - vec2<f32>(0.28);
            let d = length(fract(star_coord) - vec2<f32>(0.5) - jitter);
            let dot_star = smoothstep(0.17, 0.03, d);
            let twinkle = 0.65 + 0.35 * sin(scene.shadow_tint_time.w * 2.8 + h * 60.0);
            sky += vec3<f32>(1.15, 1.30, 1.75) * dot_star * star_strength * twinkle * smoothstep(0.04, 0.26, ray.y);
        }
    }

    // Stylized 2-tone cel-shaded cumulus clouds drifting on upper sky plane.
    if ray.y > 0.03 {
        let cloud_uv = ray.xz / (ray.y + 0.22) * 1.15 + vec2<f32>(scene.shadow_tint_time.w * 0.018, 0.0);
        let n = cloud_fbm(cloud_uv);
        let n_lit = cloud_fbm(cloud_uv + to_sun.xz * 0.14);
        let density = smoothstep(0.52, 0.58, n);
        let lit_band = smoothstep(0.46, 0.54, n + (n - n_lit) * 0.9 + 0.08);
        let cloud_col = mix(scene.cloud_shadow.rgb, scene.cloud_lit.rgb, lit_band);
        let horizon_fade = smoothstep(0.03, 0.18, ray.y);
        sky = mix(sky, cloud_col, density * horizon_fade * 0.88);
    }

    return vec4<f32>(sky, 1.0);
}

// ---------------- PASS 2: HUE-SHIFTED CEL-SHADED MRT PASS ----------------

@vertex
fn vs_cel(input: VertexIn, @builtin(instance_index) draw_index: u32) -> CelOut {
    let d = draws[draw_index];
    let world = d.model * vec4<f32>(input.position, 1.0);
    let raw_n = normalize((d.normal_matrix * vec4<f32>(input.normal, 0.0)).xyz);
    // Foliage lift bends normals smoothly toward +Y for bright painterly anime canopies.
    let n = normalize(mix(raw_n, vec3<f32>(0.0, 1.0, 0.0), d.params.z));
    var out: CelOut;
    out.clip = scene.view_proj * world;
    out.world_pos = world.xyz;
    out.world_normal = n;
    out.draw_index = draw_index;
    return out;
}

fn sample_cel_shadow(world_pos: vec3<f32>, world_normal: vec3<f32>, ndotl: f32) -> f32 {
    if scene.sun_dir_shadow.w < 0.5 {
        return 1.0;
    }
    // Normal-offset bias eliminates acne cleanly on stylized curved & flat surfaces.
    let bias_offset = world_normal * (0.045 + 0.045 * (1.0 - clamp(ndotl, 0.0, 1.0)));
    let clip = scene.shadow_view_proj * vec4<f32>(world_pos + bias_offset, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if uv.x < 0.002 || uv.x > 0.998 || uv.y < 0.002 || uv.y > 0.998 || ndc.z <= 0.0 || ndc.z >= 1.0 {
        return 1.0;
    }
    let texel = vec2<f32>(1.0 / 2048.0, 1.0 / 2048.0);
    let z = clamp(ndc.z - 0.00045, 0.0, 1.0);
    var sum = 0.0;
    sum += textureSampleCompare(shadow_tex, shadow_sampler, uv + texel * vec2<f32>(-1.0, -1.0), z);
    sum += textureSampleCompare(shadow_tex, shadow_sampler, uv + texel * vec2<f32>( 1.0, -1.0), z);
    sum += textureSampleCompare(shadow_tex, shadow_sampler, uv + texel * vec2<f32>(-1.0,  1.0), z);
    sum += textureSampleCompare(shadow_tex, shadow_sampler, uv + texel * vec2<f32>( 1.0,  1.0), z);
    sum += textureSampleCompare(shadow_tex, shadow_sampler, uv, z);
    let raw = sum * 0.2;
    // Sharpen PCF slightly so shadows feel crisp and graphic rather than blurry.
    return smoothstep(0.28, 0.72, raw);
}

fn eval_cel_ramp(lit_factor: f32, style: f32) -> f32 {
    if style > 1.5 {
        // Style 2: Soft Ghibli painterly ramp (smooth midtone transition).
        let mid = smoothstep(0.06, 0.36, lit_factor) * 0.55;
        let hi = smoothstep(0.45, 0.78, lit_factor) * 0.45;
        return mid + hi;
    }
    // Style 0 & 1: Crisp 3-band anime cel ramp with slight anti-aliased shoulder.
    let shadow_to_mid = smoothstep(0.14, 0.19, lit_factor) * 0.52;
    let mid_to_lit = smoothstep(0.54, 0.59, lit_factor) * 0.48;
    return shadow_to_mid + mid_to_lit;
}

fn apply_aerial_fog(rgb: vec3<f32>, world_pos: vec3<f32>) -> vec3<f32> {
    let dist = length(world_pos - scene.camera_pos.xyz);
    let fog_t = 1.0 - exp(-max(dist - scene.sky_horizon.w, 0.0) * scene.bounce_tint_fog.w);
    return mix(rgb, scene.fog_color_star.xyz, clamp(fog_t, 0.0, 0.62));
}

fn shade_cel(input: CelOut) -> vec3<f32> {
    let d = draws[input.draw_index];
    let n = normalize(input.world_normal);
    let v = normalize(scene.camera_pos.xyz - input.world_pos);
    let l = normalize(-scene.sun_dir_shadow.xyz);
    let style = scene.sun_color_style.w;

    let raw_ndotl = dot(n, l);
    let half_lambert = raw_ndotl * 0.5 + 0.5;
    let shadow = sample_cel_shadow(input.world_pos, n, raw_ndotl);

    // Combine directional angle and cast shadow cleanly into the cel band input.
    let lit_input = min(half_lambert, mix(0.08, 1.0, shadow));
    let ramp = eval_cel_ramp(lit_input, style);

    // Hue-shifted shadow color blended with global atmospheric shadow tint.
    let cool_shadow = d.shadow_color.rgb * mix(vec3<f32>(1.0), scene.shadow_tint_time.xyz * 1.45, 0.45);
    let lit_albedo = d.base_color.rgb * scene.sun_color_style.rgb;
    var color = mix(cool_shadow, lit_albedo, ramp);

    // Warm ground bounce fill on downward-facing surfaces in shadow.
    let bounce = clamp(-n.y * 0.5 + 0.5, 0.0, 1.0) * (1.0 - ramp * 0.7);
    color += d.base_color.rgb * scene.bounce_tint_fog.rgb * bounce * 0.55;

    // Stepped anime specular highlight.
    let h = normalize(l + v);
    let ndoth = max(dot(n, h), 0.0);
    let spec_band = smoothstep(d.params.x - 0.015, d.params.x + 0.015, ndoth);
    color += scene.sun_color_style.rgb * spec_band * d.emissive_spec.w * shadow;

    // Sun-gated directional rim light (signature anime edge pop!).
    let fresnel = pow(clamp(1.0 - max(dot(n, v), 0.0), 0.0, 1.0), 3.2);
    let rim_gate = smoothstep(-0.1, 0.45, raw_ndotl) * mix(0.28, 1.0, shadow);
    let rim_step = select(smoothstep(0.28, 0.42, fresnel), fresnel, style > 1.5);
    color += mix(scene.sky_horizon.rgb, scene.sun_color_style.rgb, 0.65) * rim_step * rim_gate * d.params.y * 0.52;

    // Warm glowing shrine lantern point lights (quantized in cel mode for cohesive look).
    let light_count = min(u32(scene.viewport_counts.z + 0.5), 8u);
    let lantern_scale = scene.viewport_counts.w;
    for (var i = 0u; i < light_count; i += 1u) {
        let pl = scene.lights[i];
        let to_l = pl.pos_range.xyz - input.world_pos;
        let dist = length(to_l);
        let range = max(pl.pos_range.w, 0.001);
        if dist < range {
            let atten = pow(1.0 - dist / range, 1.85);
            let p_ndotl = max(dot(n, to_l / max(dist, 0.0001)), 0.0);
            let p_band = smoothstep(0.05, 0.28, p_ndotl) * 0.75 + 0.25;
            color += d.base_color.rgb * pl.color_intensity.rgb * (pl.color_intensity.w * lantern_scale * atten * p_band * 0.34);
        }
    }

    // Emissive glow (lantern cores, guardian eyes, floating rune monolith).
    color += d.emissive_spec.rgb * mix(1.0, 1.35, clamp(lantern_scale * 0.4, 0.0, 1.0));
    return apply_aerial_fog(color, input.world_pos);
}

@fragment
fn fs_cel_only(input: CelOut) -> @location(0) vec4<f32> {
    return vec4<f32>(shade_cel(input), 1.0);
}

@fragment
fn fs_cel_mrt(input: CelOut) -> CelFragMrt {
    let rgb = shade_cel(input);
    let vn = normalize((scene.view_rot * vec4<f32>(normalize(input.world_normal), 0.0)).xyz);
    var out: CelFragMrt;
    out.color = vec4<f32>(rgb, 1.0);
    out.view_normal = vec4<f32>(vn, 1.0);
    return out;
}

// ---------------- PASS 3: WELDED-NORMAL INVERTED-HULL SILHOUETTE ----------------

@vertex
fn vs_outline(input: VertexIn, @builtin(instance_index) draw_index: u32) -> OutlineOut {
    let d = draws[draw_index];
    let width_px = d.outline_color_width.w;
    let world = d.model * vec4<f32>(input.position, 1.0);
    var clip = scene.view_proj * world;

    if width_px > 0.01 {
        let world_sn = normalize((d.normal_matrix * vec4<f32>(input.smooth_normal, 0.0)).xyz);
        let clip_n = (scene.view_proj * vec4<f32>(world_sn, 0.0)).xy;
        let len_xy = length(clip_n);
        if len_xy > 1e-5 {
            let dir_ndc = clip_n / len_xy;
            // Distance-compensated screen-space thickness so far structures don't turn into ink blobs.
            let dist_scale = clamp(12.0 / max(clip.w, 1.0), 0.42, 1.25);
            let px = width_px * dist_scale;
            let ndc_offset = dir_ndc * vec2<f32>(
                px * 2.0 / max(scene.viewport_counts.x, 1.0),
                px * 2.0 / max(scene.viewport_counts.y, 1.0),
            );
            clip = vec4<f32>(clip.xy + ndc_offset * clip.w, clip.z - 0.00018 * clip.w, clip.w);
        }
    }

    var out: OutlineOut;
    out.clip = clip;
    out.color = d.outline_color_width.rgb;
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_outline(input: OutlineOut) -> @location(0) vec4<f32> {
    return vec4<f32>(apply_aerial_fog(input.color, input.world_pos), 1.0);
}
"#;

fn srgb_to_linear(c: Color) -> [f32; 4] {
    fn ch(v: f32) -> f32 {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    [ch(c.r), ch(c.g), ch(c.b), c.a]
}

fn raw_bytes<T: Copy>(slice: &[T]) -> &[u8] {
    // SAFETY: All local GPU upload structs are `#[repr(C)]` plain numeric arrays.
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

/// Computes position-welded smooth normals so inverted-hull extrusion stays watertight on cubes/beams.
fn compute_welded_smooth_normals(
    positions: &[Vec3],
    raw_normals: Option<&[Vec3]>,
) -> Vec<[f32; 3]> {
    let mut accum: HashMap<[i32; 3], Vec3> = HashMap::with_capacity(positions.len());
    for (i, p) in positions.iter().enumerate() {
        let key = [
            (p.x * 1000.0).round() as i32,
            (p.y * 1000.0).round() as i32,
            (p.z * 1000.0).round() as i32,
        ];
        let n = raw_normals
            .and_then(|ns| ns.get(i).copied())
            .unwrap_or(Vec3::Y);
        *accum.entry(key).or_insert(Vec3::ZERO) += n;
    }
    positions
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let key = [
                (p.x * 1000.0).round() as i32,
                (p.y * 1000.0).round() as i32,
                (p.z * 1000.0).round() as i32,
            ];
            let fallback = raw_normals
                .and_then(|ns| ns.get(i).copied())
                .unwrap_or(Vec3::Y);
            accum
                .get(&key)
                .copied()
                .filter(|v| v.length_squared() > 1e-6)
                .map_or(fallback, Vec3::normalize)
                .to_array()
        })
        .collect()
}

struct CachedMesh {
    vb: wgpu::Buffer,
    ib: wgpu::Buffer,
    index_count: u32,
}

struct CapturedDraw {
    mesh: Arc<MeshAsset>,
    record: ToonDrawRecord,
    cast_shadow: bool,
    has_outline: bool,
}

struct PipelineCache {
    scene_bgl: wgpu::BindGroupLayout,
    shadow_bgl: wgpu::BindGroupLayout,
    shadow_sampler: wgpu::Sampler,
    shadow_pipeline: wgpu::RenderPipeline,
    sky_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    cel_pipelines: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    outline_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    shader: wgpu::ShaderModule,
}

impl PipelineCache {
    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("toon_shrine.shader"),
            source: wgpu::ShaderSource::Wgsl(TOON_SHRINE_WGSL.into()),
        });
        let scene_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("toon_shrine.scene_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let shadow_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("toon_shrine.shadow_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    count: None,
                },
            ],
        });
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("toon_shrine.shadow_cmp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });

        let shadow_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("toon_shrine.shadow_pl"),
            bind_group_layouts: &[Some(&scene_bgl)],
            immediate_size: 0,
        });
        let shadow_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("toon_shrine.shadow_pipeline"),
            layout: Some(&shadow_pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_shadow"),
                compilation_options: Default::default(),
                buffers: &[Some(vertex_layout())],
            },
            fragment: None,
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: Default::default(),
                bias: wgpu::DepthBiasState {
                    constant: 2,
                    slope_scale: 1.5,
                    clamp: 0.0,
                },
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });

        Self {
            scene_bgl,
            shadow_bgl,
            shadow_sampler,
            shadow_pipeline,
            sky_pipelines: HashMap::new(),
            cel_pipelines: HashMap::new(),
            outline_pipelines: HashMap::new(),
            shader,
        }
    }

    fn sky_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &wgpu::RenderPipeline {
        self.sky_pipelines.entry(format).or_insert_with(|| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("toon_shrine.sky_pl"),
                bind_group_layouts: &[Some(&self.scene_bgl)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("toon_shrine.sky_pipeline"),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_sky"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_sky"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        })
    }

    fn cel_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        with_normals: bool,
    ) -> &wgpu::RenderPipeline {
        self.cel_pipelines
            .entry((format, with_normals))
            .or_insert_with(|| {
                let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("toon_shrine.cel_pl"),
                    bind_group_layouts: &[Some(&self.scene_bgl), Some(&self.shadow_bgl)],
                    immediate_size: 0,
                });
                let mut targets = vec![Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })];
                if with_normals {
                    targets.push(Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba16Float,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    }));
                }
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("toon_shrine.cel_pipeline"),
                    layout: Some(&pl),
                    vertex: wgpu::VertexState {
                        module: &self.shader,
                        entry_point: Some("vs_cel"),
                        compilation_options: Default::default(),
                        buffers: &[Some(vertex_layout())],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.shader,
                        entry_point: Some(if with_normals {
                            "fs_cel_mrt"
                        } else {
                            "fs_cel_only"
                        }),
                        compilation_options: Default::default(),
                        targets: &targets,
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        cull_mode: Some(wgpu::Face::Back),
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: wgpu::TextureFormat::Depth32Float,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                })
            })
    }

    fn outline_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &wgpu::RenderPipeline {
        self.outline_pipelines.entry(format).or_insert_with(|| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("toon_shrine.outline_pl"),
                bind_group_layouts: &[Some(&self.scene_bgl)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("toon_shrine.outline_pipeline"),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_outline"),
                    compilation_options: Default::default(),
                    buffers: &[Some(vertex_layout())],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_outline"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    // Inverted-hull technique: draw extruded backfaces behind the front silhouette!
                    cull_mode: Some(wgpu::Face::Front),
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        })
    }
}

fn vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<ToonVertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &[
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x3,
            },
        ],
    }
}

/// Multi-pass L4 Production Toon RenderViewPass.
#[derive(Default)]
pub struct ToonShrinePipeline {
    draws: Vec<CapturedDraw>,
    point_lights: Vec<GpuPointLight>,
    settings: Option<ToonSettings>,
    meshes: HashMap<usize, CachedMesh>,
    cache: Option<PipelineCache>,
    cached_view_bindings: Option<(wgpu::BindGroup, Vec<usize>)>,
}

impl ToonShrinePipeline {
    fn ensure_mesh(&mut self, context: &mut RenderPassContext<'_>, mesh: &Arc<MeshAsset>) -> usize {
        let key = Arc::as_ptr(mesh) as usize;
        self.meshes.entry(key).or_insert_with(|| {
            let positions = mesh.positions();
            let raw_normals = mesh.attributes().normals.as_deref();
            let smooth = compute_welded_smooth_normals(positions, raw_normals);
            let vertices: Vec<ToonVertex> = positions
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let n = raw_normals
                        .and_then(|ns| ns.get(i).copied())
                        .unwrap_or(Vec3::Y);
                    ToonVertex {
                        position: p.to_array(),
                        normal: n.to_array(),
                        smooth_normal: smooth[i],
                    }
                })
                .collect();
            let indices: Vec<u32> = mesh.indices().iter().collect();
            let vb_bytes = raw_bytes(&vertices);
            let ib_bytes = raw_bytes(&indices);
            let vb = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("toon_shrine.vb"),
                size: vb_bytes.len() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            context.write_buffer(&vb, 0, vb_bytes);
            let ib = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("toon_shrine.ib"),
                size: ib_bytes.len() as u64,
                usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            context.write_buffer(&ib, 0, ib_bytes);
            CachedMesh {
                vb,
                ib,
                index_count: indices.len() as u32,
            }
        });
        key
    }

    fn build_shadow_matrix(sun_dir: Vec3) -> Mat4 {
        let target = Vec3::new(0.0, 1.5, -0.5);
        let forward = sun_dir.normalize();
        let eye = target - forward * 24.0;
        let up_hint = if forward.y.abs() > 0.95 {
            Vec3::Z
        } else {
            Vec3::Y
        };
        let right = forward.cross(up_hint).normalize();
        let up = right.cross(forward);
        let view = Mat4::from_cols(
            Vec4::new(right.x, up.x, -forward.x, 0.0),
            Vec4::new(right.y, up.y, -forward.y, 0.0),
            Vec4::new(right.z, up.z, -forward.z, 0.0),
            Vec4::new(-right.dot(eye), -up.dot(eye), forward.dot(eye), 1.0),
        );
        // Symmetric orthographic projection mapping [-near, -far] -> [0, 1] for wgpu depth.
        let half_w = 15.5_f32;
        let half_h = 13.5_f32;
        let near = 1.0_f32;
        let far = 52.0_f32;
        let inv_depth = 1.0 / (far - near);
        let proj = Mat4::from_cols(
            Vec4::new(1.0 / half_w, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 1.0 / half_h, 0.0, 0.0),
            Vec4::new(0.0, 0.0, -inv_depth, 0.0),
            Vec4::new(0.0, 0.0, -near * inv_depth, 1.0),
        );
        proj * view
    }

    fn prepare_view_gpu_data(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
    ) -> Result<ViewFrameContext3d, WgpuRenderError> {
        let mesh_keys: Vec<usize> = self
            .draws
            .iter()
            .map(|d| Arc::clone(&d.mesh))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|mesh| self.ensure_mesh(context, &mesh))
            .collect();

        let records: Vec<ToonDrawRecord> = if self.draws.is_empty() {
            vec![ToonDrawRecord {
                model: Mat4::IDENTITY.to_cols_array_2d(),
                normal_matrix: Mat4::IDENTITY.to_cols_array_2d(),
                base_color: [1.0; 4],
                shadow_color: [0.5; 4],
                emissive_spec: [0.0; 4],
                outline_color_width: [0.0; 4],
                params: [0.9, 0.5, 0.0, 0.0],
            }]
        } else {
            self.draws.iter().map(|d| d.record).collect()
        };

        let settings = self
            .settings
            .clone()
            .unwrap_or_else(|| ToonSettings::new(ToonStyle::AnimeCel, TimeOfDay::Noon));
        let preset = settings.time_of_day.lighting();

        let ViewMapping::ThreeD(mapping3d) = view.mapping else {
            return Err(WgpuRenderError::InvalidTarget(
                "Toon Shrine requires a 3D view",
            ));
        };
        let view_proj = mapping3d.world_to_clip_matrix();
        let inv_view_proj = mapping3d.clip_to_world_matrix();
        let normal_m3 = mapping3d
            .world_to_view_normal_matrix()
            .unwrap_or(Mat3::IDENTITY);
        let view_rot = Mat4::from_mat3(normal_m3);
        let eye = mapping3d
            .camera_world_position()
            .or_else(|| mapping3d.ray(Vec2::ZERO).map(|ray| ray.origin()))
            .unwrap_or(Vec3::new(0.0, 5.0, 14.0));
        let shadow_view_proj = Self::build_shadow_matrix(preset.sun_dir);

        let mut lights = [GpuPointLight {
            pos_range: [0.0; 4],
            color_intensity: [0.0; 4],
        }; MAX_POINT_LIGHTS];
        for (dst, src) in lights.iter_mut().zip(&self.point_lights) {
            *dst = *src;
        }

        let uniform = ToonSceneUniform {
            view_proj: view_proj.to_cols_array_2d(),
            inv_view_proj: inv_view_proj.to_cols_array_2d(),
            view_rot: view_rot.to_cols_array_2d(),
            shadow_view_proj: shadow_view_proj.to_cols_array_2d(),
            camera_pos: [eye.x, eye.y, eye.z, 1.0],
            sun_dir_shadow: [
                preset.sun_dir.x,
                preset.sun_dir.y,
                preset.sun_dir.z,
                if settings.shadows_enabled { 1.0 } else { 0.0 },
            ],
            sun_color_style: [
                preset.sun_color.x,
                preset.sun_color.y,
                preset.sun_color.z,
                settings.style as u32 as f32,
            ],
            shadow_tint_time: [
                preset.shadow_tint.x,
                preset.shadow_tint.y,
                preset.shadow_tint.z,
                settings.time_seconds,
            ],
            bounce_tint_fog: [
                preset.bounce_tint.x,
                preset.bounce_tint.y,
                preset.bounce_tint.z,
                preset.fog_density,
            ],
            fog_color_star: [
                preset.fog_color.x,
                preset.fog_color.y,
                preset.fog_color.z,
                preset.star_strength,
            ],
            sky_zenith: [
                preset.sky_zenith.x,
                preset.sky_zenith.y,
                preset.sky_zenith.z,
                1.0,
            ],
            sky_mid: [preset.sky_mid.x, preset.sky_mid.y, preset.sky_mid.z, 1.0],
            sky_horizon: [
                preset.sky_horizon.x,
                preset.sky_horizon.y,
                preset.sky_horizon.z,
                FOG_START,
            ],
            cloud_lit: [
                preset.cloud_lit.x,
                preset.cloud_lit.y,
                preset.cloud_lit.z,
                1.0,
            ],
            cloud_shadow: [
                preset.cloud_shadow.x,
                preset.cloud_shadow.y,
                preset.cloud_shadow.z,
                1.0,
            ],
            sun_disc_color: [
                preset.sun_disc_color.x,
                preset.sun_disc_color.y,
                preset.sun_disc_color.z,
                1.0,
            ],
            viewport_counts: [
                view.viewport.physical_width as f32,
                view.viewport.physical_height as f32,
                self.point_lights.len() as f32,
                preset.lantern_scale,
            ],
            lights,
        };

        let scene_ub = context.upload_buffer(
            "toon_shrine.scene_ub",
            wgpu::BufferUsages::UNIFORM,
            raw_bytes(std::slice::from_ref(&uniform)),
        )?;
        let draws_sb = context.upload_buffer(
            "toon_shrine.draws_sb",
            wgpu::BufferUsages::STORAGE,
            raw_bytes(&records),
        )?;

        let cache = self
            .cache
            .get_or_insert_with(|| PipelineCache::new(context.device));
        let scene_bg = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("toon_shrine.scene_bg"),
                layout: &cache.scene_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: scene_ub.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: draws_sb.as_entire_binding(),
                    },
                ],
            });
        self.cached_view_bindings = Some((scene_bg, mesh_keys));
        let viewport = view.viewport;
        let attachment_extent = context.target.extent;
        let size = Vec2::new(
            attachment_extent.width as f32,
            attachment_extent.height as f32,
        );
        let origin = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
        let viewport_size = Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        );
        let min = (origin + 0.5) / size;
        let max = (origin + viewport_size - 0.5) / size;
        Ok(ViewFrameContext3d {
            view_proj,
            inv_view_proj,
            projection: view_proj * Mat4::from_translation(eye) * view_rot.transpose(),
            jitter_pixels: Vec2::ZERO,
            previous_jitter_pixels: Vec2::ZERO,
            view_to_prev_clip: view_proj * Mat4::from_translation(eye) * view_rot.transpose(),
            camera_position: eye,
            viewport,
            attachment_extent,
            scene_color_bounds: Vec4::new(min.x, min.y, max.x, max.y),
            sun_direction: preset.sun_dir,
            sun_radiance: preset.sun_color.into(),
            ambient_color: preset.bounce_tint.into(),
            sky_horizon: preset.sky_horizon.into(),
            sky_zenith: preset.sky_zenith.into(),
            fog_color: preset.fog_color.into(),
            fog_params: Vec4::new(0.0, 0.0, preset.fog_density, FOG_START),
            fog_mode: 2,
            temporal: nara::render_wgpu::ViewTemporalContext {
                prev_world_to_clip: view_proj,
                prev_relative_world_to_clip: view_proj,
                prev_origin: eye,
                prev_forward: mapping3d
                    .ray(Vec2::ZERO)
                    .map_or(Vec3::NEG_Z, |ray| ray.direction()),
                time_seconds: 0.0,
                delta_seconds: 0.0,
                frame_index: 0,
                reset_geometry: true,
                reset_lighting: true,
                target: view.target,
                submission_sequence: 0,
                world_origin_offset: [0.0; 3],
            },
        })
    }
}

impl RenderViewPass for ToonShrinePipeline {
    fn needs_hdr(&self) -> bool {
        true
    }

    fn requires_linear_scene(&self) -> bool {
        true
    }

    fn begin_frame(&mut self, world: &World, _: &[&RenderFramePacket]) {
        self.cached_view_bindings = None;
        self.draws.clear();
        self.point_lights.clear();
        self.settings = world.get_resource::<ToonSettings>().cloned();

        for (mesh, transform, mat, vis) in world.iter_entities().filter_map(|e| {
            Some((
                e.get::<Mesh3d>()?.0.inline_asset()?,
                e.get::<GlobalTransform3d>()?,
                e.get::<ToonMaterial>()?,
                e.get::<InheritedVisibility>(),
            ))
        }) {
            if vis.is_some_and(|v| !v.get()) {
                continue;
            }
            let model = Mat4::from(transform.affine());
            let normal_matrix = model.inverse().transpose();
            let base_lin = srgb_to_linear(mat.base_color);
            let shadow_lin = srgb_to_linear(mat.shadow_color);
            let outline_lin = srgb_to_linear(mat.outline_color);
            self.draws.push(CapturedDraw {
                mesh: Arc::clone(mesh),
                record: ToonDrawRecord {
                    model: model.to_cols_array_2d(),
                    normal_matrix: normal_matrix.to_cols_array_2d(),
                    base_color: base_lin,
                    shadow_color: shadow_lin,
                    emissive_spec: [
                        mat.emissive.x,
                        mat.emissive.y,
                        mat.emissive.z,
                        mat.specular_strength,
                    ],
                    outline_color_width: [
                        outline_lin[0],
                        outline_lin[1],
                        outline_lin[2],
                        mat.outline_width,
                    ],
                    params: [
                        mat.specular_threshold,
                        mat.rim_strength,
                        mat.foliage_lift,
                        if mat.cast_shadow { 1.0 } else { 0.0 },
                    ],
                },
                cast_shadow: mat.cast_shadow,
                has_outline: mat.outline_width > 0.01,
            });
        }

        for e in world.iter_entities() {
            if self.point_lights.len() >= MAX_POINT_LIGHTS {
                break;
            }
            if let (Some(light), Some(tr)) = (e.get::<PointLight>(), e.get::<GlobalTransform3d>()) {
                let p = tr.translation();
                self.point_lights.push(GpuPointLight {
                    pos_range: [p.x, p.y, p.z, light.range],
                    color_intensity: [light.color.r, light.color.g, light.color.b, light.intensity],
                });
            }
        }
    }

    fn abort_frame(&mut self) {
        self.cached_view_bindings = None;
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let extent = graph.extent();
        let shadow_extent =
            Extent2d::new(SHADOW_MAP_SIZE, SHADOW_MAP_SIZE).expect("valid shadow size");
        let shadow_desc = PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(shadow_extent, wgpu::TextureFormat::Depth32Float)
        };
        let shadow_map = graph.transient(SHADOW, shadow_desc);
        graph.add_pass(PassId("toon.shadow_map"), STEP_SHADOW, &[], &[shadow_map]);

        let prior_scene = graph.scene_color();
        let sky_color = graph.next_version(prior_scene);
        let sky_input = matches!(view.load, ViewLoadOp::Load).then_some(prior_scene);
        graph.add_pass(
            PassId("toon.sky_dome"),
            STEP_SKY,
            sky_input.as_slice(),
            &[sky_color],
        );

        let depth_desc = PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Depth32Float)
        };
        let depth = if graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL) {
            let (id, first) =
                graph.shared_transient(Render3dShared::DEPTH_LABEL, DEPTH, depth_desc)?;
            if first { id } else { graph.next_version(id) }
        } else {
            graph.transient(DEPTH, depth_desc)
        };

        let cel_color = graph.next_version(sky_color);
        let mut cel_writes = vec![cel_color, depth];
        if graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL) {
            let normal_desc =
                PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
            let (id, first) =
                graph.shared_transient(Render3dShared::NORMAL_LABEL, NORMAL, normal_desc)?;
            cel_writes.push(if first { id } else { graph.next_version(id) });
        }
        graph.add_pass(
            PassId("toon.cel_main"),
            STEP_CEL,
            &[shadow_map, sky_color],
            &cel_writes,
        );

        let outlines_on = self.settings.as_ref().is_none_or(|s| s.outlines_enabled);
        let (final_color, final_depth) = if outlines_on {
            let outline_color = graph.next_version(cel_color);
            let outline_depth = graph.next_version(depth);
            graph.add_pass(
                PassId("toon.inverted_hull"),
                STEP_OUTLINE,
                &[cel_color, depth],
                &[outline_color, outline_depth],
            );
            (outline_color, outline_depth)
        } else {
            (cel_color, depth)
        };

        graph.set_scene_color(final_color);
        graph.set_view_depth(final_depth);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        if step == STEP_SHADOW || self.cached_view_bindings.is_none() {
            self.cached_view_bindings = None;
            let metadata = self.prepare_view_gpu_data(context, view)?;
            context.publish_view_frame_context_3d(view.id, metadata);
        }
        if step == STEP_SHADOW {
            let shadow_target = pass.write(SHADOW)?.target;
            let (scene_bg, mesh_keys) = self
                .cached_view_bindings
                .as_ref()
                .expect("view GPU data prepared");
            let cache = self.cache.as_ref().expect("pipeline cache initialized");
            let shadows_on = self.settings.as_ref().is_none_or(|s| s.shadows_enabled);
            let mut rpass = context
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("toon.shadow_map"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: shadow_target.view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
            let mut draws = 0usize;
            if shadows_on {
                rpass.set_pipeline(&cache.shadow_pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                for (draw_index, (key, captured)) in mesh_keys.iter().zip(&self.draws).enumerate() {
                    if !captured.cast_shadow {
                        continue;
                    }
                    if let Some(cached) = self.meshes.get(key) {
                        rpass.set_vertex_buffer(0, cached.vb.slice(..));
                        rpass.set_index_buffer(cached.ib.slice(..), wgpu::IndexFormat::Uint32);
                        rpass.draw_indexed(
                            0..cached.index_count,
                            0,
                            draw_index as u32..draw_index as u32 + 1,
                        );
                        draws += 1;
                    }
                }
            }
            drop(rpass);
            context.record_draw_calls(draws);
            return Ok(());
        }

        match step {
            STEP_SKY => {
                let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
                let cache = self.cache.as_mut().expect("pipeline cache initialized");
                let _ = cache.sky_pipeline(context.device, color_target.format);
                let pipeline = cache
                    .sky_pipelines
                    .get(&color_target.format)
                    .expect("sky pipeline cached");
                let (scene_bg, _) = self
                    .cached_view_bindings
                    .as_ref()
                    .expect("view GPU data prepared");
                let mut rpass = context
                    .encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("toon.sky_dome"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: color_target.view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        ..Default::default()
                    });
                rpass.set_viewport(
                    view.viewport.physical_x as f32,
                    view.viewport.physical_y as f32,
                    view.viewport.physical_width as f32,
                    view.viewport.physical_height as f32,
                    0.0,
                    1.0,
                );
                rpass.set_scissor_rect(
                    view.viewport.physical_x,
                    view.viewport.physical_y,
                    view.viewport.physical_width,
                    view.viewport.physical_height,
                );
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                rpass.draw(0..3, 0..1);
                drop(rpass);
                context.record_draw_calls(1);
            }
            STEP_CEL => {
                let shadow_view = pass.read(SHADOW)?.target.view;
                let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
                let depth_target = pass.write(DEPTH)?.target;
                let normal_target = pass.write(NORMAL).ok().map(|t| t.target);
                let with_normals = normal_target.is_some();

                let cache = self.cache.as_mut().expect("pipeline cache initialized");
                let _ = cache.cel_pipeline(context.device, color_target.format, with_normals);
                let shadow_bg = context
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("toon_shrine.shadow_bg"),
                        layout: &cache.shadow_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(shadow_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&cache.shadow_sampler),
                            },
                        ],
                    });
                let pipeline = cache
                    .cel_pipelines
                    .get(&(color_target.format, with_normals))
                    .expect("cel pipeline cached");
                let (scene_bg, mesh_keys) = self
                    .cached_view_bindings
                    .as_ref()
                    .expect("view GPU data prepared");

                let mut attachments = vec![Some(wgpu::RenderPassColorAttachment {
                    view: color_target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })];
                if let Some(normal) = normal_target {
                    attachments.push(Some(wgpu::RenderPassColorAttachment {
                        view: normal.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }));
                }

                let mut rpass = context
                    .encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("toon.cel_main"),
                        color_attachments: &attachments,
                        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                            view: depth_target.view,
                            depth_ops: Some(wgpu::Operations {
                                load: wgpu::LoadOp::Clear(0.0),
                                store: wgpu::StoreOp::Store,
                            }),
                            stencil_ops: None,
                        }),
                        ..Default::default()
                    });
                rpass.set_viewport(
                    view.viewport.physical_x as f32,
                    view.viewport.physical_y as f32,
                    view.viewport.physical_width as f32,
                    view.viewport.physical_height as f32,
                    0.0,
                    1.0,
                );
                rpass.set_scissor_rect(
                    view.viewport.physical_x,
                    view.viewport.physical_y,
                    view.viewport.physical_width,
                    view.viewport.physical_height,
                );
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                rpass.set_bind_group(1, &shadow_bg, &[]);
                for (draw_index, key) in mesh_keys.iter().enumerate() {
                    if let Some(cached) = self.meshes.get(key) {
                        rpass.set_vertex_buffer(0, cached.vb.slice(..));
                        rpass.set_index_buffer(cached.ib.slice(..), wgpu::IndexFormat::Uint32);
                        rpass.draw_indexed(
                            0..cached.index_count,
                            0,
                            draw_index as u32..draw_index as u32 + 1,
                        );
                    }
                }
                drop(rpass);
                context.record_world_instances(mesh_keys.len());
                context.record_draw_calls(mesh_keys.len());
            }
            STEP_OUTLINE => {
                let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
                let depth_target = pass.write(DEPTH)?.target;
                let cache = self.cache.as_mut().expect("pipeline cache initialized");
                let _ = cache.outline_pipeline(context.device, color_target.format);
                let pipeline = cache
                    .outline_pipelines
                    .get(&color_target.format)
                    .expect("outline pipeline cached");
                let (scene_bg, mesh_keys) = self
                    .cached_view_bindings
                    .as_ref()
                    .expect("view GPU data prepared");

                let mut rpass = context
                    .encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("toon.inverted_hull"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: color_target.view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                            view: depth_target.view,
                            depth_ops: Some(wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            }),
                            stencil_ops: None,
                        }),
                        ..Default::default()
                    });
                rpass.set_viewport(
                    view.viewport.physical_x as f32,
                    view.viewport.physical_y as f32,
                    view.viewport.physical_width as f32,
                    view.viewport.physical_height as f32,
                    0.0,
                    1.0,
                );
                rpass.set_scissor_rect(
                    view.viewport.physical_x,
                    view.viewport.physical_y,
                    view.viewport.physical_width,
                    view.viewport.physical_height,
                );
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                let mut draws = 0usize;
                for (draw_index, (key, captured)) in mesh_keys.iter().zip(&self.draws).enumerate() {
                    if !captured.has_outline {
                        continue;
                    }
                    if let Some(cached) = self.meshes.get(key) {
                        rpass.set_vertex_buffer(0, cached.vb.slice(..));
                        rpass.set_index_buffer(cached.ib.slice(..), wgpu::IndexFormat::Uint32);
                        rpass.draw_indexed(
                            0..cached.index_count,
                            0,
                            draw_index as u32..draw_index as u32 + 1,
                        );
                        draws += 1;
                    }
                }
                drop(rpass);
                context.record_draw_calls(draws);
            }
            _ => {}
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.meshes.clear();
        self.cache = None;
        self.cached_view_bindings = None;
    }
}

// ============================================================================
// L2 COMPOSABLE POST-PROCESS: SHARED DEPTH/NORMAL INTERIOR CREASE + HALFTONE
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
struct InkUniform {
    ink_color_strength: [f32; 4], // xyz=ink color, w=crease strength
    params: [f32; 4],             // x=halftone_strength, y=width, z=height, w=unused
}

const INK_POST_WGSL: &str = r#"
struct InkUniform {
    ink_color_strength: vec4<f32>,
    params: vec4<f32>,
};

@group(0) @binding(0) var scene_tex: texture_2d<f32>;
@group(0) @binding(1) var depth_tex: texture_depth_2d;
@group(0) @binding(2) var normal_tex: texture_2d<f32>;
@group(0) @binding(3) var<uniform> ink: InkUniform;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(3.0, 1.0),
    );
    var out: VsOut;
    out.clip = vec4<f32>(pos[vid], 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(ink.params.yz);
    let coord = clamp(vec2<i32>(input.clip.xy), vec2<i32>(0), dims - vec2<i32>(1));
    let c0 = textureLoad(scene_tex, coord, 0);

    let d_c = textureLoad(depth_tex, coord, 0);
    if d_c <= 0.00001 {
        // Sky background: leave clean and crisp without outlines or screentone.
        return c0;
    }

    var rgb = c0.rgb;

    // 1. Optional Comic Halftone (Ben-Day 45-degree rotated dot screen in linear shadow bands).
    let halftone = ink.params.x;
    if halftone > 0.01 {
        let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        let shadow_mask = smoothstep(0.36, 0.06, luma);
        if shadow_mask > 0.01 {
            let p = input.clip.xy;
            // Rotate 45 degrees and repeat every 6.0 pixels.
            let rot = vec2<f32>(p.x + p.y, p.y - p.x) * 0.70710678 / 6.0;
            let cell = fract(rot) - vec2<f32>(0.5);
            let dist = length(cell);
            let dot_radius = shadow_mask * 0.43;
            let dot_mask = 1.0 - smoothstep(dot_radius - 0.06, dot_radius + 0.06, dist);
            rgb = mix(rgb, rgb * 0.28 + ink.ink_color_strength.rgb * 0.35, dot_mask * halftone * 0.90);
        }
    }

    // 2. Interior architectural crease detection from shared `"3d.depth"` & `"3d.normal"`.
    let crease_strength = ink.ink_color_strength.w;
    if crease_strength > 0.01 {
        let p_tl = clamp(coord + vec2<i32>(-1, -1), vec2<i32>(0), dims - vec2<i32>(1));
        let p_tr = clamp(coord + vec2<i32>( 1, -1), vec2<i32>(0), dims - vec2<i32>(1));
        let p_bl = clamp(coord + vec2<i32>(-1,  1), vec2<i32>(0), dims - vec2<i32>(1));
        let p_br = clamp(coord + vec2<i32>( 1,  1), vec2<i32>(0), dims - vec2<i32>(1));

        let d_tl = textureLoad(depth_tex, p_tl, 0);
        let d_tr = textureLoad(depth_tex, p_tr, 0);
        let d_bl = textureLoad(depth_tex, p_bl, 0);
        let d_br = textureLoad(depth_tex, p_br, 0);
        let depth_grad = abs(d_tl - d_br) + abs(d_tr - d_bl);
        let depth_edge = smoothstep(d_c * 0.065, d_c * 0.16, depth_grad);

        let n_tl = textureLoad(normal_tex, p_tl, 0).xyz;
        let n_tr = textureLoad(normal_tex, p_tr, 0).xyz;
        let n_bl = textureLoad(normal_tex, p_bl, 0).xyz;
        let n_br = textureLoad(normal_tex, p_br, 0).xyz;
        let normal_grad = length(n_tl - n_br) + length(n_tr - n_bl);
        let normal_edge = smoothstep(0.45, 0.92, normal_grad);

        // Gently attenuate distant interior lines so far rock silhouettes stay crisp.
        let dist_fade = clamp(d_c * 38.0, 0.25, 1.0);
        let ink_mask = max(depth_edge * 0.9, normal_edge * 0.72) * crease_strength * dist_fade;
        rgb = mix(rgb, ink.ink_color_strength.rgb, clamp(ink_mask, 0.0, 0.88));
    }

    return vec4<f32>(rgb, c0.a);
}
"#;

/// L2 `PostProcessPass` reading shared `"3d.depth"` and `"3d.normal"` from `ToonShrinePipeline`.
pub struct InkCreasePostProcess {
    target: RenderTarget,
    settings: ToonSettings,
    pipelines: HashMap<wgpu::TextureFormat, (wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
}

impl InkCreasePostProcess {
    pub const PASS_ID: PassId = PassId("toon.ink_crease");

    pub fn new(target: RenderTarget) -> Self {
        Self {
            target,
            settings: ToonSettings::new(ToonStyle::AnimeCel, TimeOfDay::Noon),
            pipelines: HashMap::new(),
        }
    }

    fn pipeline_for(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &(wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        self.pipelines.entry(format).or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("toon_shrine.ink_post.shader"),
                source: wgpu::ShaderSource::Wgsl(INK_POST_WGSL.into()),
            });
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("toon_shrine.ink_post.bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Depth,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("toon_shrine.ink_post.pl"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("toon_shrine.ink_post.pipeline"),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
            (pipeline, bgl)
        })
    }
}

impl PostProcessPass for InkCreasePostProcess {
    fn required_view_transients(&self) -> &[&'static str] {
        &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
    }

    fn plan(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        _extent: Extent2d,
        _device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if frame.logical_target() != self.target {
            return Ok(None);
        }
        let active = world
            .get_resource::<ToonSettings>()
            .is_none_or(|s| s.outlines_enabled || s.style == ToonStyle::ComicHalftone);
        Ok(active.then(Vec::new))
    }

    fn prepare(&mut self, world: &World, _frame: &RenderFramePacket) {
        if let Some(settings) = world.get_resource::<ToonSettings>() {
            self.settings = settings.clone();
        }
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let color_in = pass.read(0)?.target;
        let depth_in = pass.read(1)?.target;
        let normal_in = pass.read(2)?.target;
        let color_out = pass.write(0)?.target;
        let metadata = context
            .frame
            .views()
            .iter()
            .rev()
            .find_map(|view| context.view_frame_context_3d(view.id))
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing Toon Shrine 3D view metadata",
            ))?;
        let extent = metadata.attachment_extent;
        if extent != color_out.extent {
            return Err(WgpuRenderError::InvalidTarget(
                "Toon Shrine 3D view metadata extent mismatch",
            ));
        }

        let preset = self.settings.time_of_day.lighting();
        let crease_strength = if !self.settings.outlines_enabled {
            0.0
        } else if self.settings.style == ToonStyle::SoftGhibli {
            0.48
        } else {
            0.88
        };
        let halftone = if self.settings.style == ToonStyle::ComicHalftone {
            1.0
        } else {
            0.0
        };
        let uniform = InkUniform {
            ink_color_strength: [
                preset.ink_color.x,
                preset.ink_color.y,
                preset.ink_color.z,
                crease_strength,
            ],
            params: [halftone, extent.width as f32, extent.height as f32, 0.0],
        };
        let ub = context.upload_buffer(
            "toon_shrine.ink_post.ub",
            wgpu::BufferUsages::UNIFORM,
            raw_bytes(std::slice::from_ref(&uniform)),
        )?;

        let format = color_out.format;
        let _ = self.pipeline_for(context.device, format);
        let (pipeline, bgl) = self
            .pipelines
            .get(&format)
            .expect("ink post pipeline cached");
        let bg = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("toon_shrine.ink_post.bg"),
                layout: bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(color_in.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(depth_in.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(normal_in.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: ub.as_entire_binding(),
                    },
                ],
            });

        let mut rpass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("toon.ink_crease"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_out.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, &bg, &[]);
        rpass.draw(0..3, 0..1);
        drop(rpass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipelines.clear();
    }
}
