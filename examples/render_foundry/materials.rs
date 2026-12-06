//! Authored Wave 3 materials shared by scene setup and the startup pipeline inventory.

use std::{error::Error, sync::Arc};

use nara::{
    asset::{
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        model::{Material3dAsset, Material3dAssetError},
    },
    prelude::{
        Component, Material3d, Material3dOptions, MaterialParameters, StandardMaterial, Vec3,
    },
    render_core::{
        material::{MaterialParameterLayout, PsoAlphaMode, PsoPassMask, compile_material_3d_wesl},
        shader::WeslSource,
    },
    render3d::{Material3dShaderAsset, MaterialLayoutTier},
};

use crate::prewarm::FoundryPrewarm;

const REACTOR_MATERIAL_WESL: &str = include_str!("materials/reactor_core.3d.wesl");
const PLASMA_PALETTE_WESL: &str = include_str!("materials/plasma_palette.wesl");
pub const HARMONIC_CHANNELS: usize = 12;
pub const CONTAINMENT_CUTOFF: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, MaterialParameters)]
#[material(crate = "nara::render3d::material")]
struct ReactorMaterialParams {
    #[material(id = "foundry.reactor.pulse_color")]
    pulse_color: Vec3,
    #[material(id = "foundry.reactor.scan_density")]
    scan_density: f32,
}

#[derive(Clone, Copy, Component)]
pub enum AnimatedDisplay {
    Diagnostic,
    Harmonics,
}

impl AnimatedDisplay {
    pub fn update(
        self,
        material: &mut StandardMaterial,
        time: f32,
    ) -> Result<(), Material3dAssetError> {
        let phase = match self {
            Self::Diagnostic => (time * 0.65).rem_euclid(4.0),
            Self::Harmonics => time,
        };
        // Both display hooks consume emissive.x as a clock before producing the emission.
        // Stock surface data streams each frame while custom bind groups stay resident.
        let mut surface = material.0.descriptor().clone();
        surface.emissive = Vec3::X * phase;
        material.0 = Arc::new(Material3dAsset::new(surface)?);
        Ok(())
    }
}

pub struct FoundryMaterials {
    pub reactor: Material3d,
    pub containment: Material3d,
    pub prism: Material3d,
    pub diagnostic: Material3d,
    pub harmonics: Material3d,
}

impl FoundryMaterials {
    pub fn new() -> Result<(Self, FoundryPrewarm), Box<dyn Error>> {
        let params = ReactorMaterialParams {
            pulse_color: Vec3::new(0.12, 0.72, 1.18),
            scan_density: 13.0,
        };
        let reactor = compile(
            "materials/reactor_core.3d.wesl",
            REACTOR_MATERIAL_WESL,
            Material3dOptions {
                // The displacement harmonics sum to at most 0.110 world units.
                vertex_bounds_padding: 0.13,
                ..Default::default()
            },
            Some(&ReactorMaterialParams::parameter_layout()?),
        )?;
        let containment = compile(
            "materials/containment.3d.wesl",
            include_str!("materials/containment.3d.wesl"),
            Material3dOptions::default(),
            None,
        )?;
        let lean = Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            ..Default::default()
        };
        let prism = compile(
            "materials/plasma_prism.3d.wesl",
            include_str!("materials/plasma_prism.3d.wesl"),
            Material3dOptions {
                uses_scene_color: true,
                ..lean
            },
            None,
        )?;
        let diagnostic = compile(
            "materials/diagnostic.3d.wesl",
            include_str!("materials/diagnostic.3d.wesl"),
            lean,
            None,
        )?;
        let harmonics = compile(
            "materials/harmonics.3d.wesl",
            include_str!("materials/harmonics.3d.wesl"),
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                ..Default::default()
            },
            None,
        )?;

        let mut diagnostic_material = Material3d::from_cooked(&diagnostic);
        diagnostic_material.set_custom_image_array(4, diagnostic_layers()?)?;
        diagnostic_material.set_custom_sampler(5, SamplerDescriptor::LINEAR_CLAMP)?;

        let mut harmonic_material = Material3d::from_cooked(&harmonics);
        harmonic_material.set_storage_bytes(harmonic_coefficients())?;

        let materials = Self {
            reactor: Material3d::from_cooked_parameters(&reactor, &params)?,
            containment: Material3d::from_cooked(&containment),
            prism: Material3d::from_cooked(&prism),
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

fn compile(
    path: &str,
    source: &str,
    options: Material3dOptions,
    layout: Option<&MaterialParameterLayout>,
) -> Result<Material3dShaderAsset, nara::render_core::material::Material3dShaderError> {
    let shader =
        compile_material_3d_wesl(WeslSource::new(path, source), layout, options, |path, _| {
            if path == "materials/plasma_palette.wesl" {
                Ok(PLASMA_PALETTE_WESL.to_owned())
            } else {
                Err(format!("unexpected Foundry shader import: {path}"))
            }
        })?;
    Ok(Material3dShaderAsset::from_compiled(shader))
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
