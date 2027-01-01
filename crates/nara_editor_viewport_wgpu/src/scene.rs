use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use nara_app::{App, RealTime, RuntimeInstance};
#[cfg(test)]
use nara_asset::ProjectAssetDatabase;
use nara_asset::{
    AssetBatch, AssetPlugin, AssetProductRef, AssetServer, AssetSlot, Assets, Handle, TextureRef,
    image::ImageFormat,
};
#[cfg(test)]
use nara_core::vfs::DirAssetSource;
use nara_core::{Aabb3d, Affine2, Affine3A, AssetId, Color, EntityUuid, Vec2, Vec3};
use nara_ecs::{Component, Entity, EntityWorldMut, World};
use nara_editor_core::viewport::{
    PickEntry2D, Preview2dSupportReport, Preview3dParityReport, Preview3dSkippedEntry,
    Preview3dViewMode, ViewportCamera2D,
};
use nara_editor_core::viewport3d::ViewportCamera3D;
use nara_editor_core::{SceneChangeSet, animation_timeline::PropertyAnimationClip};
use nara_editor_gizmo::{ColliderOverlay3d, OverlayFrame, OverlayPrimitive, OverlayStroke};
use nara_reflect::Schema;
use nara_render_2d::{
    FlatViewPlugin,
    material::{AlphaMode, BlendMode, ShaderMaterial2d},
    sprite::{NineSlice, Sprite, SpriteScaleMode},
    sprite_render::{SpriteRenderPlugin, SpriteRenderStats},
    tilemap::{TileCoord, TileDefinition, TileSet, Tilemap},
};
use nara_render_3d::{
    CameraShading3d, Mesh3d, NotShadowCaster, NotShadowReceiver, Render3dCorePlugin, RenderLayers,
    RenderQualityTier, StandardMaterial,
};
use nara_render_core::{
    Extent2d, RenderImage2d, RenderPlugin, RenderTarget, ViewportRect,
    image::{ImageAsset, ImagePlugin, ImagePreparePlugin},
};
use nara_render_data::{Camera, CameraProjection, CanvasGroup2d, ClipMask2d, TextureRegion};
use nara_scene::components::{
    AmbientLight, CameraKind, CameraSource, Collider3dSource, DirectionalLight, ModelScene3dSource,
    PointLight, SkyboxSource, SpotLight, TilemapSource,
};
use nara_scene::{
    authoring::{ColliderSource, SceneDocument, SceneEntity, SpriteSource},
    spatial::{
        ChildOf, GlobalTransform, InheritedVisibility, OriginExempt, RenderOrder2d,
        SpatialAffineOverride, SpatialPlugin, Transform, Visibility, is_origin_exempt,
    },
};

use crate::{PreviewAssets, PreviewError, PreviewStamp};
use nara_scene::components::{Sprite3dSource, SpriteAnimatorSource};
use nara_sprite_3d::Sprite3d;
use nara_sprite_anim::{
    Clip, SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator, SpriteFrameState,
};

mod animation;
mod document;
mod frame;
mod lighting2d;
mod overlays;
mod picking;
mod rows;
mod shaded;
mod spatial;
#[cfg(test)]
mod tests;

use lighting2d::{Lighting2dRow, PreviewCameraLighting2d};
use picking::rgba8_alpha_pixels;
use rows::{apply_rows, set_optional, sync_preview_transform};
use shaded::ShadedScene;
pub use spatial::{SpatialMarker, is_3d};

#[derive(Component)]
struct PreviewEntity {
    id: EntityUuid,
    // Keep the authored value next to the handle for constant-time eye toggles.
    authored_visibility: Visibility,
}

#[derive(Component)]
struct CachedTileCells(Arc<[u16]>);

type AlphaPixels = (u32, u32, Arc<[u8]>);

/// ECS preview of the expanded authoring scene, with staged assets and its own cameras.
pub struct PreviewScene {
    /// Draw the submitted AI snapshot in either viewport. Off by default.
    pub ai: bool,
    pub(crate) ai_overlay: nara_render_frame::AiOverlaySnapshot,
    full_rebuilds: u64,
    runtime: RuntimeInstance,
    camera: Entity,
    shaded: ShadedScene,
    target: Handle<RenderImage2d>,
    projection: Option<(ViewportCamera2D, Extent2d)>,
    document: Option<SceneDocument>,
    flipbook_preview: Option<(Entity, SpriteFrameState)>,
    animation: Option<(PreviewStamp, EntityUuid, PropertyAnimationClip, Duration)>,
    hidden: BTreeSet<EntityUuid>,
    asset_root: Option<PathBuf>,
    entities: HashMap<EntityUuid, Entity>,
    lighting_2d: PreviewCameraLighting2d,
    support_2d: Preview2dSupportReport,
    skipped_3d: Vec<Preview3dSkippedEntry>,
    asset_errors: BTreeMap<AssetProductRef, String>,
    parity_3d: Preview3dParityReport,
    tilesets: HashMap<AssetProductRef, PreviewTileset>,
    invalid_tilemaps: BTreeSet<EntityUuid>,
    images: HashMap<AssetId, PreviewImage>,
    image_alpha_by_handle: HashMap<Handle<ImageAsset>, AlphaPixels>,
    materials: HashMap<AssetId, ShaderMaterial2d>,
    pick_scene_revision: u64,
    #[cfg(test)]
    source_assets: PreviewAssets,
}

struct PreviewImage {
    handle: Handle<ImageAsset>,
    alpha_pixels: Option<AlphaPixels>,
}

#[derive(PartialEq)]
struct PreviewTileset {
    handle: Handle<TileSet>,
    visual: TileSet,
    definitions: Arc<[TileDefinition]>,
}

struct SceneRow {
    id: EntityUuid,
    name: String,
    parent: Option<EntityUuid>,
    transform: Option<Transform>,
    render_order_2d: Option<RenderOrder2d>,
    origin_exempt: Option<OriginExempt>,
    model: Option<ModelScene3dSource>,
    mesh_3d: Option<Mesh3d>,
    material_3d: Option<StandardMaterial>,
    camera_3d: Option<Camera>,
    camera_owned: bool,
    gtao: Option<nara_render_data_3d::GtaoSettings>,
    directional: Option<DirectionalLight>,
    point: Option<PointLight>,
    spot: Option<SpotLight>,
    ambient: Option<AmbientLight>,
    sky: Option<SkyboxSource>,
    gradient: Option<nara_render_3d::ProceduralSky>,
    not_shadow_caster: Option<NotShadowCaster>,
    not_shadow_receiver: Option<NotShadowReceiver>,
    render_layers: Option<RenderLayers>,
    bounds: Option<SpatialMarker>,
    proxy: Option<(shaded::Proxy, nara_render_3d::Mesh3d)>,
    authored_visibility: Visibility,
    visibility: Visibility,
    map: Option<TilemapSource>,
    orientations: Option<nara_scene::components::TileOrientations>,
    tileset: Option<(Handle<TileSet>, Arc<[TileDefinition]>)>,
    sprite_3d: Option<Sprite3dSource>,
    sprite_animator: Option<SpriteAnimatorSource>,
    sprite: Option<SpriteSource>,
    collider: Option<ColliderSource>,
    geometry: Option<nara_scene::components::ColliderGeometrySource>,
    clip_mask: Option<ClipMask2d>,
    canvas_group: Option<CanvasGroup2d>,
    lighting_2d: Lighting2dRow,
}

impl PreviewScene {
    pub fn new() -> Result<Self, PreviewError> {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            ImagePlugin,
            SpatialPlugin,
            RenderPlugin::default(),
            FlatViewPlugin,
            ImagePreparePlugin,
            SpriteRenderPlugin,
            SpriteAnimationPlugin,
            Render3dCorePlugin,
        ))?;
        crate::gpu::enable_pass_profiling(&mut app)?;
        let target = RenderImage2d::allocate_handle()?;
        let camera = app
            .world_mut()?
            .spawn((
                Camera {
                    target: RenderTarget::Image(target),
                    clear_color: Some(Color::rgb(0.018, 0.024, 0.035)),
                    ..Camera::default()
                },
                Transform::IDENTITY,
            ))
            .id();
        let shaded = ShadedScene::new(app.world_mut()?, target)?;
        Ok(Self {
            ai: false,
            ai_overlay: Default::default(),
            full_rebuilds: 0,
            runtime: RuntimeInstance::start(app)?,
            camera,
            shaded,
            target,
            projection: None,
            document: None,
            flipbook_preview: None,
            animation: None,
            hidden: Default::default(),
            asset_root: None,
            entities: HashMap::new(),
            lighting_2d: PreviewCameraLighting2d::default(),
            support_2d: Preview2dSupportReport::default(),
            skipped_3d: Vec::new(),
            asset_errors: BTreeMap::new(),
            parity_3d: Preview3dParityReport::default(),
            tilesets: HashMap::new(),
            invalid_tilemaps: BTreeSet::new(),
            images: HashMap::new(),
            image_alpha_by_handle: HashMap::new(),
            materials: HashMap::new(),
            pick_scene_revision: 0,
            #[cfg(test)]
            source_assets: PreviewAssets::default(),
        })
    }

    pub const fn pick_revision(&self) -> u64 {
        self.pick_scene_revision
    }

    pub const fn full_rebuilds(&self) -> u64 {
        self.full_rebuilds
    }

    fn drive_preview(&mut self, delta: Duration) -> Result<(), PreviewError> {
        self.runtime.drive(delta)?;
        // Even a zero-duration render drive resamples the resident animation set.
        self.apply_flipbook_preview()
    }

    fn propagate_scene(&mut self) -> Result<(), PreviewError> {
        self.drive_preview(Duration::ZERO)?;
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                self.shaded.update_studio(world, &self.entities);
                self.lighting_2d.apply(world, &self.entities, self.camera);
            })
        })?;
        self.refresh_parity_3d();
        self.pick_scene_revision = self.pick_scene_revision.wrapping_add(1);
        Ok(())
    }

    fn refresh_parity_3d(&mut self) {
        let live =
            self.shaded
                .live_observations(self.runtime.world(), &self.entities, &self.asset_errors);
        let mut report = Preview3dParityReport::from_document_and_live(
            None,
            self.shaded.view_mode(),
            self.shaded.quality_tier(),
            live,
        );
        report.skipped_components = self.skipped_3d.clone();
        self.parity_3d = report;
    }

    pub fn support_2d(&self) -> &Preview2dSupportReport {
        &self.support_2d
    }

    pub fn parity_3d(&self) -> &Preview3dParityReport {
        &self.parity_3d
    }

    pub const fn view_mode_3d(&self) -> Preview3dViewMode {
        self.shaded.view_mode()
    }

    pub fn set_view_mode_3d(&mut self, mode: Preview3dViewMode) -> Result<(), PreviewError> {
        if self.shaded.view_mode() == mode {
            return Ok(());
        }
        self.shaded.set_view_mode(mode);
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                self.shaded.update_studio(world, &self.entities);
            })
        })?;
        self.refresh_parity_3d();
        Ok(())
    }

    pub const fn quality_3d(&self) -> RenderQualityTier {
        self.shaded.quality_tier()
    }

    pub fn set_quality_3d(&mut self, tier: RenderQualityTier) -> Result<(), PreviewError> {
        if self.shaded.quality_tier() == tier {
            return Ok(());
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                self.shaded.set_quality_tier(world, tier);
            })
        })?;
        self.refresh_parity_3d();
        Ok(())
    }

    pub fn missing_models(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.shaded.missing_models.values().copied()
    }

    pub(super) fn selected_3d(&self, id: EntityUuid) -> bool {
        self.shaded.selected.contains(&id)
    }

    /// Resolve an authored UUID in the current preview world. Re-resolve after a scene rebuild.
    pub fn entity(&self, id: EntityUuid) -> Option<Entity> {
        self.entities.get(&id).copied()
    }

    /// The source snapshot corresponding to the current ECS preview.
    pub fn document(&self) -> Option<&SceneDocument> {
        self.document.as_ref()
    }

    /// The entity providing fallback studio lighting in the preview world.
    pub fn studio_light(&self) -> Entity {
        self.shaded.studio
    }

    /// The preview-owned cameras in the same world as the authored entities.
    pub fn camera_2d(&self) -> Entity {
        self.camera
    }
    pub fn camera_3d(&self) -> Entity {
        self.shaded.camera
    }

    pub fn world(&self) -> &World {
        self.runtime.world()
    }

    pub fn extraction(&self) -> SpriteRenderStats {
        *self.runtime.world().resource::<SpriteRenderStats>()
    }
}

fn collider_draft<T: Schema>(entity: &SceneEntity) -> Option<&nara_reflect::ComponentValue> {
    let id = nara_reflect::ComponentTypeId::new(T::COMPONENT_ID);
    let record = entity.components.get(&id)?;
    nara_scene::authoring::validate_collider_draft_component(record, &id).ok()?;
    record.value()
}

pub(crate) fn typed<T: Schema>(entity: &SceneEntity) -> Result<Option<T>, PreviewError> {
    entity
        .typed::<T>()
        .map_err(|source| PreviewError::Component {
            entity: entity.id,
            component: T::COMPONENT_ID,
            source,
        })
}

fn visible_affine(world: &World, entity: Entity) -> Option<Affine2> {
    if !world.get::<InheritedVisibility>(entity)?.get() {
        return None;
    }
    projected_affine(world.get::<GlobalTransform>(entity)?)
}

fn projected_affine(global: &GlobalTransform) -> Option<Affine2> {
    let (origin, x_axis, y_axis, _) = global.affine_2d_axes();
    let affine = Affine2::from_cols(x_axis, y_axis, origin);
    affine.is_finite().then_some(affine)
}

fn presentation_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    let global = world.get::<GlobalTransform>(entity)?;
    Some(
        world
            .get_resource::<nara_render_data::CameraPresentationPoses>()
            .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
    )
}
