use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Color, Vec2};
use nara_ecs::{DetectChangesMut, Entity, World};
use nara_scene::{
    animation::{
        KeyframeValue, PreparedPropertyWrite, PropertyAnimationError, PropertyAppliers,
        SPRITE_COMPONENT_ID,
    },
    components::SpriteSource,
};

use super::Sprite;

#[cfg(test)]
#[path = "../../tests/unit/sprite/property_animation/tests.rs"]
mod tests;

const ID: PluginId = PluginId::new("nara.sprite-property-animation");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime);

/// Registers typed `nara.Sprite` properties for animation players, graphs, and tweens.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpritePropertyAnimationPlugin;

impl Plugin for SpritePropertyAnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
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

enum SpriteField {
    Size(Vec2),
    Tint(Color),
}

fn sprite_field(field: Option<&str>, value: &KeyframeValue) -> Result<Option<SpriteField>, ()> {
    let field = match (field, value) {
        (Some("size"), KeyframeValue::Vec2(size)) => SpriteField::Size(*size),
        (Some("tint"), KeyframeValue::Color(tint)) => SpriteField::Tint(*tint),
        (Some("size" | "tint"), _) => return Err(()),
        _ => return Ok(None),
    };
    Ok(Some(field))
}

fn read_sprite_rest(
    world: &World,
    entity: Entity,
    field: SpriteField,
) -> Result<KeyframeValue, PropertyAnimationError> {
    let (size, tint) =
        if let Some(sprite) = world.get::<Sprite>(entity) {
            (sprite.size, sprite.material.tint)
        } else {
            // Hydration seeds both fields from the source before the prepared writer can commit.
            let source = world.get::<SpriteSource>(entity).ok_or(
                PropertyAnimationError::MissingComponent(SPRITE_COMPONENT_ID),
            )?;
            (source.size, source.tint)
        };
    Ok(match field {
        SpriteField::Size(_) => KeyframeValue::Vec2(size),
        SpriteField::Tint(_) => KeyframeValue::Color(tint),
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
            };
        }
    })))
}
