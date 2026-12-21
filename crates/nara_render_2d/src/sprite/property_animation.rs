use nara_animation::{
    KeyframeValue, PreparedPropertyWrite, PropertyAnimationError, PropertyAppliers,
    SPRITE_COMPONENT_ID,
};
use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Color, Vec2, Vec4};
use nara_ecs::{DetectChangesMut, Entity, World};
use nara_scene::components::SpriteSource;

use super::{Sprite, SpriteAnchor, TextureRegion};

#[cfg(test)]
#[path = "../../tests/unit/sprite/property_animation/tests.rs"]
mod tests;

const ID: PluginId = PluginId::new("nara.sprite-property-animation");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
    .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic);

/// Registers typed `nara.Sprite` properties for animation players, graphs, and tweens.
/// Use Bool for `flip_x` and `flip_y`, I64 in the i32 range for `layer` and `sort_key`,
/// and Vec2 for the normalized `anchor`. The optional `texture_region` is one Vec4 of
/// normalized (min.x, min.y, size.x, size.y). A zero vector restores an absent region.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpritePropertyAnimationPlugin;

impl Plugin for SpritePropertyAnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::material_animation::register_material_animation(
            app,
            "2d",
            read_material,
        )?;
        app.init_resource::<PropertyAppliers>()?;
        app.world_mut()?
            .resource_mut::<PropertyAppliers>()
            .register_prepared_with_rest(
                SPRITE_COMPONENT_ID,
                |world, entity, path, value| {
                    let field = sprite_field(path.top_level_field(), value)
                        .map_err(|()| PropertyAnimationError::WrongValue(path.clone()))?;
                    prepare_sprite(world, entity, field)
                },
                |row, path, value| {
                    let handled = sprite_field(path.top_level_field(), value)
                        .map_err(|()| PropertyAnimationError::WrongValue(path.clone()))?
                        .is_some();
                    if handled && row.get::<SpriteSource>().is_none() {
                        return Err(PropertyAnimationError::MissingComponent(
                            SPRITE_COMPONENT_ID,
                        ));
                    }
                    Ok(handled)
                },
                |world, entity, path, authored| {
                    sprite_field(path.top_level_field(), authored)
                        .map_err(|()| PropertyAnimationError::WrongValue(path.clone()))?
                        .map(|field| read_sprite_rest(world, entity, field))
                        .transpose()
                },
            );
        Ok(())
    }
}

use crate::material::Material2dBinding;
use crate::mesh2d::{Mesh2d, Mesh2dMaterial, Mesh2dSource};
use nara_render_data::{
    MaterialAnimationTarget as Target, MaterialParameterValue as Value,
    material_animation::MaterialBinding,
};

fn read_material(world: &World, entity: Entity, target: &Target) -> MaterialBinding {
    let sprite = world.get::<Sprite>(entity);
    let mesh = world.get::<Mesh2d>(entity);
    let source = world.get::<SpriteSource>(entity);
    match target {
        Target::BaseColor => {
            let tint = sprite
                .map(|s| s.material.tint)
                .or_else(|| mesh.map(|m| m.tint))
                .or_else(|| source.map(|s| s.tint))
                .or_else(|| world.get::<Mesh2dSource>(entity).map(|m| m.tint));
            if let Some(tint) = tint {
                return MaterialBinding::Bound(Value::Color(tint));
            }
        }
        Target::ShaderParameter(id) => {
            let binding = world.get::<Material2dBinding>(entity).or_else(|| {
                world
                    .get::<Mesh2dMaterial>(entity)
                    .map(Mesh2dMaterial::binding)
            });
            if let Some(binding) = binding {
                return binding
                    .parameters()
                    .get(id)
                    .map_or(MaterialBinding::Invalid, |v| {
                        MaterialBinding::Bound(crate::material::semantic(v))
                    });
            }
            if source.is_some_and(|s| s.material.is_some()) {
                return MaterialBinding::Waiting;
            }
        }
        _ => return MaterialBinding::Unhandled,
    }
    MaterialBinding::Unhandled
}

enum SpriteField {
    Size(Vec2),
    Tint(Color),
    FlipX(bool),
    FlipY(bool),
    Layer(i32),
    SortKey(i32),
    Anchor(Vec2),
    TextureRegion(Option<TextureRegion>),
}

fn sprite_field(field: Option<&str>, value: &KeyframeValue) -> Result<Option<SpriteField>, ()> {
    let field = match (field, value) {
        (Some("size"), KeyframeValue::Vec2(size)) => SpriteField::Size(*size),
        (Some("tint"), KeyframeValue::Color(tint)) => SpriteField::Tint(*tint),
        (Some("flip_x"), KeyframeValue::Bool(x)) => SpriteField::FlipX(*x),
        (Some("flip_y"), KeyframeValue::Bool(y)) => SpriteField::FlipY(*y),
        (Some("layer"), KeyframeValue::I64(layer)) => {
            SpriteField::Layer(i32::try_from(*layer).map_err(|_| ())?)
        }
        (Some("sort_key"), KeyframeValue::I64(key)) => {
            SpriteField::SortKey(i32::try_from(*key).map_err(|_| ())?)
        }
        (Some("anchor"), KeyframeValue::Vec2(anchor)) if anchor.is_finite() => {
            SpriteField::Anchor(*anchor)
        }
        (Some("texture_region"), KeyframeValue::Vec4(uv)) => {
            let region = TextureRegion::new(Vec2::new(uv.x, uv.y), Vec2::new(uv.z, uv.w));
            if *uv != Vec4::ZERO && !region.is_valid_uv() {
                return Err(());
            }
            SpriteField::TextureRegion((*uv != Vec4::ZERO).then_some(region))
        }
        (Some("size" | "tint" | "flip_x" | "flip_y" | "layer" | "sort_key"), _)
        | (Some("anchor" | "texture_region"), _) => return Err(()),
        _ => return Ok(None),
    };
    Ok(Some(field))
}

fn read_sprite_rest(
    world: &World,
    entity: Entity,
    field: SpriteField,
) -> Result<KeyframeValue, PropertyAnimationError> {
    let hydrated;
    let sprite =
        if let Some(sprite) = world.get::<Sprite>(entity) {
            sprite
        } else {
            let source = world.get::<SpriteSource>(entity).ok_or(
                PropertyAnimationError::MissingComponent(SPRITE_COMPONENT_ID),
            )?;
            hydrated = super::hydration::authored_sprite(source);
            &hydrated
        };
    Ok(match field {
        SpriteField::Size(_) => KeyframeValue::Vec2(sprite.size),
        SpriteField::Tint(_) => KeyframeValue::Color(sprite.material.tint),
        SpriteField::FlipX(_) => KeyframeValue::Bool(sprite.flip_x),
        SpriteField::FlipY(_) => KeyframeValue::Bool(sprite.flip_y),
        SpriteField::Layer(_) => KeyframeValue::I64(sprite.layer.into()),
        SpriteField::SortKey(_) => KeyframeValue::I64(sprite.sort_key.into()),
        SpriteField::Anchor(_) => KeyframeValue::Vec2(sprite.anchor.normalized),
        SpriteField::TextureRegion(_) => {
            KeyframeValue::Vec4(sprite.texture_region.map_or(Vec4::ZERO, |uv| {
                Vec4::new(uv.min.x, uv.min.y, uv.size.x, uv.size.y)
            }))
        }
    })
}

fn prepare_sprite(
    world: &World,
    entity: Entity,
    field: Option<SpriteField>,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let Some(field) = field else {
        return Ok(PreparedPropertyWrite::Unhandled);
    };
    if world.get::<Sprite>(entity).is_none() {
        return if world.get::<SpriteSource>(entity).is_some() {
            Ok(PreparedPropertyWrite::Waiting)
        } else {
            Err(PropertyAnimationError::MissingComponent(
                SPRITE_COMPONENT_ID,
            ))
        };
    }
    Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
        if let Some(sprite) = world.get_mut::<Sprite>(entity) {
            match field {
                SpriteField::Size(size) => sprite
                    .map_unchanged(|sprite| &mut sprite.size)
                    .set_if_neq(size),
                SpriteField::Tint(tint) => sprite
                    .map_unchanged(|sprite| &mut sprite.material.tint)
                    .set_if_neq(tint),
                SpriteField::FlipX(x) => sprite.map_unchanged(|s| &mut s.flip_x).set_if_neq(x),
                SpriteField::FlipY(y) => sprite.map_unchanged(|s| &mut s.flip_y).set_if_neq(y),
                SpriteField::Layer(layer) => {
                    sprite.map_unchanged(|s| &mut s.layer).set_if_neq(layer)
                }
                SpriteField::SortKey(key) => {
                    sprite.map_unchanged(|s| &mut s.sort_key).set_if_neq(key)
                }
                SpriteField::Anchor(normalized) => sprite
                    .map_unchanged(|s| &mut s.anchor)
                    .set_if_neq(SpriteAnchor { normalized }),
                SpriteField::TextureRegion(region) => sprite
                    .map_unchanged(|s| &mut s.texture_region)
                    .set_if_neq(region),
            };
        }
    })))
}
