use super::*;
use nara_editor_core::{
    viewport::{
        Preview3dCameraStatus, Preview3dLiveObservations, Preview3dMissingProduct,
        Preview3dProxyEntry,
    },
    viewport3d::ViewportProjection3D,
};
use nara_render_3d::{GtaoSettings, MsaaSamples};

struct ResolvedGameCamera {
    entity: Entity,
    camera: Camera,
    sky_owner: Option<EntityUuid>,
}

impl ShadedScene {
    fn visible_light_counts(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
    ) -> (usize, usize) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };
        let scene_lights = self.lights.iter().filter(|id| visible(id)).count();
        let mut model_lights = 0usize;
        for id in self.markers.keys() {
            if !visible(id) {
                continue;
            }
            if let Some(&entity) = entities.get(id)
                && let Some(instance) = world.get::<Instance>(entity)
            {
                model_lights += instance.light_count;
            }
        }
        (scene_lights, model_lights)
    }

    fn resolve_active_game_camera(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
    ) -> (
        Preview3dCameraStatus,
        Option<ResolvedGameCamera>,
        usize,
        usize,
    ) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };

        let authored_cam_count = self.cameras.len();
        let mut best_authored: Option<(i32, EntityUuid, &AuthoredCamera3d)> = None;
        for (&id, cam) in &self.cameras {
            if !cam.source.enabled || !visible(&id) {
                continue;
            }
            if best_authored
                .as_ref()
                .is_none_or(|best| (cam.source.order, id) < (best.0, best.1))
            {
                best_authored = Some((cam.source.order, id, cam));
            }
        }

        let mut model_cam_count = 0usize;
        let mut disabled_model_cams = 0usize;
        let mut best_model: Option<(EntityUuid, &ModelEmbeddedCamera, Option<RenderLayers>)> = None;
        for &owner_id in self.markers.keys() {
            let Some(&ecs_entity) = entities.get(&owner_id) else {
                continue;
            };
            let Some(instance) = world.get::<Instance>(ecs_entity) else {
                continue;
            };
            let owner_visible = visible(&owner_id);
            for cam in &instance.cameras {
                if cam.enabled {
                    model_cam_count += 1;
                    if owner_visible
                        && best_model.is_none()
                        && world
                            .get::<InheritedVisibility>(cam.entity)
                            .is_some_and(|v| v.get())
                    {
                        best_model = Some((owner_id, cam, instance.layers));
                    }
                } else {
                    disabled_model_cams += 1;
                }
            }
        }

        let total_cameras = authored_cam_count + model_cam_count;

        if let Some((order, id, cam)) = best_authored
            && (order <= 0 || best_model.is_none())
            && let Some(&ecs_entity) = entities.get(&id)
        {
            return (
                Preview3dCameraStatus::AuthoredEntity {
                    entity: id,
                    name: cam.name.clone(),
                    order,
                },
                Some(ResolvedGameCamera {
                    entity: ecs_entity,
                    camera: cam.source,
                    sky_owner: Some(id),
                }),
                total_cameras,
                model_cam_count,
            );
        }

        if let Some((owner_id, cam, layers)) = best_model {
            return (
                Preview3dCameraStatus::ModelEmbedded {
                    entity: owner_id,
                    model_node: cam.node_id,
                    name: cam.name.clone(),
                },
                Some(ResolvedGameCamera {
                    entity: cam.entity,
                    camera: Camera {
                        projection: cam.projection,
                        render_layers: layers.unwrap_or_default(),
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                aspect_ratio: cam.aspect_ratio,
                                ..Default::default()
                            },
                        ),
                        ..Camera::pbr_3d()
                    },
                    sky_owner: Some(owner_id),
                }),
                total_cameras,
                model_cam_count,
            );
        }

        let reason = if !self.cameras.is_empty() {
            "Authored PBR cameras exist, but none are enabled and visible"
        } else if model_cam_count > 0 {
            "Enabled embedded cameras exist, but none are visible"
        } else if disabled_model_cams > 0 {
            "Model contains embedded camera(s), but ModelScene3dSource.enable_cameras is false"
        } else if !self.missing_models.is_empty() {
            "No authored PBR camera in scene (model assets pending or missing)"
        } else {
            "No authored PBR camera or enabled model camera in scene"
        };
        (
            Preview3dCameraStatus::NoAuthoredCamera {
                reason: reason.to_owned(),
            },
            None,
            total_cameras,
            model_cam_count,
        )
    }

    pub fn update_studio(&mut self, world: &mut World, entities: &HashMap<EntityUuid, Entity>) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };
        let (scene_lights, model_lights) = self.visible_light_counts(world, entities);
        let has_authored_light = scene_lights + model_lights > 0;
        let has_authored_ambient = self.ambient.iter().any(visible);

        let active = self
            .view_mode
            .is_game_camera()
            .then(|| self.resolve_active_game_camera(world, entities).1)
            .flatten();
        let fallback_sky = |id: &EntityUuid, sky: &AuthoredSky| {
            if !visible(id) {
                return false;
            }
            if !self.view_mode.is_game_camera() {
                return true;
            }
            if sky.camera_owned {
                return false;
            }
            let layers = entities
                .get(id)
                .and_then(|&e| world.get::<RenderLayers>(e))
                .copied()
                .unwrap_or_default();
            let mask = active.as_ref().map_or(RenderLayers::DEFAULT, |resolved| {
                resolved.camera.render_layers
            });
            mask.intersects(layers)
        };
        let authored_sky = active
            .as_ref()
            .and_then(|resolved| resolved.sky_owner)
            .filter(visible)
            .and_then(|id| self.skies.get(&id))
            .or_else(|| {
                self.skies
                    .iter()
                    .find_map(|(id, sky)| fallback_sky(id, sky).then_some(sky))
            })
            .map(|sky| sky.components.clone());

        if self.view_mode.is_game_camera() {
            self.studio_fill_active = false;
            let mut studio = world.entity_mut(self.studio);
            set_optional(&mut studio, None::<DirectionalLight>);
            set_optional(&mut studio, None::<AmbientLight>);

            let (sky, gradient) = authored_sky.unwrap_or((None, None));
            let mut camera = world.entity_mut(self.camera);
            set_optional(&mut camera, sky);
            set_optional(&mut camera, gradient);
            if let Some(mut outline) = camera.get_mut::<OutlineSettings3d>() {
                outline.enabled = false;
            }
            return;
        }

        let fallback = !has_authored_light;
        let ambient = !has_authored_ambient;
        self.studio_fill_active = fallback;
        let mut studio = world.entity_mut(self.studio);
        set_optional(
            &mut studio,
            fallback.then_some(DirectionalLight {
                intensity: 3.2,
                color: Color::rgb(1.0, 0.94, 0.86),
                shadows_enabled: false,
            }),
        );
        set_optional(
            &mut studio,
            (fallback && ambient).then_some(AmbientLight {
                color: Color::rgb(0.81, 0.89, 1.0),
                intensity: 0.42,
            }),
        );
        let (sky, gradient) = authored_sky.unwrap_or_else(|| {
            (
                None,
                fallback.then_some(ProceduralSky {
                    zenith: Color::rgb(0.024, 0.041, 0.072),
                    horizon: Color::rgb(0.11, 0.145, 0.19),
                    ground: Color::rgb(0.032, 0.042, 0.058),
                }),
            )
        });
        let mut camera = world.entity_mut(self.camera);
        set_optional(&mut camera, sky);
        set_optional(&mut camera, gradient);
        if let Some(mut outline) = camera.get_mut::<OutlineSettings3d>() {
            outline.enabled = true;
        }
    }

    pub fn live_observations(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
        asset_errors: &BTreeMap<AssetProductRef, String>,
    ) -> Preview3dLiveObservations {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };
        let (scene_lights, model_lights) = self.visible_light_counts(world, entities);
        let (camera, _, authored_camera_count, model_camera_count) =
            self.resolve_active_game_camera(world, entities);

        let proxies = self
            .proxied
            .iter()
            .filter(|(id, _)| visible(id))
            .map(|(&entity, reason)| Preview3dProxyEntry {
                entity,
                name: self.names.get(&entity).cloned().unwrap_or_default(),
                reason: reason.clone(),
            })
            .collect();

        let mut missing_products = Vec::new();
        let mut push_missing = |map: &HashMap<EntityUuid, AssetProductRef>, kind: &str| {
            let mut entries: Vec<(EntityUuid, AssetProductRef)> =
                map.iter().map(|(&id, &product)| (id, product)).collect();
            entries.sort_by_key(|(id, product)| (*id, *product));
            for (entity, product) in entries {
                let reason = asset_errors
                    .get(&product)
                    .or_else(|| asset_errors.get(&AssetProductRef::primary(product.source_id())))
                    .cloned()
                    .unwrap_or_else(|| {
                        "Asset product pending preparation or missing from project database"
                            .to_owned()
                    });
                missing_products.push(Preview3dMissingProduct {
                    entity,
                    product,
                    kind: kind.to_owned(),
                    reason,
                });
            }
        };
        push_missing(&self.missing_models, "model");
        push_missing(&self.missing_meshes, "mesh");
        push_missing(&self.missing_materials, "material");
        push_missing(&self.missing_skies, "skybox_image");

        Preview3dLiveObservations {
            camera: Some(camera),
            studio_fill_active: !self.view_mode.is_game_camera() && self.studio_fill_active,
            authored_light_count: scene_lights + model_lights,
            model_light_count: model_lights,
            authored_camera_count,
            model_camera_count,
            proxies,
            missing_products,
        }
    }

    pub fn prepare_view(
        &mut self,
        world: &mut World,
        camera: ViewportCamera3D,
        extent: Extent2d,
        shading: CameraShading3d,
        selection: &[EntityUuid],
        entities: &HashMap<EntityUuid, Entity>,
    ) -> Result<(), PreviewError> {
        world.insert_resource(self.quality_tier);
        world.insert_resource(ShadowConfig3d::for_quality_tier(self.quality_tier));
        self.update_studio(world, entities);

        if selection.len() != self.selected.len()
            || selection.iter().any(|id| !self.selected.contains(id))
        {
            self.scratch.clear();
            self.scratch.extend(selection.iter().copied());
            for id in self.selected.symmetric_difference(&self.scratch) {
                if let Some(&entity) = entities.get(id) {
                    outline(world, entity, self.scratch.contains(id));
                }
            }
            std::mem::swap(&mut self.selected, &mut self.scratch);
        }

        let size = camera.panel_size().as_vec2();
        let mut viewport = ViewportRect::from_extent(extent).ok_or(PreviewError::InvalidExtent)?;

        if self.view_mode.is_game_camera() {
            let (_, resolved, _, _) = self.resolve_active_game_camera(world, entities);
            let game_camera = resolved.as_ref().map(|resolved| resolved.entity);
            let origin_exempt = resolved
                .as_ref()
                .is_some_and(|resolved| is_origin_exempt(world, resolved.entity));
            let (transform, affine_override, mut game) = if let Some(resolved) = resolved {
                let global = presentation_affine(world, resolved.entity)
                    .ok_or(PreviewError::InvalidCamera)?;
                viewport = match (
                    resolved.camera.viewport,
                    resolved.camera.normalized_viewport,
                ) {
                    (None, None) => viewport,
                    (None, Some(edges)) => {
                        edges.resolve(extent).ok_or(PreviewError::InvalidCamera)?
                    }
                    (Some(rect), None) => ViewportRect::new(
                        rect.physical_x,
                        rect.physical_y,
                        rect.physical_width
                            .min(extent.width.saturating_sub(rect.physical_x)),
                        rect.physical_height
                            .min(extent.height.saturating_sub(rect.physical_y)),
                    )
                    .ok_or(PreviewError::InvalidCamera)?,
                    _ => return Err(PreviewError::InvalidCamera),
                };
                let aspect = resolved
                    .camera
                    .pbr()
                    .ok_or(PreviewError::InvalidCamera)?
                    .aspect_ratio
                    .or(Some(
                        viewport.physical_width as f32 / viewport.physical_height as f32,
                    ));
                let valid = |affine: Affine3A| {
                    resolved
                        .camera
                        .projection
                        .view_mapping_for_aspect(affine.into(), viewport, aspect)
                        .is_some()
                };
                if !valid(global) {
                    return Err(PreviewError::InvalidCamera);
                }
                let affine_override = Some(SpatialAffineOverride(global.as_daffine3()));
                let transform = Transform::try_from_affine(global)
                    .filter(|pose| valid(pose.affine()))
                    .or_else(|| {
                        let position = Vec3::from(global.translation);
                        let forward = global.transform_vector3(Vec3::NEG_Z);
                        let up = global.transform_vector3(Vec3::Y);
                        Transform::from_looking_to(position, forward, up)
                            .filter(|pose| valid(pose.affine()))
                    })
                    .ok_or(PreviewError::InvalidCamera)?;
                (transform, affine_override, resolved.camera)
            } else {
                let transform =
                    Transform::from_looking_to(camera.position(), camera.forward(), camera.up())
                        .ok_or(PreviewError::InvalidCamera)?;
                (
                    transform,
                    None,
                    Camera {
                        projection: projection_from_viewport(camera.projection()),
                        ..Camera::pbr_3d()
                    },
                )
            };

            let gtao = game_camera
                .and_then(|e| world.get::<GtaoSettings>(e))
                .copied();
            let mut entity = world.entity_mut(self.camera);
            entity.insert(transform);
            set_optional(&mut entity, affine_override);
            set_optional(&mut entity, origin_exempt.then_some(OriginExempt));
            set_optional(&mut entity, gtao);
            if let Some(mut outline) = entity.get_mut::<OutlineSettings3d>() {
                outline.enabled = false;
            }
            let mut view = entity
                .get_mut::<Camera>()
                .ok_or(PreviewError::MissingCamera)?;
            game.target = view.target;
            game.clear_color.get_or_insert(Color::BLACK);
            let config = game.pbr_mut().ok_or(PreviewError::InvalidCamera)?;
            config
                .aspect_ratio
                .get_or_insert(viewport.physical_width as f32 / viewport.physical_height as f32);
            config.history_cut = view.pbr().and_then(|c| c.history_cut);
            if !view.enabled || self.last_game_camera != game_camera {
                game.reset_history();
            }
            self.last_game_camera = game_camera;
            *view = game.with_viewport(viewport);
            return Ok(());
        }

        let transform =
            Transform::from_looking_to(camera.position(), camera.forward(), camera.up())
                .ok_or(PreviewError::InvalidCamera)?;
        let mut entity = world.entity_mut(self.camera);
        entity.insert(transform);
        set_optional(&mut entity, None::<SpatialAffineOverride>);
        set_optional(&mut entity, None::<OriginExempt>);
        set_optional(
            &mut entity,
            (shading == CameraShading3d::AmbientOcclusion).then(GtaoSettings::default),
        );
        if let Some(mut outline) = entity.get_mut::<OutlineSettings3d>() {
            outline.enabled = true;
        }
        let mut view = entity
            .get_mut::<Camera>()
            .ok_or(PreviewError::MissingCamera)?;
        if self.last_game_camera.take().is_some() || !view.enabled {
            view.reset_history();
        }
        view.enabled = true;
        view.order = 0;
        view.viewport_clear = false;
        view.render_layers = RenderLayers::DEFAULT;
        view.viewport = Some(viewport);
        view.clear_color = Some(STUDIO_CLEAR_COLOR);
        let config = view.pbr_mut().ok_or(PreviewError::InvalidCamera)?;
        config.shading = shading;
        config.exposure = 0.;
        config.aspect_ratio = Some(size.x / size.y);
        config.msaa = MsaaSamples::Off;
        view.projection = projection_from_viewport(camera.projection());
        Ok(())
    }
}

fn projection_from_viewport(projection: ViewportProjection3D) -> CameraProjection {
    match projection {
        ViewportProjection3D::Perspective {
            fov_y_radians,
            near,
        } => CameraProjection::Perspective {
            fov_y: fov_y_radians,
            near,
            far: None,
        },
        ViewportProjection3D::Orthographic {
            vertical_size,
            near,
            far,
        } => CameraProjection::Orthographic {
            zoom: 1.,
            height: vertical_size,
            near,
            far,
        },
    }
}
