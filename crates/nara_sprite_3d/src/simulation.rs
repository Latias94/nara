use crate::{
    MAX_SPRITE3D_LAYERS, Sprite3d, Sprite3dDepthMapAxis, Sprite3dDirectionalSet,
    Sprite3dFacingMode, Sprite3dLayers, Sprite3dOccludedSilhouette, Sprite3dShadowPolicy,
    Sprite3dSortMode,
    geometry::{Card, card_scale},
};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetResolver, AssetServer, AssetStates, Assets, image::ImageAsset};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_render_data_3d::{Sprite3dPickDepthMap, Sprite3dPickQuad, Sprite3dPickSnapshot};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, SpatialConsumerSet, Transform};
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
                .requires_plugins(&[nara_scene::spatial::SPATIAL_PLUGIN_ID]);
        &D
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::authored::install(app)?;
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

fn finite(value: f32, default: f32) -> f32 {
    if value.is_finite() { value } else { default }
}
fn finite_pair(value: Vec2, default: Vec2) -> Vec2 {
    Vec2::new(finite(value.x, default.x), finite(value.y, default.y))
}
fn linear(value: LinearRgb, default: LinearRgb) -> LinearRgb {
    LinearRgb::new(
        finite(value.r, default.r).max(0.),
        finite(value.g, default.g).max(0.),
        finite(value.b, default.b).max(0.),
    )
}
fn color(value: Color, default: Color) -> Color {
    Color::rgba(
        finite(value.r, default.r).max(0.),
        finite(value.g, default.g).max(0.),
        finite(value.b, default.b).max(0.),
        finite(value.a, default.a).clamp(0., 1.),
    )
}
/// Pick geometry with a split center for rays far from the world origin.
pub struct ResolvedSprite3dPick {
    pub quad: Sprite3dPickQuad,
    pub pose: crate::Sprite3dCardPose,
}
impl ResolvedSprite3dPick {
    pub fn intersect_ray(
        &self,
        ray: nara_core::Ray3d,
        limit: f32,
    ) -> Option<nara_render_data_3d::Sprite3dPickHit> {
        self.quad
            .intersect_split(ray, limit, self.pose.anchor, self.pose.local_center_offset)
    }
}
impl Sprite3d {
    /// Resolve the simulation fallback with authored mirror signs. For a particular
    /// camera, directional slice or animation frame use [Self::resolve_card] and
    /// [Card::intersect_ray] with the corresponding view inputs.
    pub fn pick_quad_with_local(
        &self,
        entity: Entity,
        global: &GlobalTransform,
        local: Option<&Transform>,
        layers: RenderLayers,
        image: Option<Arc<ImageAsset>>,
    ) -> Option<ResolvedSprite3dPick> {
        let sprite = self.sanitized();
        let card = sprite.simulation_card(global, local, None, None);
        Some(ResolvedSprite3dPick {
            quad: card.pick_quad(entity, &sprite, layers, image)?,
            pose: card.pose,
        })
    }
    fn simulation_card<'a>(
        &self,
        global: &GlobalTransform,
        local: Option<&Transform>,
        directions: Option<&'a Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Card<'a> {
        let scale = card_scale(global, local);
        let toward = (global.right() * scale.x).cross(global.up() * scale.y);
        self.resolve(global, scale, toward, directions, frame)
    }

    /// Resolves the same camera-facing card, atlas region and alpha threshold used for rendering.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn pick_quad(
        &self,
        entity: Entity,
        transform: &GlobalTransform,
        toward_view: Vec3,
        directions: Option<&Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
        render_layers: RenderLayers,
        image: Option<Arc<ImageAsset>>,
    ) -> Option<Sprite3dPickQuad> {
        let sprite = self.sanitized();
        sprite
            .resolve(
                transform,
                card_scale(transform, None),
                toward_view,
                directions,
                frame,
            )
            .pick_quad(entity, &sprite, render_layers, image)
    }

    // Both extraction paths resolve geometry, thresholds and sort order from this copy.
    pub(crate) fn sanitized(&self) -> Self {
        let mut s = self.clone();
        s.size = finite_pair(s.size, Vec2::ONE);
        s.pivot =
            finite_pair(s.pivot, Vec2::new(0., -0.5)).clamp(Vec2::splat(-0.5), Vec2::splat(0.5));
        s.trim_offset = finite_pair(s.trim_offset, Vec2::ZERO);
        if !s.uv_rect.min.is_finite() || !s.uv_rect.size.is_finite() {
            s.uv_rect = nara_sprite_anim::TextureRegion::FULL;
        }
        s.tint = color(s.tint, Color::WHITE);
        s.flash_white = finite(s.flash_white, 0.).clamp(0., 1.);
        s.outline_color = color(s.outline_color, Color::rgba(0., 0., 0., 0.));
        s.outline_width_texels = finite(s.outline_width_texels, 1.).max(0.);
        s.alpha_cutoff = finite(s.alpha_cutoff, 0.5).clamp(0., 1.);
        s.normal_bend = finite(s.normal_bend, 0.).clamp(0., 1.);
        s.wrap_diffuse = finite(s.wrap_diffuse, 0.).clamp(0., 1.);
        s.rim_color = linear(s.rim_color, LinearRgb::WHITE);
        s.rim_strength = finite(s.rim_strength, 0.).max(0.);
        s.reactive_strength = finite(s.reactive_strength, 0.85).clamp(0., 1.);
        s.bloom_contribution = finite(s.bloom_contribution, 1.).clamp(0., 1.);
        s.directional_shadow_strength = finite(s.directional_shadow_strength, 1.).clamp(0., 1.);
        s.min_diffuse_luminance = finite(s.min_diffuse_luminance, 0.).max(0.);
        s.max_diffuse_multiplier = finite(s.max_diffuse_multiplier, 0.).max(0.);
        if let Some(dm) = &mut s.depth_map {
            dm.near_offset = finite(dm.near_offset, 0.);
            dm.far_offset = finite(dm.far_offset, 0.);
        }
        s.sort_order = finite(s.sort_order, 0.);
        if let Sprite3dSortMode::FootY { bias } = &mut s.sort_mode {
            *bias = finite(*bias, 0.);
        }
        if let Sprite3dFacingMode::TiltedCylindrical { pitch_compensation } = &mut s.facing_mode {
            *pitch_compensation = finite(*pitch_compensation, 0.).clamp(0., 1.);
        }
        if let Sprite3dShadowPolicy::ShadowProxy { size, y_offset } = &mut s.shadow_policy {
            *size = finite_pair(*size, s.size);
            *y_offset = finite(*y_offset, 0.);
        }
        if let Some(rim) = &mut s.occluded_silhouette {
            let warm = Sprite3dOccludedSilhouette::warm_default();
            rim.color = linear(rim.color, warm.color);
            rim.strength = finite(rim.strength, warm.strength).clamp(0., 1.);
            rim.min_depth_gap = finite(rim.min_depth_gap, warm.min_depth_gap).max(0.);
            rim.outline_width_texels =
                finite(rim.outline_width_texels, warm.outline_width_texels).max(0.);
        }
        s
    }
}

pub(crate) fn pick_depth_map(
    sprite: &Sprite3d,
    resolved: Option<Arc<ImageAsset>>,
) -> Option<Sprite3dPickDepthMap> {
    let dm = sprite.depth_map.as_ref()?;
    let image = resolved.or_else(|| dm.image.inline_asset().cloned())?;
    Some(Sprite3dPickDepthMap {
        image,
        near_offset: dm.near_offset,
        far_offset: dm.far_offset,
        view_ray_axis: dm.axis == Sprite3dDepthMapAxis::ViewRay,
    })
}

impl Card<'_> {
    /// Uses the resolved local mirror axes and split center, even far from the origin.
    pub fn intersect_ray(
        &self,
        entity: Entity,
        sprite: &Sprite3d,
        image: Option<Arc<ImageAsset>>,
        ray: nara_core::Ray3d,
        limit: f32,
    ) -> Option<nara_render_data_3d::Sprite3dPickHit> {
        self.pick_quad(entity, sprite, sprite.render_layers, image)?
            .intersect_split(ray, limit, self.pose.anchor, self.pose.local_center_offset)
    }
    /// World-space compatibility geometry. Prefer [Self::intersect_ray] for precise hits.
    pub fn pick_quad(
        &self,
        entity: Entity,
        sprite: &Sprite3d,
        render_layers: RenderLayers,
        image: Option<Arc<ImageAsset>>,
    ) -> Option<Sprite3dPickQuad> {
        self.pick_quad_with_layers(entity, sprite, render_layers, image, Vec::new())
    }

    /// World-space pick geometry carrying optional composited multi-layer alpha stacks.
    pub fn pick_quad_with_layers(
        &self,
        entity: Entity,
        sprite: &Sprite3d,
        render_layers: RenderLayers,
        image: Option<Arc<ImageAsset>>,
        layer_images: Vec<(Arc<ImageAsset>, f32)>,
    ) -> Option<Sprite3dPickQuad> {
        let pose = self.pose;
        if !self.region.is_valid_uv() || !sprite.tint.a.is_finite() || sprite.tint.a <= 0. {
            return None;
        }
        let sort_key = match sprite.sort_mode {
            Sprite3dSortMode::Default => sprite.sort_order,
            Sprite3dSortMode::FootY { bias } => sprite.sort_order + bias - self.foot_y,
        };
        Some(Sprite3dPickQuad {
            entity,
            render_layers,
            center: pose.checked_center(Vec3::ZERO)?,
            right_half: pose.right,
            up_half: pose.up,
            uv_min: self.region.min,
            uv_max: self.region.max(),
            flip_x: self.flip_x,
            flip_y: self.flip_y,
            alpha_cutoff: (sprite.alpha_cutoff / sprite.tint.a).min(f32::MAX),
            double_sided: sprite.double_sided,
            filter_mode: sprite.filter_mode,
            outline_alpha: sprite.outline_color.a,
            outline_width_texels: sprite.outline_width_texels,
            sort_key: finite(sort_key, 0.),
            image,
            layer_images,
            depth_map: pick_depth_map(sprite, None),
        })
    }
}

type Source<'w> = (
    Entity,
    &'w Sprite3d,
    &'w GlobalTransform,
    Option<&'w Transform>,
    Option<&'w Sprite3dDirectionalSet>,
    Option<&'w SpriteFrameState>,
    Option<&'w Sprite3dLayers>,
    Option<&'w RenderLayers>,
    Option<&'w InheritedVisibility>,
);
#[derive(Default)]
struct AtlasSnapshots(
    std::collections::HashMap<
        nara_asset::Handle<ImageAsset>,
        (nara_asset::AssetSlotRevision, Arc<ImageAsset>),
    >,
);
fn resolve_slot_image(
    slot: &nara_asset::AssetSlot<ImageAsset>,
    server: Option<&AssetServer>,
    states: Option<&AssetStates>,
    images: Option<&Assets<ImageAsset>>,
    cache: &mut AtlasSnapshots,
) -> Option<Arc<ImageAsset>> {
    slot.inline_asset().cloned().or_else(|| {
        let resolved = AssetResolver::resolve_from(Some(slot), server, states, images);
        let (handle, value) = (resolved.handle?, resolved.value?);
        let revision = images?.slot_revision(handle);
        let entry = cache
            .0
            .entry(handle)
            .or_insert_with(|| (revision, Arc::new(value.clone())));
        if entry.0 != revision {
            *entry = (revision, Arc::new(value.clone()));
        }
        Some(entry.1.clone())
    })
}
fn publish(
    sprites: Query<Source<'_>>,
    poses: Option<Res<CameraPresentationPoses>>,
    server: Option<Res<AssetServer>>,
    states: Option<Res<AssetStates>>,
    images: Option<Res<Assets<ImageAsset>>>,
    mut cache: nara_ecs::bevy_ecs::system::Local<AtlasSnapshots>,
    mut snapshot: ResMut<Sprite3dPickSnapshot>,
) {
    let batch = snapshot.begin_simulation();
    for (entity, sprite, global, local, directions, frame, sprite_layers, layers, visibility) in
        &sprites
    {
        if visibility.is_some_and(|v| !v.get()) {
            continue;
        }
        let transform = poses.as_ref().map_or(*global, |p| {
            GlobalTransform::from_affine(p.resolve(entity, global))
        });
        let mut layer_images = Vec::new();
        if let Some(stack) = sprite_layers {
            for layer in stack
                .layers
                .iter()
                .filter(|l| l.visible)
                .take(MAX_SPRITE3D_LAYERS)
            {
                let tint_a = finite(layer.tint.a, 1.).clamp(0., 1.);
                if tint_a <= 0. {
                    continue;
                }
                if let Some(img) = resolve_slot_image(
                    &layer.image,
                    server.as_deref(),
                    states.as_deref(),
                    images.as_deref(),
                    &mut cache,
                ) {
                    layer_images.push((img, tint_a));
                }
            }
        }
        let image = if let Some((base, _)) = layer_images.first() {
            Some(base.clone())
        } else {
            resolve_slot_image(
                &sprite.image,
                server.as_deref(),
                states.as_deref(),
                images.as_deref(),
                &mut cache,
            )
        };
        let depth_map_image = sprite.depth_map.as_ref().and_then(|dm| {
            resolve_slot_image(
                &dm.image,
                server.as_deref(),
                states.as_deref(),
                images.as_deref(),
                &mut cache,
            )
        });
        let sprite = sprite.sanitized();
        let card = sprite.simulation_card(&transform, local, directions, frame);
        if let Some(mut q) = card.pick_quad_with_layers(
            entity,
            &sprite,
            layers.copied().unwrap_or(sprite.render_layers),
            image,
            layer_images,
        ) {
            q.depth_map = pick_depth_map(&sprite, depth_map_image);
            batch.push(q, card.pose.anchor, card.pose.local_center_offset);
        }
    }
    cache.0.retain(|_, (_, image)| Arc::strong_count(image) > 1);
}
