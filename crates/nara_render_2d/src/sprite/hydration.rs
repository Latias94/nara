use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    Asset, AssetError, AssetLoadSet, AssetProductRef, AssetServer, AssetStates, Assets, Handle,
};
use nara_ecs::{
    Commands, Component, DetectChangesMut, Entity, EntityCommands, EntityWorldMut, Mut, Or, Query,
    Res, ResMut, With, World,
    bevy_ecs::error::{BevyError, warn},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_scene::{
    SceneUpdateSet,
    components::{SceneAssetLinks, SpriteSource, Transform},
    register_scene_dependency_kinds,
};

use nara_render_core::image::{IMAGE_PLUGIN_ID, ImageAsset};

use crate::{
    material::{
        AlphaMode, Material2dBinding, SpriteMaterialBindingAsset, register_sprite_material_loader,
    },
    sprite::{NineSlice, Sprite, SpriteScaleMode},
};

/// Hydrates authored sprites in `TaskUpdate`, including in apps without a renderer.
///
/// The plugin seeds missing sprites from `SpriteSource`. Fields it manages follow the source
/// while their current values match the last applied values. Game overrides, including animation regions,
/// survive subsequent source changes. Pending or failed asset replacements keep the last
/// resident value. Removing the source detaches its managed assets and any untouched sprite
/// created by this plugin.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpriteSourceHydrationPlugin;

/// Applies authored sprite values after asset publication and scene switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SpriteSourceHydrationSet;

pub const SPRITE_SOURCE_HYDRATION_PLUGIN_ID: PluginId =
    PluginId::new("nara.sprite-source-hydration");
pub const SPRITE_SOURCE_HYDRATION_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(SPRITE_SOURCE_HYDRATION_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
        .requires_plugins(&[IMAGE_PLUGIN_ID]);

impl Plugin for SpriteSourceHydrationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &SPRITE_SOURCE_HYDRATION_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        register_sprite_material_loader(app)?;
        register_scene_dependency_kinds(app, SpriteSource::visit_asset_links)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            hydrate_sprite_sources
                .in_set(SpriteSourceHydrationSet)
                .in_set(nara_scene::spatial::SpatialTaskSet::Sprites)
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet),
        )?;
        Ok(())
    }
}

#[derive(Component)]
struct HydratedSprite {
    applied: Sprite,
    created_sprite: bool,
    image_request: Option<AssetRequest<ImageAsset>>,
    normal_map_request: Option<AssetRequest<ImageAsset>>,
    material_request: Option<AssetRequest<SpriteMaterialBindingAsset>>,
    binding: Option<(Handle<SpriteMaterialBindingAsset>, Material2dBinding)>,
}

struct AssetRequest<T> {
    reference: AssetProductRef,
    handle: Option<Handle<T>>,
    source_generation: u64,
}

impl HydratedSprite {
    fn new(source: &SpriteSource) -> Self {
        Self {
            applied: authored_sprite(source),
            created_sprite: false,
            image_request: None,
            normal_map_request: None,
            material_request: None,
            binding: None,
        }
    }

    fn apply_sprite(
        &mut self,
        mut sprite: Mut<'_, Sprite>,
        source: &SpriteSource,
        image: Option<Handle<ImageAsset>>,
        normal_map: Option<Handle<ImageAsset>>,
    ) {
        let authored = authored_sprite(source);
        merge_source_field(
            sprite.reborrow().map_unchanged(|sprite| &mut sprite.size),
            &mut self.applied.size,
            authored.size,
        );
        merge_source_field(
            sprite.reborrow().map_unchanged(|sprite| &mut sprite.layer),
            &mut self.applied.layer,
            authored.layer,
        );
        merge_source_field(
            sprite.reborrow().map_unchanged(|sprite| &mut sprite.anchor),
            &mut self.applied.anchor,
            authored.anchor,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.y_sort_anchor),
            &mut self.applied.y_sort_anchor,
            authored.y_sort_anchor,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.texture_region),
            &mut self.applied.texture_region,
            authored.texture_region,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.sort_key),
            &mut self.applied.sort_key,
            authored.sort_key,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.inherit_sort),
            &mut self.applied.inherit_sort,
            authored.inherit_sort,
        );
        merge_source_field(
            sprite.reborrow().map_unchanged(|sprite| &mut sprite.flip_x),
            &mut self.applied.flip_x,
            authored.flip_x,
        );
        merge_source_field(
            sprite.reborrow().map_unchanged(|sprite| &mut sprite.flip_y),
            &mut self.applied.flip_y,
            authored.flip_y,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.scale_mode),
            &mut self.applied.scale_mode,
            authored.scale_mode,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.normal_map),
            &mut self.applied.normal_map,
            normal_map,
        );
        merge_source_field(
            sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.normal_scale),
            &mut self.applied.normal_scale,
            authored.normal_scale,
        );
        let mut material = sprite.map_unchanged(|sprite| &mut sprite.material);
        merge_source_field(
            material
                .reborrow()
                .map_unchanged(|material| &mut material.tint),
            &mut self.applied.material.tint,
            authored.material.tint,
        );
        merge_source_field(
            material
                .reborrow()
                .map_unchanged(|material| &mut material.alpha_mode),
            &mut self.applied.material.alpha_mode,
            authored.material.alpha_mode,
        );
        merge_source_field(
            material.map_unchanged(|material| &mut material.texture),
            &mut self.applied.material.texture,
            image.map(nara_asset::TextureRef::handle),
        );
    }

    fn apply_binding(
        &mut self,
        current: Option<Mut<'_, Material2dBinding>>,
        ready: Option<(
            Handle<SpriteMaterialBindingAsset>,
            &SpriteMaterialBindingAsset,
        )>,
        commands: &mut EntityCommands<'_>,
    ) {
        if current.as_deref() != self.binding.as_ref().map(|(_, binding)| binding) {
            return;
        }

        if let Some((handle, SpriteMaterialBindingAsset(binding))) = ready {
            if self
                .binding
                .as_ref()
                .is_some_and(|(previous, applied)| *previous == handle && applied == binding)
            {
                return;
            }
            if let Some(mut current) = current {
                current.set_if_neq(binding.clone());
            } else {
                commands.try_insert_if_new(binding.clone());
            }
            self.binding = Some((handle, binding.clone()));
        } else if let Some((_, binding)) = self.binding.take() {
            remove_if_unchanged(commands, binding);
        }
    }
}

fn merge_source_field<T: Clone + PartialEq>(mut current: Mut<'_, T>, applied: &mut T, next: T) {
    if *current == *applied && current.set_if_neq(next.clone()) {
        *applied = next;
    }
}

pub(super) fn authored_sprite(source: &SpriteSource) -> Sprite {
    let scale_mode = source.slice.map_or(SpriteScaleMode::Stretch, |slice| {
        SpriteScaleMode::Sliced(NineSlice::new(slice.x, slice.y, slice.z, slice.w))
    });
    let alpha_mode = if source.additive {
        AlphaMode::Blend(nara_asset::BlendMode::Additive)
    } else {
        AlphaMode::Blend(nara_asset::BlendMode::Straight)
    };
    let mut sprite = Sprite::from_color(source.size, source.tint)
        .with_layer(source.layer)
        .with_flip(source.flip_x, source.flip_y)
        .with_scale_mode(scale_mode)
        .with_alpha_mode(alpha_mode)
        .with_normal_scale(source.normal_scale);
    sprite.apply_source_layout(source);
    sprite
}

type SourceSprites<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static SpriteSource>,
        Option<&'static mut Sprite>,
        Option<&'static mut Material2dBinding>,
        Option<&'static mut HydratedSprite>,
    ),
    Or<(With<SpriteSource>, With<HydratedSprite>)>,
>;

fn hydrate_sprite_sources(
    mut commands: Commands,
    mut sources: SourceSprites,
    mut server: ResMut<AssetServer>,
    states: Res<AssetStates>,
    images: Res<Assets<ImageAsset>>,
    materials: Res<Assets<SpriteMaterialBindingAsset>>,
) {
    for (entity, source, sprite, binding, mut tracked) in &mut sources {
        let mut commands = commands.entity(entity);
        let Some(source) = source else {
            if let Some(mut tracked) = tracked {
                let overridden_binding =
                    binding.as_deref() != tracked.binding.as_ref().map(|(_, value)| value);
                tracked.apply_binding(binding, None, &mut commands);
                if let Some(mut sprite) = sprite {
                    if tracked.created_sprite && !overridden_binding && *sprite == tracked.applied {
                        remove_if_unchanged(&mut commands, tracked.applied.clone());
                    } else {
                        if sprite.material.texture.is_some()
                            && sprite.material.texture == tracked.applied.material.texture
                        {
                            sprite.material.texture = None;
                        }
                        if sprite.normal_map.is_some()
                            && sprite.normal_map == tracked.applied.normal_map
                        {
                            sprite.normal_map = None;
                        }
                    }
                }
                commands.try_remove::<HydratedSprite>();
            }
            continue;
        };

        let mut new = None;
        let hydrated = match tracked.as_deref_mut() {
            Some(tracked) => tracked,
            None => new.insert(HydratedSprite::new(source)),
        };
        let image = ready_asset(
            &mut hydrated.image_request,
            source.image.map(AssetProductRef::primary),
            hydrated
                .applied
                .material
                .texture
                .as_ref()
                .and_then(|texture| match texture {
                    nara_asset::TextureRef::Image(nara_asset::AssetSlot::Handle(handle)) => {
                        Some(*handle)
                    }
                    _ => None,
                }),
            &mut server,
            &states,
            &images,
            &mut commands,
        )
        .map(|(handle, _)| handle);
        let normal_map = ready_asset(
            &mut hydrated.normal_map_request,
            source.normal_map,
            hydrated.applied.normal_map,
            &mut server,
            &states,
            &images,
            &mut commands,
        )
        .map(|(handle, _)| handle);
        let material = ready_asset(
            &mut hydrated.material_request,
            source.material.map(AssetProductRef::primary),
            hydrated.binding.as_ref().map(|(handle, _)| *handle),
            &mut server,
            &states,
            &materials,
            &mut commands,
        );

        if let Some(sprite) = sprite {
            hydrated.apply_sprite(sprite, source, image, normal_map);
        } else {
            hydrated.created_sprite = true;
            hydrated.applied = authored_sprite(source);
            hydrated.applied.material.texture = image.map(nara_asset::TextureRef::handle);
            hydrated.applied.normal_map = normal_map;
            commands.try_insert_if_new((hydrated.applied.clone(), Transform::default()));
        }
        hydrated.apply_binding(binding, material, &mut commands);
        if let Some(new) = new {
            commands.try_insert_if_new(new);
        }
    }
}

fn ready_asset<'a, T: Asset>(
    request: &mut Option<AssetRequest<T>>,
    reference: Option<AssetProductRef>,
    previous: Option<Handle<T>>,
    server: &mut AssetServer,
    states: &AssetStates,
    assets: &'a Assets<T>,
    commands: &mut EntityCommands<'_>,
) -> Option<(Handle<T>, &'a T)> {
    let Some(reference) = reference else {
        *request = None;
        return None;
    };
    let source_generation = server.runtime_source_generation();
    let mut cached = request
        .as_mut()
        .filter(|request| request.reference == reference);
    if let Some(cached) = &mut cached
        && let Some(handle) = cached.handle
        && let Some(asset) = assets.get(handle)
    {
        cached.source_generation = source_generation;
        return Some((handle, asset));
    }
    let handle = if cached.is_none_or(|request| {
        request.source_generation != source_generation
            || request
                .handle
                .is_some_and(|handle| states.missing_asset_load_version(handle.id()).is_some())
    }) {
        // A published value may have been removed directly from the typed store.
        let handle = match server.load_product(reference) {
            Ok(handle) => Some(handle),
            Err(AssetError::MissingRuntimeSource) => None,
            Err(error) => {
                let entity = commands.id();
                commands.commands().queue_handled(
                    move |_: &mut World| -> Result<(), BevyError> {
                        Err(BevyError::warning(format!(
                            "sprite source on {entity} could not request asset '{reference}': {error}"
                        )))
                    },
                    warn,
                );
                None
            }
        };
        *request = Some(AssetRequest {
            reference,
            handle,
            source_generation,
        });
        handle
    } else {
        None
    };

    handle
        .into_iter()
        .chain(previous)
        .find_map(|handle| assets.get(handle).map(|asset| (handle, asset)))
}

fn remove_if_unchanged<T: Component + PartialEq>(commands: &mut EntityCommands<'_>, applied: T) {
    commands.queue_silenced(move |mut entity: EntityWorldMut| {
        if entity.get::<T>() == Some(&applied) {
            entity.remove::<T>();
        }
    });
}

#[cfg(test)]
#[path = "../../tests/unit/sprite/hydration/tests.rs"]
mod tests;
