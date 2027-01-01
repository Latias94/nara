use super::*;
use nara_asset::model::{ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind};
use nara_render_3d::{NotShadowCaster, NotShadowReceiver};
use nara_scene::spatial::MorphWeights3d;

impl Instance {
    pub(super) fn spawn(
        world: &mut World,
        parent: Entity,
        model: &Arc<PreparedModel>,
        options: SpawnInstanceOptions,
        clay: &StandardMaterial,
    ) -> Self {
        let nodes: Vec<_> = model
            .transforms
            .iter()
            .map(|pose| world.spawn(*pose).id())
            .collect();
        let mut meshes = Vec::new();
        let mut roots = Vec::new();
        let mut light_count = 0usize;
        let mut cameras = Vec::new();
        for ((node, &entity), skin) in model.model.nodes().iter().zip(&nodes).zip(&model.skins) {
            let owner = match node.parent {
                Some(index) => nodes[index as usize],
                None => {
                    roots.push(entity);
                    parent
                }
            };
            world.entity_mut(entity).insert(ChildOf(owner));
            for primitive in &node.primitives {
                let surface = options
                    .material
                    .or(primitive.material)
                    .map_or_else(|| clay.clone(), StandardMaterial::product);
                let mut child = world.spawn((
                    ChildOf(entity),
                    Mesh3d::product(primitive.mesh),
                    surface,
                    Transform::IDENTITY,
                ));
                if let Some(layers) = options.layers {
                    child.insert(layers);
                }
                if options.not_shadow_caster {
                    child.insert(NotShadowCaster);
                }
                if options.not_shadow_receiver {
                    child.insert(NotShadowReceiver);
                }
                if let Some(skin) = skin {
                    child.insert(skin.clone());
                }
                let weights = node
                    .morph_weights
                    .as_deref()
                    .unwrap_or_else(|| model.meshes[&primitive.mesh].default_morph_weights());
                if !weights.is_empty() {
                    child.insert(MorphWeights3d {
                        weights: weights.to_vec(),
                    });
                }
                meshes.push(child.id());
            }
            if let Some(light) = &node.light
                && spawn_model_light(world, entity, light, options.enable_shadows, options.layers)
            {
                light_count += 1;
            }
            if let Some(camera) = &node.camera
                && let Some(embedded) = spawn_model_camera(
                    world,
                    entity,
                    node.id,
                    &node.name,
                    camera,
                    options.enable_cameras,
                )
            {
                cameras.push(embedded);
            }
        }
        Self {
            model: Arc::clone(model),
            material: options.material,
            enable_cameras: options.enable_cameras,
            enable_shadows: options.enable_shadows,
            layers: options.layers,
            not_shadow_caster: options.not_shadow_caster,
            not_shadow_receiver: options.not_shadow_receiver,
            roots,
            meshes: meshes.into(),
            light_count,
            cameras,
        }
    }
}

fn spawn_model_light(
    world: &mut World,
    parent: Entity,
    light: &ModelLight,
    enable_shadows: bool,
    layers: Option<RenderLayers>,
) -> bool {
    let Some((scale, rotation, translation)) = light.local_axes.try_decompose_trs() else {
        return false;
    };
    let pose = Transform {
        scale,
        rotation,
        translation,
    };
    let [r, g, b] = light.color.to_array();
    let color = Color::rgb(r, g, b);
    let intensity = light.intensity;
    let mut child = world.spawn((ChildOf(parent), pose));
    if let Some(layers) = layers {
        child.insert(layers);
    }
    match light.kind {
        ModelLightKind::Directional => {
            child.insert(DirectionalLight {
                color,
                intensity,
                shadows_enabled: enable_shadows,
            });
        }
        ModelLightKind::Point { range } => {
            child.insert(PointLight {
                color,
                intensity,
                range: range.unwrap_or(f32::MAX),
                shadows_enabled: enable_shadows && range.is_some(),
            });
        }
        ModelLightKind::Spot {
            range,
            inner_angle,
            outer_angle,
        } => {
            child.insert(SpotLight {
                color,
                intensity,
                range: range.unwrap_or(f32::MAX),
                inner_angle,
                outer_angle,
                shadows_enabled: enable_shadows && range.is_some(),
            });
        }
    }
    true
}

fn spawn_model_camera(
    world: &mut World,
    parent: Entity,
    node_id: EntityUuid,
    node_name: &str,
    camera: &ModelCamera,
    enabled: bool,
) -> Option<ModelEmbeddedCamera> {
    let (scale, rotation, translation) = camera.local_axes.try_decompose_trs()?;
    let pose = Transform {
        scale,
        rotation,
        translation,
    };
    let (projection, aspect_ratio) = match camera.projection {
        ModelCameraProjection::Perspective {
            vertical_fov,
            aspect_ratio,
            near,
            far,
        } => (
            CameraProjection::Perspective {
                fov_y: vertical_fov,
                near,
                far,
            },
            aspect_ratio,
        ),
        ModelCameraProjection::Orthographic {
            half_width,
            half_height,
            near,
            far,
        } => (
            CameraProjection::Orthographic {
                zoom: 1.,
                height: half_height * 2.0,
                near,
                far,
            },
            Some(half_width / half_height),
        ),
    };
    let entity = world.spawn((ChildOf(parent), pose)).id();
    let name = camera
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| node_name.to_owned());
    Some(ModelEmbeddedCamera {
        entity,
        node_id,
        name,
        enabled,
        projection,
        aspect_ratio,
    })
}
