use std::{collections::BTreeSet, ops::Range};

use nara_asset::{
    NpakEntryKind,
    model::{
        ModelAsset, ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
    },
};
use nara_core::{AssetId, Color, EntityUuid};
use nara_render_data::{
    BoneSocket, BoneSocketTarget, Lightmap3dSource, NotShadowCaster, NotShadowReceiver,
    RenderLayers,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{
        Camera3dSource, Collider3dSource, DirectionalLight, Mesh3dSource, ModelScene3dSource,
        PointLight, Projection3dSource, SpotLight, StandardMaterialSource,
    },
    spatial::{MorphWeights3d, Transform3d},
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
                &Transform3d::try_from_affine(node.local_transform).ok_or_else(|| {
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
                draw.set(&Mesh3dSource {
                    mesh: primitive.mesh,
                })?;
                if let Some(material) = source.material.or(primitive.material) {
                    draw.set(&StandardMaterialSource { material })?;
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
    stripped_lights: &BTreeSet<usize>,
) {
    let mut unused = BTreeSet::new();
    for expansion in expansions {
        if bound.range(expansion.generated.clone()).next().is_some()
            || stripped_lights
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
    row.set(&Transform3d {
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
    let (aspect_ratio, projection) = match camera.projection {
        ModelCameraProjection::Perspective {
            vertical_fov,
            aspect_ratio,
            near,
            far,
        } => (
            aspect_ratio,
            Projection3dSource {
                fov_y: vertical_fov,
                near,
                far,
                ..Default::default()
            },
        ),
        ModelCameraProjection::Orthographic {
            half_width,
            half_height,
            near,
            far,
        } => (
            Some(half_width / half_height),
            Projection3dSource {
                orthographic_height: Some(half_height * 2.0),
                near,
                far: Some(far),
                ..Default::default()
            },
        ),
    };
    attachment_pose(row, camera.local_axes)?;
    row.set(&Camera3dSource {
        enabled,
        aspect_ratio,
        ..Default::default()
    })?;
    row.set(&projection)?;
    Ok(())
}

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
            range: range.unwrap_or(f32::MAX),
            shadows_enabled: shadows && range.is_some(),
        })?,
        ModelLightKind::Spot {
            range,
            inner_angle,
            outer_angle,
        } => row.set(&SpotLight {
            color,
            intensity,
            range: range.unwrap_or(f32::MAX),
            inner_angle,
            outer_angle,
            shadows_enabled: shadows && range.is_some(),
        })?,
    }
    Ok(())
}
