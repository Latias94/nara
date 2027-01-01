use std::{collections::BTreeSet, ops::Range};

use nara_animation::{BoneSocket, BoneSocketTarget};
use nara_asset::{
    NpakEntryKind,
    model::{
        ModelAsset, ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
    },
};
use nara_core::{AssetId, Color, EntityUuid};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{Lightmap3dSource, NotShadowCaster, NotShadowReceiver};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{
        CameraSource, Collider3dSource, DirectionalLight, Mesh3d, ModelScene3dSource, PointLight,
        SpotLight, StandardMaterial,
    },
    spatial::{MorphWeights3d, Transform},
};

use super::{
    BakeError, generated_id,
    input::{Frames, Products, receiver_uvs, static_triangles},
    invalid, remove,
};

pub(super) struct Expansion {
    root: usize,
    generated: Range<usize>,
}

pub(super) fn expand(
    document: &mut SceneDocument,
    frames: &Frames,
    products: &mut Products<'_>,
    stop: &impl Fn() -> bool,
) -> Result<Vec<Expansion>, BakeError> {
    let mut sockets = BTreeSet::new();
    for row in &document.entities {
        if let Some(socket) = row.typed::<BoneSocket>()?
            && let BoneSocketTarget::Named {
                skeleton_entity, ..
            } = socket.target
        {
            sockets.extend(skeleton_entity.scene);
        }
    }
    let mut expansions = Vec::new();
    for (&id, frame) in frames {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let row = &document.entities[frame.row];
        let Some(source) = row.typed::<ModelScene3dSource>()? else {
            continue;
        };
        let binding = row.typed::<Lightmap3dSource>()?;
        if frame.moving || !frame.visible || frame.layers.is_empty() {
            continue;
        }
        let model = products.product(source.model, NpakEntryKind::Model, |bytes| {
            ModelAsset::from_cooked(bytes).map_err(invalid)
        })?;
        // These instances need their runtime joint/animation/attachment lookup or collider mode.
        if !model.animation_clips().is_empty()
            || source.animation_root.is_some()
            || sockets.contains(&id)
            || model.nodes().iter().any(|node| node.skin.is_some())
            || !matches!(source.collider.as_str(), "none" | "bounds" | "trimesh")
        {
            continue;
        }
        let caster = row.typed::<NotShadowCaster>()?;
        let receiver = row.typed::<NotShadowReceiver>()?;
        let scope = AssetId::try_from_uuid(id.as_uuid()).map_err(invalid)?;
        let id_for = |node, slot: &str| {
            generated_id(scope, &format!("nara.bake-lighting.model:{node}:{slot}"))
        };
        let node_ids = model
            .nodes()
            .iter()
            .map(|node| id_for(node.id, "node"))
            .collect::<Result<Vec<_>, _>>()?;
        let start = document.entities.len();
        for (node, &node_id) in model.nodes().iter().zip(&node_ids) {
            let mut entity = SceneEntity::new(node_id, node.name.clone());
            entity.parent = Some(node.parent.map_or(id, |parent| node_ids[parent as usize]));
            entity.set(
                &Transform::try_from_affine(node.local_transform).ok_or_else(|| {
                    invalid(format!("invalid transform on model node {}", node.id))
                })?,
            )?;
            document.entities.push(entity);
            for (slot, primitive) in node.primitives.iter().enumerate() {
                let mut draw = child(
                    id_for(node.id, &slot.to_string())?,
                    node_id,
                    "Mesh",
                    frame.layers,
                )?;
                draw.set(&Mesh3d::product(primitive.mesh))?;
                if let Some(material) = source.material.or(primitive.material) {
                    draw.set(&StandardMaterial::product(material))?;
                }
                let mesh = products.mesh(primitive.mesh)?;
                if !mesh.morph_targets().is_empty() {
                    let weights = node
                        .morph_weights
                        .as_deref()
                        .unwrap_or_else(|| mesh.default_morph_weights());
                    draw.set(&MorphWeights3d {
                        weights: weights.to_vec(),
                    })?;
                }
                if let Some(caster) = caster {
                    draw.set(&caster)?;
                }
                if let Some(receiver) = receiver {
                    draw.set(&receiver)?;
                }
                if source.collider != "none" {
                    draw.set(&Collider3dSource {
                        shape: if source.collider == "bounds" {
                            "mesh_bounds"
                        } else {
                            "mesh_trimesh"
                        }
                        .into(),
                        mesh: Some(primitive.mesh),
                        ..Default::default()
                    })?;
                }
                if let Some(binding) = binding
                    && static_triangles(&mesh)
                    && receiver_uvs(&mesh, binding).is_some()
                {
                    // The draw UUID encodes the scene root, model node and primitive ordinal.
                    draw.set(&Lightmap3dSource {
                        atlas: None,
                        ..binding
                    })?;
                }
                document.entities.push(draw);
            }
            if let Some(camera) = &node.camera {
                let mut row = child(
                    id_for(node.id, "camera")?,
                    node_id,
                    camera.name.as_deref().unwrap_or("Camera"),
                    frame.layers,
                )?;
                attach_camera(&mut row, camera, source.enable_cameras)?;
                document.entities.push(row);
            }
            if let Some(light) = &node.light {
                let mut row = child(
                    id_for(node.id, "light")?,
                    node_id,
                    light.name.as_deref().unwrap_or("Light"),
                    frame.layers,
                )?;
                attach_light(&mut row, light, source.enable_shadows)?;
                document.entities.push(row);
            }
        }
        expansions.push(Expansion {
            root: frame.row,
            generated: start..document.entities.len(),
        });
    }
    Ok(expansions)
}

pub(super) fn finish(
    document: &mut SceneDocument,
    expansions: Vec<Expansion>,
    bound: &BTreeSet<usize>,
    retained_lights: &BTreeSet<usize>,
) {
    let mut unused = BTreeSet::new();
    for expansion in expansions {
        if bound.range(expansion.generated.clone()).next().is_some()
            || retained_lights
                .range(expansion.generated.clone())
                .next()
                .is_some()
        {
            let root = &mut document.entities[expansion.root];
            remove::<ModelScene3dSource>(root);
            if !bound.contains(&expansion.root) {
                remove::<Lightmap3dSource>(root);
            }
            for row in expansion.generated.filter(|row| !bound.contains(row)) {
                remove::<Lightmap3dSource>(&mut document.entities[row]);
            }
        } else {
            unused.extend(expansion.generated);
        }
    }
    let mut row = 0;
    document.entities.retain(|_| {
        let keep = !unused.contains(&row);
        row += 1;
        keep
    });
}

fn child(
    id: EntityUuid,
    parent: EntityUuid,
    name: &str,
    layers: RenderLayers,
) -> Result<SceneEntity, BakeError> {
    let mut row = SceneEntity::new(id, name);
    row.parent = Some(parent);
    if layers != RenderLayers::DEFAULT {
        row.set(&layers)?;
    }
    Ok(row)
}

fn attachment_pose(row: &mut SceneEntity, axes: ModelLocalAxes) -> Result<(), BakeError> {
    let (scale, rotation, translation) = axes
        .try_decompose_trs()
        .ok_or_else(|| invalid(format!("invalid model attachment axes on {}", row.id)))?;
    row.set(&Transform {
        scale,
        rotation,
        translation,
    })?;
    Ok(())
}

fn attach_camera(
    row: &mut SceneEntity,
    camera: &ModelCamera,
    enabled: bool,
) -> Result<(), BakeError> {
    let source = match camera.projection {
        ModelCameraProjection::Perspective {
            vertical_fov,
            aspect_ratio,
            near,
            far,
        } => CameraSource {
            enabled,
            aspect_ratio,
            fov_y: vertical_fov,
            near,
            far,
            ..CameraSource::pbr_3d()
        },
        ModelCameraProjection::Orthographic {
            half_width,
            half_height,
            near,
            far,
        } => CameraSource {
            enabled,
            aspect_ratio: Some(half_width / half_height),
            zoom: 1.,
            orthographic_height: Some(half_height * 2.0),
            near,
            far: Some(far),
            ..CameraSource::pbr_3d()
        },
    };
    attachment_pose(row, camera.local_axes)?;
    row.set(&source)?;
    Ok(())
}

// glTF omits the cutoff for unbounded point and spot lights. Light::extent
// keeps this finite scene representation out of the local light BVH.
const UNBOUNDED_RANGE: f32 = f32::MAX;

fn attach_light(row: &mut SceneEntity, light: &ModelLight, shadows: bool) -> Result<(), BakeError> {
    attachment_pose(row, light.local_axes)?;
    let [r, g, b] = light.color.to_array();
    let (color, intensity) = (Color::rgb(r, g, b), light.intensity);
    match light.kind {
        ModelLightKind::Directional => row.set(&DirectionalLight {
            color,
            intensity,
            shadows_enabled: shadows,
        })?,
        ModelLightKind::Point { range } => row.set(&PointLight {
            color,
            intensity,
            range: range.unwrap_or(UNBOUNDED_RANGE),
            shadows_enabled: shadows && range.is_some(),
        })?,
        ModelLightKind::Spot {
            range,
            inner_angle,
            outer_angle,
        } => row.set(&SpotLight {
            color,
            intensity,
            range: range.unwrap_or(UNBOUNDED_RANGE),
            inner_angle,
            outer_angle,
            shadows_enabled: shadows && range.is_some(),
        })?,
    }
    Ok(())
}

#[test]
fn embedded_cameras_keep_axes_frustum_and_enable_gate() {
    use nara_core::Vec3;
    let axes = ModelLocalAxes {
        right: Vec3::Z,
        up: Vec3::Y,
        forward: Vec3::X,
    };
    for (projection, enabled, height, aspect) in [
        (
            ModelCameraProjection::Perspective {
                vertical_fov: 0.8,
                aspect_ratio: Some(1.2),
                near: 0.3,
                far: Some(200.),
            },
            false,
            None,
            1.2,
        ),
        (
            ModelCameraProjection::Orthographic {
                half_width: 6.,
                half_height: 3.,
                near: 0.3,
                far: 200.,
            },
            true,
            Some(6.),
            2.,
        ),
    ] {
        let mut row = SceneEntity::new(
            "0513a100-1111-7000-8000-000000000006".parse().unwrap(),
            "Camera",
        );
        attach_camera(
            &mut row,
            &ModelCamera {
                name: None,
                local_axes: axes,
                projection,
            },
            enabled,
        )
        .unwrap();
        let camera = row.typed::<CameraSource>().unwrap().unwrap();
        assert_eq!(camera.pipeline, nara_scene::components::CameraKind::Pbr3d);
        assert_eq!(
            (
                camera.enabled,
                camera.orthographic_height,
                camera.aspect_ratio,
                camera.zoom
            ),
            (enabled, height, Some(aspect), 1.)
        );
        assert_eq!((camera.near, camera.far), (0.3, Some(200.)));
        if height.is_none() {
            assert_eq!(camera.fov_y, 0.8);
        }
        assert_eq!(
            row.typed::<Transform>().unwrap().unwrap().rotation,
            axes.try_decompose_trs().unwrap().1
        );
    }
}

#[test]
fn unbounded_model_lights_keep_the_max_range_sentinel() {
    use nara_core::{LinearRgb, Vec3};
    for kind in [
        ModelLightKind::Point { range: None },
        ModelLightKind::Spot {
            range: None,
            inner_angle: 0.2,
            outer_angle: 0.4,
        },
    ] {
        let mut row = SceneEntity::new(
            "0513a100-1111-7000-8000-000000000006".parse().unwrap(),
            "Light",
        );
        let source = ModelLight {
            name: None,
            local_axes: ModelLocalAxes {
                right: Vec3::X,
                up: Vec3::Y,
                forward: Vec3::NEG_Z,
            },
            color: LinearRgb::splat(1.),
            intensity: 1.,
            kind,
        };
        attach_light(&mut row, &source, true).unwrap();
        let (range, shadows) = if let Some(light) = row.typed::<PointLight>().unwrap() {
            (light.range, light.shadows_enabled)
        } else {
            let light = row.typed::<SpotLight>().unwrap().unwrap();
            (light.range, light.shadows_enabled)
        };
        assert_eq!(range, f32::MAX);
        assert!(!shadows);
    }
}
