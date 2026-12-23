//! Authored Wave 3 materials shared by scene setup and the startup pipeline inventory.

use std::error::Error;

use nara::{
    asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    pbr_shader::{
        Material3dOptions, MaterialLayoutTier, PsoAlphaMode, PsoPassMask, Shader3dAsset,
        compile_material_3d,
    },
    prelude::{MaterialParameters, ShaderMaterial3d, Vec3},
    render_core::material::MaterialParameterLayout,
};

use crate::prewarm::FoundryPrewarm;

const REACTOR_GENERATED_HEADER: &str =
    "// Generated from reactor_core.3d.wesl; keep in sync with the shader-wesl parity test.\n";
const REACTOR_MATERIAL_WGSL: &str = include_str!("materials/reactor_core.3d.wgsl");
const CONTAINMENT_MATERIAL_WGSL: &str = include_str!("materials/containment.3d.wgsl");
const PLASMA_PRISM_MATERIAL_WGSL: &str = include_str!("materials/plasma_prism.3d.wgsl");
const DIAGNOSTIC_MATERIAL_WGSL: &str = include_str!("materials/diagnostic.3d.wgsl");
const HARMONICS_MATERIAL_WGSL: &str = include_str!("materials/harmonics.3d.wgsl");
pub const HARMONIC_CHANNELS: usize = 12;
pub const CONTAINMENT_CUTOFF: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, MaterialParameters)]
struct ReactorMaterialParams {
    #[material(id = "foundry.reactor.pulse_color")]
    pulse_color: Vec3,
    #[material(id = "foundry.reactor.scan_density")]
    scan_density: f32,
}

pub struct FoundryMaterials {
    pub reactor: ShaderMaterial3d,
    pub containment: ShaderMaterial3d,
    pub prism: ShaderMaterial3d,
    pub diagnostic: ShaderMaterial3d,
    pub harmonics: ShaderMaterial3d,
}

impl FoundryMaterials {
    pub fn new() -> Result<(Self, FoundryPrewarm), Box<dyn Error>> {
        let params = ReactorMaterialParams {
            pulse_color: Vec3::new(0.12, 0.72, 1.18),
            scan_density: 13.0,
        };
        let reactor = compile(
            strip_reactor_header(REACTOR_MATERIAL_WGSL),
            reactor_options(),
            Some(&ReactorMaterialParams::parameter_layout()?),
        )?;
        let containment = compile(
            CONTAINMENT_MATERIAL_WGSL,
            Material3dOptions::default(),
            None,
        )?;
        let lean = lean_options();
        let prism = compile(PLASMA_PRISM_MATERIAL_WGSL, prism_options(), None)?;
        let diagnostic = compile(DIAGNOSTIC_MATERIAL_WGSL, lean, None)?;
        let harmonics = compile(HARMONICS_MATERIAL_WGSL, harmonics_options(), None)?;

        let mut diagnostic_material = ShaderMaterial3d::from_cooked(&diagnostic);
        diagnostic_material.set_custom_image_array(4, diagnostic_layers()?)?;
        diagnostic_material.set_custom_sampler(5, SamplerDescriptor::LINEAR_CLAMP)?;

        let mut harmonic_material = ShaderMaterial3d::from_cooked(&harmonics);
        harmonic_material.set_storage_bytes(harmonic_coefficients())?;

        let materials = Self {
            reactor: ShaderMaterial3d::from_cooked_parameters(&reactor, &params)?,
            containment: ShaderMaterial3d::from_cooked(&containment),
            prism: ShaderMaterial3d::from_cooked(&prism),
            diagnostic: diagnostic_material,
            harmonics: harmonic_material,
        };
        let mesh = PsoPassMask::MESH | PsoPassMask::WIREFRAME;
        let depth = mesh | PsoPassMask::DEPTH;
        let coverage = depth | PsoPassMask::SHADOW | PsoPassMask::OUTLINE;
        let prewarm = FoundryPrewarm::new([
            (
                "reactor_core",
                reactor,
                PsoAlphaMode::Opaque,
                false,
                coverage,
            ),
            (
                "containment",
                containment,
                PsoAlphaMode::Mask,
                true,
                coverage,
            ),
            ("plasma_prism", prism, PsoAlphaMode::Opaque, false, mesh),
            ("diagnostic", diagnostic, PsoAlphaMode::Opaque, false, depth),
            ("harmonics", harmonics, PsoAlphaMode::Opaque, false, depth),
        ])?;
        Ok((materials, prewarm))
    }
}

fn reactor_options() -> Material3dOptions {
    Material3dOptions {
        // The displacement harmonics sum to at most 0.110 world units.
        vertex_bounds_padding: 0.13,
        ..Default::default()
    }
}

fn lean_options() -> Material3dOptions {
    Material3dOptions {
        tier: MaterialLayoutTier::LeanPbr,
        ..Default::default()
    }
}

fn prism_options() -> Material3dOptions {
    Material3dOptions {
        uses_scene_color: true,
        ..lean_options()
    }
}

fn harmonics_options() -> Material3dOptions {
    Material3dOptions {
        tier: MaterialLayoutTier::UnlitCustom,
        ..Default::default()
    }
}

fn strip_reactor_header(source: &str) -> &str {
    let header_line = REACTOR_GENERATED_HEADER.trim_end_matches('\n');
    source
        .strip_prefix(header_line)
        .and_then(|rest| {
            rest.strip_prefix("\r\n")
                .or_else(|| rest.strip_prefix('\n'))
        })
        .unwrap_or(source)
}

fn compile(
    source: &str,
    options: Material3dOptions,
    layout: Option<&MaterialParameterLayout>,
) -> Result<Shader3dAsset, nara::pbr_shader::ShaderCompileError> {
    let shader = compile_material_3d(source, layout, options)?;
    Ok(Shader3dAsset::from_compiled(shader))
}

fn harmonic_coefficients() -> Vec<u8> {
    // Binding 1 holds tightly packed vec4f records with gain, phase, overtone frequency and hue.
    // The shared reactor clock drives the envelope in the shader while the buffer stays resident.
    (0..HARMONIC_CHANNELS)
        .flat_map(|index| {
            let channel = index as f32;
            let hue = channel / (HARMONIC_CHANNELS - 1) as f32;
            let gain = 0.84 - 0.26 * hue + 0.12 * (channel * 1.83).sin();
            [gain, channel * 0.49, 3.9 + channel * 0.22, hue]
        })
        .flat_map(f32::to_le_bytes)
        .collect()
}

fn diagnostic_layers() -> Result<Vec<ImageAsset>, nara::asset::image::ImageAssetCreateError> {
    const WIDTH: u32 = 192;
    const HEIGHT: u32 = 112;
    let extent = ImageExtent::new(WIDTH, HEIGHT);
    let colors: [[u8; 3]; 4] = [
        [57, 230, 249],
        [255, 175, 60],
        [104, 247, 173],
        [185, 121, 255],
    ];
    colors
        .into_iter()
        .enumerate()
        .map(|(page, color)| {
            let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let x = x as i32;
                    let y = y as i32;
                    let key = ((12..20).contains(&y) && (12..46).contains(&x))
                        || ((15..18).contains(&y) && (51..91).contains(&x) && x % 8 < 5);
                    let footer = (94..100).contains(&y) && (14..178).contains(&x) && x % 13 < 8;
                    let plot = (14..178).contains(&x) && (31..86).contains(&y);
                    let line = match page {
                        0 => {
                            let phase = (x - 14) as f32 * 0.09;
                            let center = 59.0 + 14.0 * phase.sin() + 5.0 * (phase * 2.5).sin();
                            (y as f32 - center).abs() < 2.2
                        }
                        1 => (x - 14 - (y - 58).abs()).rem_euclid(43) < 11,
                        2 => {
                            let column = (x - 14) / 10;
                            let height = 10 + (column * 31 + column * column * 7).rem_euclid(43);
                            (x - 14) % 10 < 6 && 85 - y < height && y % 8 < 6
                        }
                        _ => (x + y * 3).rem_euclid(28) < 7 && (x - y * 2).rem_euclid(34) < 21,
                    };
                    let frame = (x == 8 || x == 183) && (8..104).contains(&y)
                        || (y == 8 || y == 103) && (8..184).contains(&x);
                    let grid = plot && ((x - 14) % 16 == 0 || (y - 31) % 11 == 0);
                    let gain = if key || plot && line {
                        1.0
                    } else if footer || frame {
                        0.50
                    } else if grid {
                        0.27
                    } else {
                        0.08
                    };
                    pixels.extend(color.map(|c| (f32::from(c) * gain) as u8));
                    pixels.push(255);
                }
            }
            ImageAsset::new(extent, ImageFormat::Rgba8, ImageColorSpace::Srgb, pixels)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foundry_materials_compile_without_wesl() {
        FoundryMaterials::new().expect("Foundry WGSL materials compile cleanly");
    }

    #[cfg(feature = "shader-wesl")]
    #[test]
    fn lowered_reactor_core_matches_wesl() {
        use nara::{pbr_shader::compile_material_3d_wesl, render_core::shader::WeslSource};

        let layout = ReactorMaterialParams::parameter_layout().expect("reactor layout");
        let options = reactor_options();
        let wesl = include_str!("materials/reactor_core.3d.wesl").replace("\r\n", "\n");
        let palette = include_str!("materials/plasma_palette.wesl").replace("\r\n", "\n");
        let expected = compile_material_3d_wesl(
            WeslSource::new("materials/reactor_core.3d.wesl", &wesl),
            Some(&layout),
            options,
            |path, _| {
                if path == "materials/plasma_palette.wesl" {
                    Ok(palette.clone())
                } else {
                    Err(format!("unexpected Foundry shader import: {path}"))
                }
            },
        )
        .expect("compile reactor_core.3d.wesl");

        let checked_in = REACTOR_MATERIAL_WGSL.replace("\r\n", "\n");
        let body = checked_in
            .strip_prefix(REACTOR_GENERATED_HEADER)
            .expect("reactor_core.3d.wgsl must begin with the generated header comment");
        let actual = compile_material_3d(body, Some(&layout), options)
            .expect("compile reactor_core.3d.wgsl");
        assert_eq!(actual.source(), expected.source());
        assert_eq!(actual.digest(), expected.digest());
    }

    #[cfg(feature = "shader-wesl")]
    #[test]
    fn pure_wgsl_materials_match_wesl() {
        use nara::{
            pbr_shader::compile_material_3d_wesl,
            render_core::shader::{WeslSource, lower_wesl},
        };

        for (path, source, options) in [
            (
                "materials/containment.3d.wesl",
                CONTAINMENT_MATERIAL_WGSL,
                Material3dOptions::default(),
            ),
            (
                "materials/plasma_prism.3d.wesl",
                PLASMA_PRISM_MATERIAL_WGSL,
                prism_options(),
            ),
            (
                "materials/diagnostic.3d.wesl",
                DIAGNOSTIC_MATERIAL_WGSL,
                lean_options(),
            ),
            (
                "materials/harmonics.3d.wesl",
                HARMONICS_MATERIAL_WGSL,
                harmonics_options(),
            ),
        ] {
            let normalized = source.replace("\r\n", "\n");
            assert!(
                !normalized.contains("import ") && !normalized.contains("@if"),
                "{path} must stay pure WGSL with no WESL directives"
            );
            let reject_import =
                |import: &str, _: usize| Err(format!("unexpected import {import} in {path}"));
            let expected = compile_material_3d_wesl(
                WeslSource::new(path, &normalized),
                None,
                options,
                reject_import,
            )
            .unwrap_or_else(|err| panic!("{path} WESL compile failed: {err}"));
            let actual = compile_material_3d(&normalized, None, options)
                .unwrap_or_else(|err| panic!("{path} WGSL compile failed: {err}"));
            // `wesl` AST pretty-printing strips comments and normalizes whitespace, float zeros,
            // and declaration order, so compare compiled interface metadata directly and confirm
            // `compile_material_3d` on `lower_wesl` output matches `compile_material_3d_wesl`
            // byte-for-byte in source and digest.
            assert_eq!(
                actual.options(),
                expected.options(),
                "options mismatch for {path}"
            );
            assert_eq!(
                actual.hooks(),
                expected.hooks(),
                "hooks mismatch for {path}"
            );
            assert_eq!(
                actual.resource_layout(),
                expected.resource_layout(),
                "resource_layout mismatch for {path}"
            );
            assert_eq!(
                actual.view_resources(),
                expected.view_resources(),
                "view_resources mismatch for {path}"
            );
            let lowered = lower_wesl(WeslSource::new(path, &normalized), reject_import)
                .unwrap_or_else(|err| panic!("{path} WESL lower failed: {err}"));
            let recompiled = compile_material_3d(lowered.wgsl(), None, options)
                .unwrap_or_else(|err| panic!("{path} lowered WGSL compile failed: {err}"));
            assert_eq!(
                recompiled.source(),
                expected.source(),
                "lowered source mismatch for {path}"
            );
            assert_eq!(
                recompiled.digest(),
                expected.digest(),
                "lowered digest mismatch for {path}"
            );
        }
    }
}
