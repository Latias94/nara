//! The mill's six finishes share two shader programs. Only their small typed uniforms animate.
use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};
use nara::{
    asset::{
        AssetProductRef,
        image::{AddressMode, SamplerDescriptor},
        model::{TextureBinding3d, TextureUvSet},
    },
    pbr_shader::{Material3dOptions, MaterialLayoutTier},
    prelude::*,
    render_core::shader::WeslSource,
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

fn program(paper: bool, climate: &SeasonClimate) -> DemoResult<Material3d> {
    let (name, src) = if paper {
        (
            "shaders/washi_transmission.3d.wesl",
            include_str!("shaders/washi_transmission.3d.wesl"),
        )
    } else {
        (
            "shaders/ghibli_surface.3d.wesl",
            include_str!("shaders/ghibli_surface.3d.wesl"),
        )
    };
    Ok(Material3d::from_wesl_parameters_with_options(
        WeslSource::new(name, src),
        &Finish::Cedar.parameters(climate),
        Material3dOptions {
            tier: MaterialLayoutTier::FullPbr,
            uses_scene_color: paper,
            vertex_bounds_padding: if paper { 0.16 } else { 0.34 },
        },
        |path, _| Err(format!("unexpected import {path}")),
    )?)
}

struct Swatch {
    stock: StandardMaterial,
    hook: Material3d,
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

fn binding(image: AssetProductRef) -> TextureBinding3d {
    TextureBinding3d {
        texture: image.into(),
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
    world.init_resource::<Assets<ImageAsset>>();
    let mut finishes = Vec::new();
    for index in 0..6 {
        let [base, normal, orm] = textures::synthesize(world, index)?;
        finishes.push(
            StandardMaterial::default()
                .base_color_texture(binding(base))
                .normal_map(binding(normal))
                .metallic_roughness_texture(binding(orm))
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
    for kind in Finish::ALL {
        let next = kind.parameters(climate);
        let index = kind as usize;
        let swatch = &world.resource::<GhibliMaterialPalette>().0[index];
        if swatch.last == next || swatch.draws.is_empty() {
            continue;
        }
        let mut palette = world.resource_mut::<GhibliMaterialPalette>();
        let swatch = &mut palette.0[index];
        swatch
            .hook
            .set_parameters(&next)
            .expect("validated paint layout");
        swatch.last = next;
        let updated = swatch.hook.clone();
        for i in 0..swatch.draws.len() {
            let id = world.resource::<GhibliMaterialPalette>().0[index].draws[i];
            if let Some(mut material) = world.get_mut::<Material3d>(id) {
                *material = updated.clone();
            }
        }
    }
}

#[test]
fn compile_full_pbr_programs() -> DemoResult<()> {
    let climate = SeasonController::default().climate();
    for paper in [false, true] {
        program(paper, &climate)?;
    }
    Ok(())
}
