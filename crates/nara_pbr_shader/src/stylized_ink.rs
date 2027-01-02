//! Stylized PBR-Ink (新中式写意三渲二) material preset and WGSL/WESL hook generator.
//!
//! Uses zero extra textures or samplers, reusing all stock PBR bindings so WebGPU Core
//! budgets stay completely intact.

#[cfg(feature = "shader-wesl")]
use crate::compile_material_3d_wesl;
#[cfg(feature = "shader-reflect")]
use crate::{CompiledMaterial3d, Material3dOptions, ShaderCompileError, compile_material_3d};
#[cfg(feature = "shader-wesl")]
use nara_render_frame::shader::WeslSource;

/// Configures a zero-extra-binding Stylized PBR-Ink lighting hook preset for [`ShaderMaterial3d`](crate::CompiledMaterial3d).
///
/// Combines a stepped cel-PBR diffuse ramp with warm/cool shadow shift, subtle procedural paper
/// grain on terminators, shadow-gated Fresnel rim lighting, and preserved PBR metallic/silk
/// specular highlights.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StylizedInkMaterialPreset3d {
    /// Number of stepped cel bands across the diffuse ramp (`>= 1.0`).
    pub steps: f32,
    /// Smoothstep feather width around each band transition (`0.005..=0.49`).
    pub softness: f32,
    /// Linear RGB tint applied in cool/warm shadow bands.
    pub shadow_tint: [f32; 3],
    /// Linear RGB tint applied in fully lit bands.
    pub lit_tint: [f32; 3],
    /// Linear RGB tint of the shadow-gated Fresnel rim highlight.
    pub rim_color: [f32; 3],
    /// Fresnel exponent controlling rim sharpness (`>= 0.5`).
    pub rim_power: f32,
    /// Intensity multiplier for the Fresnel rim (`>= 0.0`).
    pub rim_strength: f32,
    /// Multiplier on stock PBR GGX specular highlights (`>= 0.0`).
    pub specular_boost: f32,
    /// World-space ink/paper grain perturbation along cel terminators (`0.0..=0.5`).
    pub paper_grain_strength: f32,
    /// Spatial frequency of the procedural paper grain in cycles per meter (`>= 0.01`).
    pub paper_grain_scale: f32,
    /// Tint applied to indirect ambient irradiance for warm/cool stylized harmony.
    pub ambient_tint: [f32; 3],
}

impl Default for StylizedInkMaterialPreset3d {
    fn default() -> Self {
        Self::cel_armor()
    }
}

impl StylizedInkMaterialPreset3d {
    /// Crisp 3-band stylized Chinese cel-PBR armor: cool indigo shadows, warm ivory highlights,
    /// gilded Fresnel rim, and full metallic GGX specular retention.
    #[must_use]
    pub const fn cel_armor() -> Self {
        Self {
            steps: 3.0,
            softness: 0.08,
            shadow_tint: [0.16, 0.24, 0.44],
            lit_tint: [1.06, 0.99, 0.90],
            rim_color: [0.96, 0.87, 0.68],
            rim_power: 3.2,
            rim_strength: 0.48,
            specular_boost: 1.15,
            paper_grain_strength: 0.04,
            paper_grain_scale: 6.0,
            ambient_tint: [0.80, 0.88, 1.04],
        }
    }

    /// Painterly 2-band ink-wash architecture for stone walls, lacquered beams, and tiled eaves.
    #[must_use]
    pub const fn ink_architecture() -> Self {
        Self {
            steps: 2.0,
            softness: 0.14,
            shadow_tint: [0.24, 0.28, 0.34],
            lit_tint: [1.02, 0.98, 0.92],
            rim_color: [0.82, 0.86, 0.90],
            rim_power: 4.0,
            rim_strength: 0.22,
            specular_boost: 0.85,
            paper_grain_strength: 0.08,
            paper_grain_scale: 3.5,
            ambient_tint: [0.88, 0.91, 0.96],
        }
    }

    /// Soft 3-band silk and brocade fabric with luminous rim sheen and gentle cel falloff.
    #[must_use]
    pub const fn silk_garment() -> Self {
        Self {
            steps: 3.0,
            softness: 0.16,
            shadow_tint: [0.28, 0.25, 0.38],
            lit_tint: [1.04, 1.00, 0.95],
            rim_color: [1.00, 0.92, 0.82],
            rim_power: 2.4,
            rim_strength: 0.55,
            specular_boost: 1.05,
            paper_grain_strength: 0.05,
            paper_grain_scale: 8.0,
            ambient_tint: [0.92, 0.90, 0.98],
        }
    }

    #[must_use]
    pub const fn with_steps(mut self, steps: f32) -> Self {
        self.steps = steps;
        self
    }

    #[must_use]
    pub const fn with_softness(mut self, softness: f32) -> Self {
        self.softness = softness;
        self
    }

    #[must_use]
    pub const fn with_shadow_tint(mut self, shadow_tint: [f32; 3]) -> Self {
        self.shadow_tint = shadow_tint;
        self
    }

    #[must_use]
    pub const fn with_lit_tint(mut self, lit_tint: [f32; 3]) -> Self {
        self.lit_tint = lit_tint;
        self
    }

    #[must_use]
    pub const fn with_rim(
        mut self,
        rim_color: [f32; 3],
        rim_power: f32,
        rim_strength: f32,
    ) -> Self {
        self.rim_color = rim_color;
        self.rim_power = rim_power;
        self.rim_strength = rim_strength;
        self
    }

    #[must_use]
    pub const fn with_specular_boost(mut self, specular_boost: f32) -> Self {
        self.specular_boost = specular_boost;
        self
    }

    #[must_use]
    pub const fn with_paper_grain(mut self, strength: f32, scale: f32) -> Self {
        self.paper_grain_strength = strength;
        self.paper_grain_scale = scale;
        self
    }

    #[must_use]
    pub const fn with_ambient_tint(mut self, ambient_tint: [f32; 3]) -> Self {
        self.ambient_tint = ambient_tint;
        self
    }

    fn sanitized(self) -> Self {
        let fin = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        let rgb = |c: [f32; 3], fallback: [f32; 3]| {
            [
                fin(c[0], fallback[0]).max(0.0),
                fin(c[1], fallback[1]).max(0.0),
                fin(c[2], fallback[2]).max(0.0),
            ]
        };
        let d = Self::cel_armor();
        Self {
            steps: fin(self.steps, d.steps).clamp(1.0, 12.0),
            softness: fin(self.softness, d.softness).clamp(0.005, 0.49),
            shadow_tint: rgb(self.shadow_tint, d.shadow_tint),
            lit_tint: rgb(self.lit_tint, d.lit_tint),
            rim_color: rgb(self.rim_color, d.rim_color),
            rim_power: fin(self.rim_power, d.rim_power).clamp(0.5, 16.0),
            rim_strength: fin(self.rim_strength, d.rim_strength).clamp(0.0, 8.0),
            specular_boost: fin(self.specular_boost, d.specular_boost).clamp(0.0, 8.0),
            paper_grain_strength: fin(self.paper_grain_strength, d.paper_grain_strength)
                .clamp(0.0, 0.5),
            paper_grain_scale: fin(self.paper_grain_scale, d.paper_grain_scale).clamp(0.01, 256.0),
            ambient_tint: rgb(self.ambient_tint, d.ambient_tint),
        }
    }

    /// Generates a `.3d.wesl` hook module importing `nara::pbr::stylized_ink`.
    #[must_use]
    pub fn to_wesl_source(&self) -> String {
        let p = self.sanitized();
        let [sr, sg, sb] = p.shadow_tint;
        let [lr, lg, lb] = p.lit_tint;
        let [rr, rg, rb] = p.rim_color;
        let [ar, ag, ab] = p.ambient_tint;
        format!(
            "import nara::pbr::stylized_ink::{{stylized_ink_paper_grain, stylized_ink_pbr_direct_grained}};

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {{
    let grain = stylized_ink_paper_grain(input.world_position, {scale:?}, {grain:?});
    let ink = stylized_ink_pbr_direct_grained(
        input.base_color,
        input.metallic,
        input.roughness,
        input.world_normal,
        input.view_direction,
        input.light_direction,
        input.light_radiance,
        input.shadow_visibility,
        grain,
        input.stock_specular * {spec:?},
        {steps:?},
        {softness:?},
        vec3f({sr:?}, {sg:?}, {sb:?}),
        vec3f({lr:?}, {lg:?}, {lb:?}),
        vec3f({rr:?}, {rg:?}, {rb:?}),
        {rim_power:?},
        {rim_strength:?},
    );
    return DirectLightingOutput(ink.diffuse, ink.specular);
}}

fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {{
    return IndirectLightingOutput(
        input.stock_diffuse * vec3f({ar:?}, {ag:?}, {ab:?}),
        input.stock_specular * {spec:?},
    );
}}
",
            scale = p.paper_grain_scale,
            grain = p.paper_grain_strength,
            spec = p.specular_boost,
            steps = p.steps,
            softness = p.softness,
            rim_power = p.rim_power,
            rim_strength = p.rim_strength,
        )
    }

    /// Generates a self-contained `.3d.wgsl` hook snippet usable without the `shader-wesl` feature.
    #[must_use]
    pub fn to_wgsl_source(&self) -> String {
        let p = self.sanitized();
        let [sr, sg, sb] = p.shadow_tint;
        let [lr, lg, lb] = p.lit_tint;
        let [rr, rg, rb] = p.rim_color;
        let [ar, ag, ab] = p.ambient_tint;
        format!(
            "fn stylized_ink_preset_grain(world_pos: vec3f) -> f32 {{
    let p = world_pos * {scale:?};
    let g1 = sin(dot(p, vec3f(12.9898, 78.233, 37.719)));
    let g2 = cos(dot(p, vec3f(39.346, 11.135, 83.155)));
    let fiber = fract(g1 * 43758.5453) * 0.5 + fract(g2 * 24634.6345) * 0.5;
    return (fiber - 0.5) * 2.0 * {grain:?};
}}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {{
    let grain = stylized_ink_preset_grain(input.world_position);
    let ndotl = dot(input.world_normal, input.light_direction);
    let clamped_ndotl = clamp(ndotl, 0.0, 1.0);
    let raw_shadow = clamp(input.shadow_visibility, 0.0, 1.0);
    let lit_gate = smoothstep(0.0, 0.04, clamped_ndotl) * raw_shadow;
    let grain_gate = smoothstep(0.02, 0.12, clamped_ndotl) * raw_shadow;
    let raw = clamp(clamped_ndotl * raw_shadow + grain * 0.5 * grain_gate, 0.0, 1.0);
    let band_count = max(floor({steps:?} + 0.5), 1.0);
    let feather = clamp({softness:?}, 0.005, 0.49);
    let scaled = raw * band_count;
    let idx = floor(scaled);
    let frac = scaled - idx;
    let step_t = smoothstep(0.5 - feather, 0.5 + feather, frac);
    let stepped = clamp((idx + step_t) / band_count, 0.0, 1.0);
    let edge_dist = frac - 0.5;
    let crispness = 1.0 - 2.0 * feather;
    let interior = smoothstep(0.01, 0.06, raw) * (1.0 - smoothstep(0.94, 0.99, raw));
    let terminator_ink = 1.0 - 0.09 * crispness * interior * exp(-20.0 * edge_dist * edge_dist);
    let ramp = mix(vec3f({sr:?}, {sg:?}, {sb:?}), vec3f({lr:?}, {lg:?}, {lb:?}), stepped)
        * terminator_ink
        * lit_gate;
    let metal = clamp(input.metallic, 0.0, 1.0);
    let rough = clamp(input.roughness, 0.045, 1.0);
    let diffuse = input.base_color * ((1.0 - metal) * 0.318309886) * ramp * input.light_radiance;
    let no_v = clamp(dot(input.world_normal, input.view_direction), 0.0, 1.0);
    let fresnel = pow(1.0 - no_v, {rim_power:?});
    let light_gate = smoothstep(-0.15, 0.45, ndotl) * raw_shadow;
    let rim = vec3f({rr:?}, {rg:?}, {rb:?}) * (fresnel * light_gate * {rim_strength:?})
        * input.light_radiance
        * (0.35 + 0.65 * (1.0 - rough));
    return DirectLightingOutput(diffuse, input.stock_specular * {spec:?} + rim);
}}

fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {{
    return IndirectLightingOutput(
        input.stock_diffuse * vec3f({ar:?}, {ag:?}, {ab:?}),
        input.stock_specular * {spec:?},
    );
}}
",
            scale = p.paper_grain_scale,
            grain = p.paper_grain_strength,
            steps = p.steps,
            softness = p.softness,
            rim_power = p.rim_power,
            rim_strength = p.rim_strength,
            spec = p.specular_boost,
        )
    }

    /// Compiles this preset directly to a [`CompiledMaterial3d`] via the WGSL hook path.
    #[cfg(feature = "shader-reflect")]
    pub fn compile_wgsl(
        &self,
        options: Material3dOptions,
    ) -> Result<CompiledMaterial3d, ShaderCompileError> {
        compile_material_3d(&self.to_wgsl_source(), None, options)
    }

    /// Lowers and compiles this preset via `import nara::pbr::stylized_ink`.
    #[cfg(feature = "shader-wesl")]
    pub fn compile_wesl(
        &self,
        options: Material3dOptions,
    ) -> Result<CompiledMaterial3d, ShaderCompileError> {
        let source = self.to_wesl_source();
        compile_material_3d_wesl(
            WeslSource::new("materials/stylized_ink_preset.3d.wesl", &source),
            None,
            options,
            |path, _| {
                Err(format!(
                    "unexpected project import '{path}' in builtin preset"
                ))
            },
        )
    }
}
