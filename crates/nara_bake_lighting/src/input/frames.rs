use crate::{BakeError, invalid};
use nara_animation::BoneSocket;
use nara_cook::schema::RigidBody2d;
use nara_core::{Affine3A, EntityUuid};
use nara_render_data::RenderLayers;
use nara_scene::{
    authoring::SceneDocument,
    components::{AnimationSource, RigidBody3d},
    spatial::{MorphWeights3d, Transform, Visibility},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub(crate) struct Frame {
    pub(crate) row: usize,
    pub(crate) world: Affine3A,
    pub(crate) moving: bool,
    pub(crate) visible: bool,
    pub(crate) layers: RenderLayers,
}

pub(crate) type Frames = BTreeMap<EntityUuid, Frame>;

pub(crate) fn frames(document: &SceneDocument) -> Result<Frames, BakeError> {
    let rows: BTreeMap<_, _> = document
        .entities
        .iter()
        .enumerate()
        .map(|(index, row)| (row.id, index))
        .collect();
    if rows.len() != document.entities.len() {
        return Err(invalid("duplicate entity UUID in lighting bake"));
    }
    let mut resolved = Frames::new();
    for &id in rows.keys() {
        let (mut next, mut frame, mut moving, mut visible) =
            (Some(id), Affine3A::IDENTITY, false, true);
        let (mut path, mut visited) = (Vec::new(), BTreeSet::new());
        while let Some(id) = next {
            if let Some(known) = resolved.get(&id) {
                frame = known.world;
                moving = known.moving;
                visible = known.visible;
                break;
            }
            if !visited.insert(id) {
                return Err(invalid(format!("scene hierarchy cycle at {id}")));
            }
            let index = *rows
                .get(&id)
                .ok_or_else(|| invalid(format!("unknown parent {id}")))?;
            path.push(index);
            next = document.entities[index].parent;
        }
        for index in path.into_iter().rev() {
            let row = &document.entities[index];
            frame *= row
                .typed::<Transform>()?
                .map_or(Affine3A::IDENTITY, |transform| transform.affine());
            if !frame.is_finite() {
                return Err(invalid(format!("invalid world transform on {}", row.id)));
            }
            moving |= row
                .typed::<RigidBody3d>()?
                .is_some_and(|body| body != RigidBody3d::Static)
                || row
                    .typed::<RigidBody2d>()?
                    .is_some_and(|body| body != RigidBody2d::Static)
                || row.typed::<AnimationSource>()?.is_some()
                || row.typed::<BoneSocket>()?.is_some()
                || row.typed::<MorphWeights3d>()?.is_some();
            visible = match row.typed::<Visibility>()?.unwrap_or_default() {
                Visibility::Inherited => visible,
                Visibility::Visible => true,
                Visibility::Hidden => false,
            };
            resolved.insert(
                row.id,
                Frame {
                    row: index,
                    world: frame,
                    moving,
                    visible,
                    layers: row.typed()?.unwrap_or_default(),
                },
            );
        }
    }
    Ok(resolved)
}
