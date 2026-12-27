use nara_asset::{AssetProductRef, NpakEntryKind, convex_hull::convex_collision_kind};
use nara_reflect::Schema;

use super::{
    AnimationSource, Billboard3dSource, BladeTrail3dSource, Collider3dSource, Decal3dSource,
    EnvironmentMapSource, Mesh3d, ModelScene3dSource, ParticleEmitter3dSource,
    ReflectionProbe3dSource, SkyboxSource, Sprite3dSource, SpriteAnimatorSource, SpriteSource,
    StandardMaterial, TilemapSource, Trail3dSource, VfxEffect3dSource,
};

/// Receives the field, exact product reference, and expected kind of a dependency.
pub type SceneAssetLinkVisitor<'a> = dyn FnMut(&'static str, AssetProductRef, NpakEntryKind) + 'a;

/// The typed asset links of an authored component, shared by Cook and its runtime plugin.
pub trait SceneAssetLinks: Schema {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>);
}

macro_rules! asset_links {
    ($component:ty, $source:ident, $( $field:ident: $reference:expr => $kind:expr ),+ $(,)?) => {
        impl SceneAssetLinks for $component {
            fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
                let $source = self;
                $(if let Some(reference) = $reference {
                    visit(stringify!($field), reference, $kind);
                })+
            }
        }
    };
}

use NpakEntryKind::{Image, Material2d, Mesh, Model, PropertyAnimation, SpriteAnimation, TileSet};

asset_links!(SpriteSource, sprite,
    image: sprite.image.map(AssetProductRef::primary) => Image,
    material: sprite.material.map(AssetProductRef::primary) => Material2d,
    normal_map: sprite.normal_map => Image,
);
asset_links!(TilemapSource, map, tileset: Some(AssetProductRef::primary(map.tileset)) => TileSet);
asset_links!(AnimationSource, source, clip: Some(AssetProductRef::primary(source.clip)) => PropertyAnimation);
asset_links!(SpriteAnimatorSource, source, set: Some(AssetProductRef::primary(source.set)) => SpriteAnimation);

asset_links!(SkyboxSource, source, image: source.image => Image);
asset_links!(EnvironmentMapSource, source, image: Some(source.image) => Image);
asset_links!(ReflectionProbe3dSource, source, image: Some(source.image) => Image);
asset_links!(Mesh3d, source, value: source.0.product_ref() => Mesh);
asset_links!(StandardMaterial, source, value: source.0.product_ref() => NpakEntryKind::Material3d);
asset_links!(ModelScene3dSource, source,
    model: Some(source.model) => Model,
    material: source.material => NpakEntryKind::Material3d,
);
asset_links!(Collider3dSource, source, mesh: source.mesh => {
    if source.convex_hull_product().is_some() { convex_collision_kind() } else { Mesh }
});
asset_links!(Sprite3dSource, source,
    image: source.image => Image,
    normal_map: source.normal_map => Image,
    flipbook: source.flipbook.map(AssetProductRef::primary) => SpriteAnimation,
);
asset_links!(BladeTrail3dSource, source, texture: source.texture => Image);
asset_links!(Decal3dSource, source,
    albedo_texture: source.albedo_texture => Image,
    normal_texture: source.normal_texture => Image,
    orm_texture: source.orm_texture => Image,
);
asset_links!(VfxEffect3dSource, source, effect: Some(source.effect) => NpakEntryKind::VfxEffect3d);
asset_links!(Billboard3dSource, source, texture: source.texture => Image);
asset_links!(ParticleEmitter3dSource, source,
    texture: source.texture => Image,
    mesh: source.mesh => Mesh,
);
asset_links!(Trail3dSource, source, texture: source.texture => Image);

/// The 3D component links inspected together by authoring and delivery tools.
#[derive(Default)]
pub struct Links3d<'a> {
    pub skybox: Option<&'a SkyboxSource>,
    pub environment: Option<&'a EnvironmentMapSource>,
    pub probe: Option<&'a ReflectionProbe3dSource>,
    pub mesh: Option<&'a Mesh3d>,
    pub material: Option<&'a StandardMaterial>,
    pub model: Option<&'a ModelScene3dSource>,
    pub collider: Option<&'a Collider3dSource>,
    pub sprite_3d: Option<&'a Sprite3dSource>,
    pub billboard: Option<&'a Billboard3dSource>,
    pub particles: Option<&'a ParticleEmitter3dSource>,
    pub blade_trail: Option<&'a BladeTrail3dSource>,
    pub decal: Option<&'a Decal3dSource>,
    pub vfx_effect: Option<&'a VfxEffect3dSource>,
    pub trail: Option<&'a Trail3dSource>,
}

impl Links3d<'_> {
    pub fn visit(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        macro_rules! visit_sources {
            ($($source:ident),* $(,)?) => {
                $(if let Some(source) = self.$source {
                    source.visit_asset_links(visit);
                })*
            };
        }
        visit_sources!(
            skybox,
            environment,
            probe,
            mesh,
            material,
            model,
            collider,
            sprite_3d,
            billboard,
            particles,
            blade_trail,
            decal,
            vfx_effect,
            trail
        );
    }
}

#[cfg(test)]
#[path = "../../tests/unit/vfx_links.rs"]
mod tests;
