//! The mill's six finishes share two shader programs. Only their small typed uniforms animate.
use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};
use nara::{
    asset::{AssetSlot, model::TextureUvSet},
    prelude::*,
};
#[path = "textures.rs"]
mod textures;
pub(crate) use textures::ground_layer;

#[derive(Clone, Copy, Debug, PartialEq, MaterialParameters)]
struct Paint {
    #[material(id = "mill.shadow")]
    shadow_tint: Vec4,
    #[material(id = "mill.weather")]
    weather: Vec4,
    #[material(id = "mill.surface")]
    surface: Vec4,
    #[material(id = "mill.tint")]
    tint: Vec4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Finish {
    Cedar,
    Tile,
    Lime,
    Granite,
    Copper,
    Sheet,
    Lantern,
    Shoji,
    Oak,
    Iron,
    Race,
    Canopy,
    Eave,
}
impl Finish {
    const ALL: [Self; 13] = [
        Self::Cedar,
        Self::Tile,
        Self::Lime,
        Self::Granite,
        Self::Copper,
        Self::Sheet,
        Self::Lantern,
        Self::Shoji,
        Self::Oak,
        Self::Iron,
        Self::Race,
        Self::Canopy,
        Self::Eave,
    ];
    fn parameters(self, c: &SeasonClimate) -> Paint {
        use Finish::*;
        let (surface, tint) = match self {
            Cedar => ([0.91, 0.42, 0.47, 0.0], [1.0, 0.96, 0.9, 0.0]),
            Oak => ([0.47, 0.14, 0.55, 0.0], [0.57, 0.49, 0.44, 0.0]),
            Tile => ([1.38, 0.2, 0.3, 0.17], [0.89, 0.98, 1.09, 0.0]),
            Eave => ([1.38, 0.2, 0.3, 0.17], [0.83, 0.92, 1.03, -1.0]),
            Lime => ([0.16, 0.08, 0.12, 0.0], [1.0, 1.0, 0.97, 0.0]),
            Granite => ([1.17, 0.93, 0.38, 0.0], [1.0, 1.0, 1.0, 0.0]),
            Copper => ([0.56, 0.08, 0.23, 0.0], [1.0, 1.0, 1.0, 0.0]),
            Iron => ([0.63, 0.12, 0.18, 0.0], [0.22, 0.35, 0.47, 0.0]),
            Race => ([0.0; 4], [1.0; 4]),
            Canopy => ([0.0; 4], [1.0, 1.0, 1.0, 0.0]),
            Sheet => ([0.23, 0.0, 0.0, 0.0], [1.0, 0.99, 0.94, 0.0]),
            Lantern => ([0.08, 0.0, 0.0, 0.0], [1.0, 0.61, 0.32, 1.0]),
            Shoji => ([0.15, 0.0, 0.0, 0.0], [0.98, 0.84, 0.67, 0.26]),
        };
        Paint {
            surface: surface.into(),
            tint: tint.into(),
            shadow_tint: c.sky_shadow_tint.extend(c.surface_targets.snow),
            weather: Vec4::new(
                0.9 + c.moisture * 0.4,
                0.52 + c.moisture * 0.46,
                0.94 + 0.08 * c.weights[3],
                0.19 * c.lantern_intensity,
            ),
        }
    }
}

fn program_options(paper: bool) -> Material3dOptions {
    Material3dOptions {
        tier: if paper {
            MaterialLayoutTier::FullPbr
        } else {
            MaterialLayoutTier::LeanPbr
        },
        uses_scene_color: paper,
        vertex_bounds_padding: if paper { 0.16 } else { 0.34 },
    }
}

fn program(paper: bool, climate: &SeasonClimate) -> DemoResult<ShaderMaterial3d> {
    let src = if paper {
        include_str!("shaders/washi_transmission.3d.wgsl")
    } else {
        include_str!("shaders/ghibli_surface.3d.wgsl")
    };
    Ok(ShaderMaterial3d::from_parameters_with_options(
        src,
        &Finish::Cedar.parameters(climate),
        program_options(paper),
    )?)
}

struct Swatch {
    stock: StandardMaterial,
    hook: ShaderMaterial3d,
    last: Paint,
    draws: Vec<Entity>,
}
#[derive(Resource)]
pub struct GhibliMaterialPalette(Vec<Swatch>);

pub(crate) fn dress(world: &mut World, entity: Entity, kind: Finish) {
    let mut palette = world.resource_mut::<GhibliMaterialPalette>();
    let swatch = &mut palette.0[kind as usize];
    swatch.draws.push(entity);
    let hook = swatch.hook.clone();
    let stock = swatch.stock.clone();
    world.entity_mut(entity).insert(hook);
    if kind != Finish::Canopy {
        world.entity_mut(entity).insert(stock);
    }
}

fn binding(texture: AssetSlot<ImageAsset>) -> TextureBinding3d {
    TextureBinding3d {
        texture: TextureRef::Image(texture),
        uv_set: TextureUvSet::Uv0,
        uv_transform: Default::default(),
        sampler: SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::Repeat,
            ..Default::default()
        },
    }
}

pub fn build_material_palette(world: &mut World, climate: &SeasonClimate) -> DemoResult<()> {
    use Finish::*;
    let solid = program(false, climate)?;
    let paper = program(true, climate)?;
    world.init_resource::<AssetServer>();
    let mut finishes = Vec::new();
    for index in 0..6 {
        let [base, normal, orm] = textures::synthesize(index)?;
        finishes.push(
            StandardMaterial::default()
                .base_color_texture(binding(base))
                .normal_map(binding(normal))
                .metallic_roughness_texture(binding(orm.clone()))
                .occlusion_texture(binding(orm))
                .metallic(1.0)
                .roughness(1.0)
                .double_sided(matches!(index, 1 | 5)),
        );
    }
    let mut swatches = Vec::new();
    for kind in Finish::ALL {
        let stock = match kind {
            Sheet | Shoji | Lantern => finishes[5].clone(),
            Oak => finishes[0].clone(),
            Eave => finishes[1].clone(),
            Iron => finishes[4].clone(),
            Race => StandardMaterial::default().double_sided(true),
            Canopy => StandardMaterial::default(),
            _ => finishes[kind as usize].clone(),
        };
        let mut hook = if matches!(kind, Sheet | Shoji | Lantern) {
            paper.clone()
        } else {
            solid.clone()
        };
        let last = kind.parameters(climate);
        hook.set_parameters(&last)?;
        swatches.push(Swatch {
            stock,
            hook,
            last,
            draws: Vec::new(),
        });
    }
    world.insert_resource(GhibliMaterialPalette(swatches));
    Ok(())
}

pub fn sync_material_palette(world: &mut World, _ctrl: &SeasonController, climate: &SeasonClimate) {
    world.resource_scope(|world, mut palette: Mut<GhibliMaterialPalette>| {
        for kind in Finish::ALL {
            let next = kind.parameters(climate);
            let swatch = &mut palette.0[kind as usize];
            if swatch.last == next || swatch.draws.is_empty() {
                continue;
            }
            swatch
                .hook
                .set_parameters(&next)
                .expect("validated paint layout");
            swatch.last = next;
            for &id in &swatch.draws {
                if let Some(mut material) = world.get_mut::<ShaderMaterial3d>(id) {
                    *material = swatch.hook.clone();
                }
            }
        }
    });
}

#[test]
fn compile_full_pbr_programs() -> DemoResult<()> {
    let climate = SeasonController::default().climate();
    for paper in [false, true] {
        program(paper, &climate)?;
    }
    Ok(())
}

#[cfg(all(test, feature = "shader-wesl"))]
#[test]
fn wgsl_matches_wesl_lowering() -> DemoResult<()> {
    use nara::{
        pbr_shader::{compile_material_3d, compile_material_3d_wesl},
        render_core::shader::WeslSource,
    };

    fn canonical_functions(tail: &str) -> Vec<String> {
        let mut stripped = String::from("\n");
        for line in tail.lines() {
            stripped.push_str(line.split("//").next().unwrap_or(""));
            stripped.push('\n');
        }
        let mut fns: Vec<String> = stripped
            .split("\nfn ")
            .skip(1)
            .map(|body| {
                let mut tokens = vec!["fn"];
                tokens.extend(body.split_whitespace());
                tokens.join(" ")
            })
            .collect();
        fns.sort();
        fns
    }

    let layout = Paint::parameter_layout()?;
    for (paper, virtual_path, src) in [
        (
            false,
            "shaders/ghibli_surface.3d.wesl",
            include_str!("shaders/ghibli_surface.3d.wgsl"),
        ),
        (
            true,
            "shaders/washi_transmission.3d.wesl",
            include_str!("shaders/washi_transmission.3d.wgsl"),
        ),
    ] {
        let options = program_options(paper);
        let wgsl = compile_material_3d(src, Some(&layout), options)?;
        let wesl = compile_material_3d_wesl(
            WeslSource::new(virtual_path, src),
            Some(&layout),
            options,
            |import, _| Err(format!("unexpected import {import}")),
        )?;
        assert_eq!(wgsl.options(), wesl.options());
        assert_eq!(wgsl.hooks(), wesl.hooks());
        assert_eq!(wgsl.view_resources(), wesl.view_resources());
        assert_eq!(wgsl.resource_layout(), wesl.resource_layout());
        assert_eq!(wgsl.generated_parameters(), wesl.generated_parameters());
        assert_eq!(wgsl.parameter_layout(), wesl.parameter_layout());
        // The generated PBR preamble must be byte-identical; WESL's AST printer strips comments,
        // normalizes whitespace/newlines, and sorts top-level functions alphabetically in the tail.
        let wgsl_preamble = wgsl
            .source()
            .trim_end()
            .strip_suffix(src.trim_end())
            .expect("authored WGSL appended verbatim");
        assert!(
            wesl.source().starts_with(wgsl_preamble),
            "{virtual_path} generated preamble mismatch"
        );
        let wesl_tail = &wesl.source()[wgsl_preamble.len()..];
        assert_eq!(
            canonical_functions(src),
            canonical_functions(wesl_tail),
            "{virtual_path} lowered hook body mismatch"
        );
    }
    Ok(())
}
