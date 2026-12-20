//! Modular rooms use named sockets so replacement is independent of socket order.
use nara_asset::AssetProductRef;
use nara_core::{EntityUuid, Quat, Vec3};
use nara_scene::spatial::Transform3d;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
pub struct SnapSocket3d {
    pub position: Vec3,
    /// Local +Z points out of the room and +Y is the doorway up axis.
    pub orientation: Quat,
    pub kind: String,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModularKitPiece {
    pub mesh: AssetProductRef,
    pub collider_proxy: AssetProductRef,
    pub nav_proxy: Option<AssetProductRef>,
    pub sockets: BTreeMap<String, SnapSocket3d>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModularKitAsset {
    pub pieces: BTreeMap<String, ModularKitPiece>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct KitAttachment {
    pub parent: EntityUuid,
    pub parent_socket: String,
    pub local_socket: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedKitInstance {
    pub id: EntityUuid,
    pub piece_id: String,
    pub transform: Transform3d,
    pub attachment: Option<KitAttachment>,
    /// Opaque authored values keyed by prefab/component field path.
    pub overrides: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModularKitLayout {
    kit: ModularKitAsset,
    instances: BTreeMap<EntityUuid, PlacedKitInstance>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum KitError {
    #[error("unknown piece or socket {0}")]
    Unknown(String),
    #[error("missing instance {0}")]
    Missing(EntityUuid),
    #[error("duplicate instance {0}")]
    Duplicate(EntityUuid),
    #[error("socket already in use on {0}")]
    Occupied(EntityUuid),
    #[error("incompatible or misaligned sockets")]
    Mismatch,
    #[error("invalid socket, agent dimensions or non-uniform transform")]
    InvalidGeometry,
    #[error("insufficient clearance at {id}/{socket}")]
    Clearance { id: EntityUuid, socket: String },
}

fn validate_transform(t: Transform3d) -> Result<(), KitError> {
    if !t.translation.is_finite()
        || !t.rotation.is_normalized()
        || !t.scale.is_finite()
        || t.scale.x <= 0.0
        || t.scale != Vec3::splat(t.scale.x)
    {
        return Err(KitError::InvalidGeometry);
    }
    Ok(())
}

/// Flip around the socket up axis to retain roll. Inherit the parent's uniform scale.
pub fn snap_transform_for_sockets(
    parent: Transform3d,
    fixed: &SnapSocket3d,
    moving: &SnapSocket3d,
) -> Result<Transform3d, KitError> {
    validate_transform(parent)?;
    for socket in [fixed, moving] {
        if socket.kind.is_empty()
            || !socket.position.is_finite()
            || !socket.orientation.is_normalized()
            || ![socket.width, socket.height]
                .into_iter()
                .all(|d| d.is_finite() && d > 0.0)
        {
            return Err(KitError::InvalidGeometry);
        }
    }
    if fixed.kind != moving.kind {
        return Err(KitError::Mismatch);
    }
    let flip = Quat::from_xyzw(0.0, 1.0, 0.0, 0.0);
    let rotation =
        (parent.rotation * fixed.orientation * flip * moving.orientation.conjugate()).normalize();
    let transform = Transform3d {
        translation: parent.translation + parent.rotation * (fixed.position * parent.scale)
            - rotation * (moving.position * parent.scale),
        rotation,
        scale: parent.scale,
    };
    validate_transform(transform)?;
    Ok(transform)
}

impl ModularKitLayout {
    pub fn new(kit: ModularKitAsset) -> Self {
        Self {
            kit,
            instances: BTreeMap::new(),
        }
    }

    pub fn instances(&self) -> &BTreeMap<EntityUuid, PlacedKitInstance> {
        &self.instances
    }

    fn piece(&self, id: &str) -> Result<&ModularKitPiece, KitError> {
        self.kit
            .pieces
            .get(id)
            .ok_or_else(|| KitError::Unknown(id.into()))
    }

    fn socket(&self, piece: &str, name: &str) -> Result<&SnapSocket3d, KitError> {
        self.piece(piece)?
            .sockets
            .get(name)
            .ok_or_else(|| KitError::Unknown(name.into()))
    }

    fn parent_of(&self, link: &KitAttachment) -> Result<&PlacedKitInstance, KitError> {
        self.instances
            .get(&link.parent)
            .ok_or(KitError::Missing(link.parent))
    }

    pub fn snapped_transform(
        &self,
        piece: &str,
        link: &KitAttachment,
    ) -> Result<Transform3d, KitError> {
        let parent = self.parent_of(link)?;
        snap_transform_for_sockets(
            parent.transform,
            self.socket(&parent.piece_id, &link.parent_socket)?,
            self.socket(piece, &link.local_socket)?,
        )
    }

    fn children(
        &self,
        id: EntityUuid,
    ) -> impl Iterator<Item = (&PlacedKitInstance, &KitAttachment)> {
        self.instances.values().filter_map(move |child| {
            let link = child.attachment.as_ref()?;
            (link.parent == id).then_some((child, link))
        })
    }

    fn check_alignment(actual: Transform3d, expected: Transform3d) -> Result<(), KitError> {
        if actual.scale != expected.scale
            || !actual.translation.abs_diff_eq(expected.translation, 1e-4)
            || actual.rotation.dot(expected.rotation).abs() < 1.0 - 1e-6
        {
            return Err(KitError::Mismatch);
        }
        Ok(())
    }

    pub fn place(&mut self, instance: PlacedKitInstance) -> Result<EntityUuid, KitError> {
        let id = instance.id;
        if self.instances.contains_key(&id) {
            return Err(KitError::Duplicate(id));
        }
        self.piece(&instance.piece_id)?;
        validate_transform(instance.transform)?;
        if let Some(link) = &instance.attachment {
            let parent = self.parent_of(link)?;
            if parent
                .attachment
                .as_ref()
                .is_some_and(|a| a.local_socket == link.parent_socket)
                || self
                    .children(link.parent)
                    .any(|(_, a)| a.parent_socket == link.parent_socket)
            {
                return Err(KitError::Occupied(link.parent));
            }
            Self::check_alignment(
                instance.transform,
                self.snapped_transform(&instance.piece_id, link)?,
            )?;
        }
        self.instances.insert(id, instance);
        Ok(id)
    }

    pub fn remove(&mut self, id: EntityUuid) -> Result<PlacedKitInstance, KitError> {
        if self.children(id).next().is_some() {
            return Err(KitError::Occupied(id));
        }
        self.instances.remove(&id).ok_or(KitError::Missing(id))
    }

    /// Validate every incident edge before replacing just the piece key. Returns its inverse.
    pub fn swap_piece(&mut self, id: EntityUuid, replacement: &str) -> Result<String, KitError> {
        self.piece(replacement)?;
        let current = self.instances.get(&id).ok_or(KitError::Missing(id))?;
        if let Some(link) = &current.attachment {
            Self::check_alignment(
                current.transform,
                self.snapped_transform(replacement, link)?,
            )?;
        }
        for (child, link) in self.children(id) {
            let expected = snap_transform_for_sockets(
                current.transform,
                self.socket(replacement, &link.parent_socket)?,
                self.socket(&child.piece_id, &link.local_socket)?,
            )?;
            Self::check_alignment(child.transform, expected)?;
        }
        let instance = self.instances.get_mut(&id).ok_or(KitError::Missing(id))?;
        Ok(std::mem::replace(
            &mut instance.piece_id,
            replacement.into(),
        ))
    }

    /// Only connected openings constrain paths. Check both faces of each opening.
    pub fn validate_kit_clearances(
        &self,
        agent_radius: f32,
        agent_height: f32,
    ) -> Result<(), KitError> {
        if !agent_radius.is_finite()
            || agent_radius < 0.0
            || !agent_height.is_finite()
            || agent_height <= 0.0
        {
            return Err(KitError::InvalidGeometry);
        }
        for child in self.instances.values() {
            let Some(link) = &child.attachment else {
                continue;
            };
            for (instance, name) in [
                (self.parent_of(link)?, &link.parent_socket),
                (child, &link.local_socket),
            ] {
                let socket = self.socket(&instance.piece_id, name)?;
                let scale = instance.transform.scale.x;
                if socket.width * scale < 2.0 * agent_radius || socket.height * scale < agent_height
                {
                    return Err(KitError::Clearance {
                        id: instance.id,
                        socket: name.clone(),
                    });
                }
            }
        }
        Ok(())
    }
}
