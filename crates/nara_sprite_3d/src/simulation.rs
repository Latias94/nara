use crate::{Sprite3d, Sprite3dDirectionalSet, geometry::Card};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetResolver, AssetServer, AssetStates, Assets, image::ImageAsset};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut};
use nara_render_data::{
    CameraPresentationPoses, RenderLayers, Sprite3dPickQuad, Sprite3dPickSnapshot,
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, SpatialConsumerSet};
use nara_sprite_anim::SpriteFrameState;
use std::sync::Arc;

pub const SPRITE_3D_SIMULATION_PLUGIN_ID: PluginId = PluginId::new("nara.sprite.3d.simulation");
/// Publishes CPU pick geometry after spatial propagation, including in headless apps.
#[derive(Debug, Default)]
pub struct Sprite3dSimulationPlugin;
impl Plugin for Sprite3dSimulationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const D: PluginDeclaration =
            PluginDeclaration::new(SPRITE_3D_SIMULATION_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[
                    nara_asset::ASSET_PLUGIN_ID,
                    nara_scene::spatial::SPATIAL_PLUGIN_ID,
                ]);
        &D
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Sprite3dPickSnapshot>()?.add_systems(
            CoreStage::PostUpdate,
            publish.in_set(SpatialConsumerSet::Vfx),
        )?;
        #[cfg(feature = "wgpu")]
        app.init_resource::<crate::gpu::CommittedPicks>()?
            .add_systems(
                CoreStage::First,
                crate::gpu::publish_views.before(nara_app::FrameIngress),
            )?;
        Ok(())
    }
}

impl Card<'_> {
    pub(crate) fn quad(
        &self,
        entity: Entity,
        sprite: &Sprite3d,
        render_layers: RenderLayers,
        image: Option<Arc<ImageAsset>>,
    ) -> Option<Sprite3dPickQuad> {
        let pose = self.pose;
        if !self.region.is_valid_uv()
            || !pose.center.is_finite()
            || !pose.right.is_finite()
            || !pose.up.is_finite()
            || pose.right.cross(pose.up).length_squared() <= 1e-16
            || !sprite.tint.a.is_finite()
            || sprite.tint.a <= 0.
        {
            return None;
        }
        let cutoff = if sprite.alpha_cutoff.is_finite() {
            sprite.alpha_cutoff.clamp(0., 1.)
        } else {
            0.5
        };
        let outline_alpha = if sprite.outline_color.a.is_finite() {
            sprite.outline_color.a.clamp(0., 1.)
        } else {
            0.0
        };
        let outline_width = if sprite.outline_width_texels.is_finite() {
            sprite.outline_width_texels.max(0.0)
        } else {
            0.0
        };
        Some(Sprite3dPickQuad {
            entity,
            render_layers,
            center: pose.center,
            right_half: pose.right,
            up_half: pose.up,
            uv_min: self.region.min,
            uv_max: self.region.max(),
            flip_x: self.flip_x,
            flip_y: self.flip_y,
            alpha_cutoff: cutoff / sprite.tint.a,
            double_sided: sprite.double_sided,
            sharp_bilinear: sprite.sharp_bilinear,
            outline_alpha,
            outline_width_texels: outline_width,
            sort_key: 0.0,
            image,
        })
    }
}

type Source<'w> = (
    Entity,
    &'w Sprite3d,
    &'w GlobalTransform,
    Option<&'w Sprite3dDirectionalSet>,
    Option<&'w SpriteFrameState>,
    Option<&'w RenderLayers>,
    Option<&'w InheritedVisibility>,
);
fn publish(
    sprites: Query<Source<'_>>,
    poses: Option<Res<CameraPresentationPoses>>,
    server: Option<Res<AssetServer>>,
    states: Option<Res<AssetStates>>,
    images: Option<Res<Assets<ImageAsset>>>,
    mut snapshot: ResMut<Sprite3dPickSnapshot>,
) {
    let quads = sprites
        .iter()
        .filter_map(
            |(entity, sprite, global, directions, frame, layers, visibility)| {
                if visibility.is_some_and(|v| !v.get()) {
                    return None;
                }
                let transform = poses.as_ref().map_or(*global, |p| {
                    GlobalTransform::from_affine(p.resolve(entity, global))
                });
                let image = sprite.image.inline_asset().cloned().or_else(|| {
                    AssetResolver::resolve_from(
                        Some(&sprite.image),
                        server.as_deref(),
                        states.as_deref(),
                        images.as_deref(),
                    )
                    .value
                    .cloned()
                    .map(Arc::new)
                });
                sprite
                    .resolve(
                        &transform,
                        transform.rotation() * Vec3::Z,
                        directions,
                        frame,
                    )
                    .quad(
                        entity,
                        sprite,
                        layers.copied().unwrap_or(sprite.render_layers),
                        image,
                    )
            },
        )
        .collect();
    snapshot.set_fallback_quads(quads);
}
