use super::*;
use nara_editor_gizmo::LightOverlay3d;

impl PreviewScene {
    pub fn world_3d(&self, id: EntityUuid) -> Option<Affine3A> {
        self.runtime
            .world()
            .get::<GlobalTransform>(*self.entities.get(&id)?)
            .map(GlobalTransform::affine)
    }
    pub fn marker(&self, id: EntityUuid) -> Option<SpatialMarker> {
        self.shaded.markers.get(&id).copied()
    }

    pub(crate) fn sprite_quad(
        &self,
        id: EntityUuid,
        pose: Affine3A,
        camera: ViewportCamera3D,
    ) -> Option<nara_render_data_3d::Sprite3dPickQuad> {
        use nara_editor_core::viewport3d::ViewportProjection3D;
        let entity = *self.entities.get(&id)?;
        let world = self.world();
        let sprite = world.get::<Sprite3d>(entity)?;
        let layers = world
            .get::<RenderLayers>(entity)
            .copied()
            .unwrap_or(sprite.render_layers);
        if !layers.intersects(RenderLayers::DEFAULT) {
            return None;
        }
        let transform = GlobalTransform::from_affine(pose);
        let toward = match camera.projection() {
            ViewportProjection3D::Orthographic { .. } => -camera.forward(),
            ViewportProjection3D::Perspective { .. } => camera.position() - transform.translation(),
        };
        let image = match &sprite.image {
            AssetSlot::Inline(image) => Some(image.clone()),
            AssetSlot::Product(key) => self.shaded.surfaces.images.get(key).cloned().map(Arc::new),
            AssetSlot::Handle(handle) => world
                .resource::<Assets<ImageAsset>>()
                .get(*handle)
                .cloned()
                .map(Arc::new),
        };
        sprite.pick_quad(
            entity,
            &transform,
            toward,
            world.get(entity),
            world.get(entity),
            layers,
            image,
        )
    }

    pub(crate) fn pick_candidates(
        &self,
        id: EntityUuid,
        marker: SpatialMarker,
        world: Affine3A,
        camera: ViewportCamera3D,
    ) -> impl Iterator<Item = nara_editor_core::viewport3d::PickCandidate3D> + use<> {
        use nara_editor_core::viewport3d::PickCandidate3D;
        let sprite = marker
            .sprite
            .then(|| self.sprite_quad(id, world, camera))
            .flatten()
            .and_then(|quad| PickCandidate3D::from_sprite_3d_quad(id, quad));
        let geometry = self.entities.get(&id).and_then(|&entity| {
            let instance = self.world().get::<shaded::Instance>(entity);
            if marker.sprite && instance.is_none() && self.world().get::<Mesh3d>(entity).is_none() {
                return None;
            }
            let bounds = PickCandidate3D::new(id, marker.bounds, world)?;
            if let Some(instance) = instance
                && !instance.model.triangles.is_empty()
            {
                return Some(bounds.with_triangles(instance.model.triangles.clone()));
            }
            Some(bounds)
        });
        sprite.into_iter().chain(geometry)
    }

    pub fn visible_pose(&self, id: EntityUuid) -> Option<Affine3A> {
        if !self
            .runtime
            .world()
            .get::<InheritedVisibility>(*self.entities.get(&id)?)?
            .get()
        {
            return None;
        }
        presentation_affine(self.world(), *self.entities.get(&id)?)
    }

    /// Whether the authored components suggest the 3D viewport for automatic mode selection.
    pub fn has_3d(&self) -> bool {
        self.shaded
            .markers
            .values()
            .any(|marker| marker.suggests_3d_view)
    }
    pub(crate) fn visible_3d(
        &self,
    ) -> impl Iterator<Item = (EntityUuid, SpatialMarker, Affine3A)> + '_ {
        self.shaded
            .markers
            .iter()
            .filter_map(|(&id, &bounds)| Some((id, bounds, self.visible_pose(id)?)))
    }
}

pub fn is_3d(entity: &SceneEntity) -> bool {
    entity
        .typed::<CameraSource>()
        .ok()
        .flatten()
        .is_some_and(|c| c.pipeline == CameraKind::Pbr3d)
        || entity.components.iter().any(|(key, component)| {
            if key.as_str() == "nara.VirtualCamera" {
                return component
                    .value()
                    .and_then(|value| value.get("kind"))
                    .and_then(|kind| kind.get("Pbr3d"))
                    .is_some();
            }
            let Some(name) = key.as_str().strip_prefix("nara.") else {
                return false;
            };
            name.strip_suffix("Source").unwrap_or(name).ends_with("3d")
                || matches!(
                    name,
                    "DirectionalLight"
                        | "PointLight"
                        | "SpotLight"
                        | "AmbientLight"
                        | "ProceduralSky"
                        | "SkyboxSource"
                        | "NotShadowCaster"
                        | "NotShadowReceiver"
                )
        })
}

/// Compact geometry shared by picking, selection framing and the shaded preview.
#[derive(Clone, Copy)]
pub struct SpatialMarker {
    pub(crate) bounds: Aabb3d,
    pub(crate) collider: Option<ColliderOverlay3d>,
    pub(super) light: Option<LightOverlay3d>,
    pub(crate) sprite: bool,
    pub(crate) camera: bool,
    pub(crate) empty: bool,
    suggests_3d_view: bool,
}

impl SpatialMarker {
    pub const fn is_camera(&self) -> bool {
        self.camera
    }
    pub const fn is_empty(&self) -> bool {
        self.empty
    }

    pub const fn bounds(&self) -> Aabb3d {
        self.bounds
    }

    pub const fn collider(&self) -> Option<ColliderOverlay3d> {
        self.collider
    }

    pub(super) fn read(
        entity: &SceneEntity,
        suggests_3d_view: bool,
        directional: Option<DirectionalLight>,
        spot: Option<SpotLight>,
        point: Option<PointLight>,
    ) -> Result<Self, PreviewError> {
        let camera =
            typed::<CameraSource>(entity)?.is_some_and(|c| c.pipeline == CameraKind::Pbr3d);
        let light = if let Some(light) = directional {
            Some(LightOverlay3d::Directional {
                position: Vec3::ZERO,
                direction: Vec3::NEG_Z,
                length: 1.,
                color: light.color,
            })
        } else if let Some(light) = spot {
            Some(LightOverlay3d::Spot {
                position: Vec3::ZERO,
                direction: Vec3::NEG_Z,
                range: light.range,
                inner_angle: light.inner_angle,
                outer_angle: light.outer_angle,
                color: light.color,
            })
        } else {
            point.map(|light| LightOverlay3d::Point {
                position: Vec3::ZERO,
                range: light.range,
                color: light.color,
            })
        };
        let mut half = Vec3::splat(if light.is_some() { 0.28 } else { 0.5 });
        let source = match typed::<Collider3dSource>(entity) {
            Ok(source) => source,
            Err(err) => {
                let draft = collider_draft::<Collider3dSource>(entity).ok_or(err)?;
                let half_extents = Vec3::splat(0.5);
                return Ok(Self {
                    bounds: Aabb3d::from_center_half_extents(Vec3::ZERO, half_extents)
                        .expect("unit bounds"),
                    collider: nara_editor_core::ColliderProduct::for_value(draft)
                        .map(|_| ColliderOverlay3d::Box { half_extents }),
                    sprite: false,
                    camera,
                    empty: false,
                    suggests_3d_view,
                    light,
                });
            }
        };
        if let Some(c) = &source {
            let measured = match c.shape.as_str() {
                "trimesh" | "convex_hull" => Some(Aabb3d::from_points(c.vertices.iter().copied())),
                "heightfield" => {
                    let scale = c.heightfield_scale;
                    Some(Aabb3d::from_points(c.heights.0.iter().flat_map(|height| {
                        [-0.5, 0.5].map(|edge| Vec3::new(edge, *height, edge) * scale)
                    })))
                }
                _ => None,
            };
            if let Some(bounds) = measured {
                return Ok(Self {
                    bounds: bounds.filter(|_| c.validate().is_ok()).unwrap_or_else(|| {
                        Aabb3d::from_center_half_extents(Vec3::ZERO, Vec3::splat(0.5))
                            .expect("unit bounds")
                    }),
                    collider: None,
                    sprite: false,
                    camera,
                    empty: false,
                    suggests_3d_view,
                    light,
                });
            }
        }
        let collider = source.map(|c| {
            let radius = c.radius;
            let half_height = c.half_height;
            match c.shape.as_str() {
                // Product-backed shapes have no authored dimensions. Use the same
                // unit proxy for drawing, picking and framing until geometry is available.
                "mesh_bounds" | "mesh_trimesh" | "convex_hull_set" => {
                    half = Vec3::splat(0.5);
                    ColliderOverlay3d::Box { half_extents: half }
                }
                "sphere" => {
                    half = Vec3::splat(radius);
                    ColliderOverlay3d::Sphere { radius }
                }
                "capsule_y" => {
                    half = Vec3::new(radius, half_height + radius, radius);
                    ColliderOverlay3d::Capsule {
                        half_height,
                        radius,
                    }
                }
                "cylinder_y" => {
                    half = Vec3::new(radius, half_height, radius);
                    ColliderOverlay3d::Cylinder {
                        half_height,
                        radius,
                    }
                }
                _ => {
                    half = c.half_extents;
                    ColliderOverlay3d::Box { half_extents: half }
                }
            }
        });
        let bounds = Aabb3d::from_center_half_extents(Vec3::ZERO, half)
            .ok_or(PreviewError::InvalidExtent)?;
        Ok(Self {
            bounds,
            collider,
            sprite: false,
            camera,
            empty: !suggests_3d_view,
            suggests_3d_view,
            light,
        })
    }

    pub(crate) fn light(self, world: Affine3A, selected: bool) -> Option<LightOverlay3d> {
        let mut light = self.light?;
        let center = world.translation.into();
        let forward = world.transform_vector3(Vec3::NEG_Z);
        match &mut light {
            LightOverlay3d::Directional {
                position,
                direction,
                ..
            } => {
                *position = center;
                *direction = forward;
            }
            LightOverlay3d::Spot {
                position,
                direction,
                range,
                ..
            } => {
                *position = center;
                *direction = forward;
                if !selected {
                    *range = range.min(1.0);
                }
            }
            LightOverlay3d::Point {
                position, range, ..
            } => {
                *position = center;
                if !selected {
                    *range = range.min(0.28);
                }
            }
        }
        Some(light)
    }
}
