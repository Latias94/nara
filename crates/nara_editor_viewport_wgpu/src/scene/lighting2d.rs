use std::collections::{BTreeMap, HashMap};

use nara_core::EntityUuid;
use nara_ecs::{Entity, EntityWorldMut, World};
use nara_render_2d::{lighting::TilemapOccluder2d, tilemap::Tilemap};
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightInfluence2d, LightOccluder2d, LightOccluderOptions2d,
    LightOccluderShape2d, LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d,
    Lighting2d, LightingRaster2d, LocalLightOptics2d, PointLight2d, SpotLight2d,
    TilemapOccluderSource2d, Unlit2d,
};
use nara_scene::{components::CameraSource, spatial::InheritedVisibility};

use super::{PreviewError, SceneEntity, SceneRow, set_optional, typed};

pub(super) struct Lighting2dRow {
    directional: Option<DirectionalLight2d>,
    point: Option<PointLight2d>,
    spot: Option<SpotLight2d>,
    occluder: Option<LightOccluder2d>,
    occluder_shape: Option<LightOccluderShape2d>,
    shadow: Option<LightShadow2d>,
    influence: Option<LightInfluence2d>,
    receiver: Option<LightReceiver2d>,
    occluder_options: Option<LightOccluderOptions2d>,
    optics: Option<LocalLightOptics2d>,
    surface: Option<LightSurface2d>,
    emissive: Option<Emissive2d>,
    transmittance: Option<LightTransmittance2d>,
    raster: Option<LightingRaster2d>,
    tilemap_occluder: Option<TilemapOccluderSource2d>,
    pub(super) camera: Option<CameraSource>,
    unlit: Option<Unlit2d>,
    ambient: Option<Lighting2d>,
}

impl Lighting2dRow {
    pub(super) fn read(entity: &SceneEntity) -> Result<Self, PreviewError> {
        Ok(Self {
            directional: typed(entity)?,
            point: typed(entity)?,
            spot: typed(entity)?,
            occluder: typed(entity)?,
            occluder_shape: typed(entity)?,
            shadow: typed(entity)?,
            influence: typed(entity)?,
            receiver: typed(entity)?,
            occluder_options: typed(entity)?,
            optics: typed(entity)?,
            surface: typed(entity)?,
            emissive: typed(entity)?,
            transmittance: typed(entity)?,
            raster: typed(entity)?,
            tilemap_occluder: typed(entity)?,
            camera: typed(entity)?,
            unlit: typed(entity)?,
            ambient: typed(entity)?,
        })
    }

    pub(super) fn apply(self, entity: &mut EntityWorldMut<'_>) {
        set_optional(entity, self.directional);
        set_optional(entity, self.point);
        set_optional(entity, self.spot);
        set_optional(entity, self.shadow);
        set_optional(entity, self.influence);
        set_optional(entity, self.receiver);
        set_optional(entity, self.occluder_options);
        set_optional(entity, self.optics);
        set_optional(entity, self.surface);
        set_optional(entity, self.emissive);
        set_optional(entity, self.transmittance);
        set_optional(entity, self.raster);
        set_optional(entity, self.tilemap_occluder);
        if let Some(source) = self
            .tilemap_occluder
            .filter(|_| entity.contains::<Tilemap>())
        {
            if entity.get::<TilemapOccluder2d>().is_none_or(|current| {
                current.inset != source.inset || current.corner_chamfer != source.corner_chamfer
            }) {
                entity.insert(TilemapOccluder2d::from(source));
            }
        } else if entity.contains::<TilemapOccluder2d>() {
            entity.remove::<TilemapOccluder2d>();
        }
        set_optional(entity, self.unlit);
        set_optional(entity, self.ambient);
        let has_occluder_shape = self.occluder_shape.is_some();
        set_optional(entity, self.occluder_shape);
        set_optional(
            entity,
            self.occluder
                .or_else(|| has_occluder_shape.then(LightOccluder2d::default)),
        );
    }
}

#[derive(Default)]
pub(super) struct PreviewCameraLighting2d {
    ambient: BTreeMap<EntityUuid, Lighting2d>,
    cameras: BTreeMap<EntityUuid, (CameraSource, Option<LightingRaster2d>)>,
}

impl PreviewCameraLighting2d {
    pub(super) fn sync_rows(&mut self, rows: &[SceneRow], removed: &[EntityUuid]) {
        for id in removed {
            self.ambient.remove(id);
            self.cameras.remove(id);
        }
        for row in rows {
            self.sync(row.id, &row.lighting_2d);
        }
    }

    pub(super) fn sync(&mut self, id: EntityUuid, row: &Lighting2dRow) {
        if let Some(ambient) = row.ambient {
            self.ambient.insert(id, ambient);
        } else {
            self.ambient.remove(&id);
        }
        if let Some(source) = row.camera {
            self.cameras.insert(id, (source, row.raster));
        } else {
            self.cameras.remove(&id);
        }
    }

    pub(super) fn apply(
        &self,
        world: &mut World,
        entities: &HashMap<EntityUuid, Entity>,
        camera: Entity,
    ) {
        let visible = |id: &EntityUuid| {
            entities.get(id).is_some_and(|&entity| {
                world
                    .get::<InheritedVisibility>(entity)
                    .copied()
                    .is_some_and(InheritedVisibility::get)
            })
        };
        let selected = self
            .cameras
            .iter()
            .filter(|(id, (source, _))| {
                source.enabled
                    && source.pipeline == nara_scene::components::CameraKind::Flat2d
                    && visible(id)
            })
            .min_by_key(|(id, (source, _))| (source.order, **id));
        let (ambient, raster) = match selected {
            Some((id, (_, raster))) => (self.ambient.get(id).copied(), *raster),
            None => (
                self.ambient.iter().find_map(|(id, lighting)| {
                    (!self.cameras.contains_key(id) && visible(id)).then_some(*lighting)
                }),
                None,
            ),
        };
        let mut camera = world.entity_mut(camera);
        set_optional(&mut camera, ambient);
        set_optional(&mut camera, raster);
    }
}
