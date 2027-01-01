use std::{collections::BTreeMap, sync::Arc};

use nara_asset::{
    AssetProductRef,
    convex_hull::ConvexHullSetAsset,
    model::{MeshAsset, MeshTopology, ModelAsset},
};
use nara_core::{Affine3A, AssetId, EntityUuid, Mat3, Quat};
use nara_physics3d::{Collider3d, CompoundCollider3d, PhysicsPose3d};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{
        Collider3dSource, MeshCollider3d, MeshColliderMode, ModelScene3dSource, RigidBody3d,
        Sensor3d,
    },
    spatial::Transform,
};

use super::{NavBake3dGeometry, NavBakeError};

/// Failure details when a scene obstacle asset product cannot be resolved for navigation baking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavSceneAssetError {
    pub source_path: Option<String>,
    pub reason: String,
}

impl NavSceneAssetError {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            source_path: None,
            reason: reason.into(),
        }
    }

    #[must_use]
    pub fn with_path(source_path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            source_path: Some(source_path.into()),
            reason: reason.into(),
        }
    }
}

/// GPU-free resolver for cooked model, mesh, and convex hull products referenced by authored scenes.
pub trait NavSceneGeometryResolver {
    fn resolve_model(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ModelAsset>, NavSceneAssetError>;

    fn resolve_mesh(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<MeshAsset>, NavSceneAssetError>;

    fn resolve_convex_hull_set(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ConvexHullSetAsset>, NavSceneAssetError>;
}

#[derive(Clone, Copy)]
struct WorldFrame {
    affine: Affine3A,
    orientation: Quat,
}

impl WorldFrame {
    const IDENTITY: Self = Self {
        affine: Affine3A::IDENTITY,
        orientation: Quat::IDENTITY,
    };

    fn compose(self, local: Transform) -> Option<Self> {
        if !local.rotation.is_finite() {
            return None;
        }
        let affine = self.affine * local.affine();
        affine.is_finite().then(|| Self {
            affine,
            orientation: self.orientation * local.orientation(),
        })
    }

    fn pose(self) -> PhysicsPose3d {
        PhysicsPose3d::new(self.affine.translation.into(), self.orientation)
    }

    fn residual(self) -> Mat3 {
        Mat3::from_quat(self.orientation.normalize().conjugate()) * Mat3::from(self.affine.matrix3)
    }
}

impl NavBake3dGeometry {
    /// Appends the solid static colliders of a flattened scene in entity UUID order.
    ///
    /// As in fixed physics, the world affine positions inline colliders and the authored
    /// orientations rotate them while mesh/model colliders preserve non-uniform and reflected
    /// scale. Asset-backed obstacles require [`Self::extend_scene_document_with`]. On failure
    /// the previous geometry is retained. Use [`super::bake_recipe_with_scene_overrides`] for
    /// source prefabs.
    pub fn extend_scene_document(&mut self, scene: &SceneDocument) -> Result<(), NavBakeError> {
        self.extend_scene_document_inner(scene, None)
    }

    /// Appends the solid static colliders and static `ModelScene3dSource` obstacles of a flattened
    /// scene in entity UUID order, resolving referenced model/mesh/convex-hull products through
    /// `resolver`. On failure the previous geometry is retained.
    pub fn extend_scene_document_with(
        &mut self,
        scene: &SceneDocument,
        resolver: &mut dyn NavSceneGeometryResolver,
    ) -> Result<(), NavBakeError> {
        self.extend_scene_document_inner(scene, Some(resolver))
    }

    pub(super) fn extend_scene_document_inner<'r>(
        &mut self,
        scene: &SceneDocument,
        mut resolver: Option<&mut (dyn NavSceneGeometryResolver + 'r)>,
    ) -> Result<(), NavBakeError> {
        scene
            .validate()
            .map_err(|error| NavBakeError::Scene(Box::new(error)))?;
        reject_retired_transforms(scene)?;
        let rows: BTreeMap<_, _> = scene.entities.iter().map(|row| (row.id, row)).collect();
        let transforms = world_transforms(&rows)?;
        let hints: BTreeMap<AssetId, &str> = scene
            .assets
            .values()
            .map(|asset| (asset.id, asset.hint.as_str()))
            .collect();
        let vertex_count = self.vertices.len();
        let triangle_count = self.indices.len();
        let collider_source = ComponentTypeId::new(Collider3dSource::COMPONENT_ID);
        let model_source = ComponentTypeId::new(ModelScene3dSource::COMPONENT_ID);
        for row in rows.into_values().filter(|row| {
            row.components.contains_key(&collider_source)
                || row.components.contains_key(&model_source)
        }) {
            let frame = transforms[&row.id];
            if let Err(error) =
                self.extend_scene_entity(row, frame, &hints, resolver.as_deref_mut())
            {
                self.vertices.truncate(vertex_count);
                self.indices.truncate(triangle_count);
                return Err(error);
            }
        }
        Ok(())
    }

    fn extend_scene_entity<'r>(
        &mut self,
        row: &SceneEntity,
        frame: WorldFrame,
        hints: &BTreeMap<AssetId, &str>,
        mut resolver: Option<&mut (dyn NavSceneGeometryResolver + 'r)>,
    ) -> Result<(), NavBakeError> {
        if typed::<Sensor3d>(row)?.is_some() {
            return Ok(());
        }
        if typed::<RigidBody3d>(row)?.unwrap_or_default() != RigidBody3d::Static {
            return Ok(());
        }
        let collider = typed::<Collider3dSource>(row)?;
        let model = typed::<ModelScene3dSource>(row)?;
        let has_explicit_collider = collider.is_some();
        if let Some(source) = collider {
            self.extend_scene_collider(row.id, &source, frame, hints, resolver.as_deref_mut())?;
        }
        if let Some(source) = model {
            self.extend_scene_model(
                row.id,
                &source,
                frame,
                has_explicit_collider,
                hints,
                resolver,
            )?;
        }
        Ok(())
    }

    fn extend_scene_collider<'r>(
        &mut self,
        entity: EntityUuid,
        source: &Collider3dSource,
        frame: WorldFrame,
        hints: &BTreeMap<AssetId, &str>,
        resolver: Option<&mut (dyn NavSceneGeometryResolver + 'r)>,
    ) -> Result<(), NavBakeError> {
        source
            .validate()
            .map_err(|error| NavBakeError::SceneComponent {
                entity,
                source: Box::new(error.into()),
            })?;
        if let Some(reference) = source.convex_hull_product() {
            let resolver = require_resolver(
                resolver,
                entity,
                Collider3dSource::COMPONENT_ID,
                reference,
                hints,
            )?;
            let set = resolver
                .resolve_convex_hull_set(reference)
                .map_err(|error| {
                    unresolved_obstacle(
                        entity,
                        Collider3dSource::COMPONENT_ID,
                        reference,
                        hints,
                        error,
                    )
                })?;
            let compound = CompoundCollider3d::from_hull_sets([(
                set.as_ref(),
                Affine3A::from_mat3(frame.residual()),
            )])?;
            return self.extend_compound_collider(&compound, frame.pose());
        }
        if let Some((mode, reference)) = source.mesh_mode().zip(source.mesh) {
            let resolver = require_resolver(
                resolver,
                entity,
                Collider3dSource::COMPONENT_ID,
                reference,
                hints,
            )?;
            let mesh = resolver.resolve_mesh(reference).map_err(|error| {
                unresolved_obstacle(
                    entity,
                    Collider3dSource::COMPONENT_ID,
                    reference,
                    hints,
                    error,
                )
            })?;
            let (collider, pose) = Collider3d::from_mesh_collider(
                &MeshCollider3d { mesh, mode },
                frame.affine,
                frame.orientation,
            )?;
            return self.extend_collider(&collider, pose);
        }
        let collider =
            Collider3d::from_source(source).ok_or(NavBakeError::UnsupportedSceneCollider {
                entity,
                shape: source.shape.clone(),
            })?;
        self.extend_collider(&collider, frame.pose())
    }

    fn extend_scene_model<'r>(
        &mut self,
        entity: EntityUuid,
        source: &ModelScene3dSource,
        frame: WorldFrame,
        has_explicit_collider: bool,
        hints: &BTreeMap<AssetId, &str>,
        resolver: Option<&mut (dyn NavSceneGeometryResolver + 'r)>,
    ) -> Result<(), NavBakeError> {
        let mode = source
            .collider_mode()
            .map_err(|error| NavBakeError::SceneComponent {
                entity,
                source: Box::new(error.into()),
            })?;
        if source.uses_convex_hull_set() {
            if has_explicit_collider {
                return Ok(());
            }
            let resolver = require_resolver(
                resolver,
                entity,
                ModelScene3dSource::COMPONENT_ID,
                source.model,
                hints,
            )?;
            let model = resolver.resolve_model(source.model).map_err(|error| {
                unresolved_obstacle(
                    entity,
                    ModelScene3dSource::COMPONENT_ID,
                    source.model,
                    hints,
                    error,
                )
            })?;
            return self.extend_model_compound(entity, &model, frame, hints, resolver);
        }
        let Some(mode) = mode else {
            return Ok(());
        };
        let resolver = require_resolver(
            resolver,
            entity,
            ModelScene3dSource::COMPONENT_ID,
            source.model,
            hints,
        )?;
        let model = resolver.resolve_model(source.model).map_err(|error| {
            unresolved_obstacle(
                entity,
                ModelScene3dSource::COMPONENT_ID,
                source.model,
                hints,
                error,
            )
        })?;
        self.extend_model_meshes(entity, &model, mode, frame, hints, resolver)
    }

    fn extend_model_meshes(
        &mut self,
        entity: EntityUuid,
        model: &ModelAsset,
        mode: MeshColliderMode,
        frame: WorldFrame,
        hints: &BTreeMap<AssetId, &str>,
        resolver: &mut dyn NavSceneGeometryResolver,
    ) -> Result<(), NavBakeError> {
        let frames = model_frames(entity, model, frame)?;
        for (node, node_frame) in model.nodes().iter().zip(frames) {
            for primitive in &node.primitives {
                let mesh = resolver.resolve_mesh(primitive.mesh).map_err(|error| {
                    unresolved_obstacle(
                        entity,
                        ModelScene3dSource::COMPONENT_ID,
                        primitive.mesh,
                        hints,
                        error,
                    )
                })?;
                let (collider, pose) = Collider3d::from_mesh_collider(
                    &MeshCollider3d { mesh, mode },
                    node_frame.affine,
                    node_frame.orientation,
                )?;
                self.extend_collider(&collider, pose)?;
            }
        }
        Ok(())
    }

    fn extend_model_compound(
        &mut self,
        entity: EntityUuid,
        model: &ModelAsset,
        frame: WorldFrame,
        hints: &BTreeMap<AssetId, &str>,
        resolver: &mut dyn NavSceneGeometryResolver,
    ) -> Result<(), NavBakeError> {
        let frames = model_frames(
            entity,
            model,
            WorldFrame {
                affine: Affine3A::from_mat3(frame.residual()),
                orientation: Quat::IDENTITY,
            },
        )?;
        let mut parts = Vec::new();
        for (node, node_frame) in model.nodes().iter().zip(frames) {
            let Some(reference) = node.convex_hull_product() else {
                continue;
            };
            match resolver.resolve_convex_hull_set(reference) {
                Ok(set) => parts.push((set, node_frame.affine)),
                Err(_)
                    if node.primitives.iter().all(|primitive| {
                        resolver
                            .resolve_mesh(primitive.mesh)
                            .is_ok_and(|mesh| mesh.topology() != MeshTopology::TriangleList)
                    }) => {}
                Err(error) => {
                    return Err(unresolved_obstacle(
                        entity,
                        ModelScene3dSource::COMPONENT_ID,
                        reference,
                        hints,
                        error,
                    ));
                }
            }
        }
        if parts.is_empty() {
            return Ok(());
        }
        let compound = CompoundCollider3d::from_hull_sets(
            parts.iter().map(|(set, affine)| (set.as_ref(), *affine)),
        )?;
        self.extend_compound_collider(&compound, frame.pose())
    }
}

fn require_resolver<'a, 'r>(
    resolver: Option<&'a mut (dyn NavSceneGeometryResolver + 'r)>,
    entity: EntityUuid,
    component: &'static str,
    product: AssetProductRef,
    hints: &BTreeMap<AssetId, &str>,
) -> Result<&'a mut (dyn NavSceneGeometryResolver + 'r), NavBakeError> {
    resolver.ok_or_else(|| {
        unresolved_obstacle(
            entity,
            component,
            product,
            hints,
            NavSceneAssetError::new(
                "no geometry resolver was supplied to load asset-backed scene obstacles",
            ),
        )
    })
}

fn unresolved_obstacle(
    entity: EntityUuid,
    component: &'static str,
    product: AssetProductRef,
    hints: &BTreeMap<AssetId, &str>,
    error: NavSceneAssetError,
) -> NavBakeError {
    let source_path = error.source_path.or_else(|| {
        hints
            .get(&product.source_id())
            .map(|path| (*path).to_owned())
    });
    NavBakeError::UnresolvedSceneObstacle {
        entity,
        component,
        product,
        source_path,
        reason: error.reason,
    }
}

fn model_frames(
    entity: EntityUuid,
    model: &ModelAsset,
    root: WorldFrame,
) -> Result<Vec<WorldFrame>, NavBakeError> {
    let nodes = model.nodes();
    let mut frames = vec![None; nodes.len()];
    let mut chain = Vec::new();
    for index in 0..nodes.len() {
        let mut next = Some(index);
        let mut parent = root;
        while let Some(index) = next {
            if let Some(known) = frames[index] {
                parent = known;
                break;
            }
            chain.push(index);
            next = nodes[index].parent.map(|index| index as usize);
        }
        for index in chain.drain(..).rev() {
            let local = Transform::try_from_affine(nodes[index].local_transform)
                .ok_or(NavBakeError::InvalidSceneTransform(entity))?;
            parent = parent
                .compose(local)
                .ok_or(NavBakeError::InvalidSceneTransform(entity))?;
            frames[index] = Some(parent);
        }
    }
    frames
        .into_iter()
        .map(|frame| frame.ok_or(NavBakeError::InvalidSceneTransform(entity)))
        .collect()
}

pub(super) fn reject_retired_transforms(document: &SceneDocument) -> Result<(), NavBakeError> {
    let retired = ["nara.Transform2d", "nara.Transform3d"].map(ComponentTypeId::new);
    let added_children = document
        .variant
        .iter()
        .flat_map(|variant| &variant.added_children);
    for row in document.entities.iter().chain(added_children) {
        for component in &retired {
            if row.components.contains_key(component)
                || row.prefab.as_ref().is_some_and(|instance| {
                    instance.added_components.contains_key(component)
                        || instance.removed_components.contains(component)
                })
            {
                return Err(NavBakeError::RetiredSceneTransform {
                    document: document.id,
                    entity: row.id,
                    component: component.clone(),
                });
            }
        }
    }
    Ok(())
}

fn world_transforms(
    rows: &BTreeMap<EntityUuid, &SceneEntity>,
) -> Result<BTreeMap<EntityUuid, WorldFrame>, NavBakeError> {
    let mut transforms = BTreeMap::new();
    let mut chain = Vec::new();
    for &id in rows.keys() {
        let mut current = Some(id);
        let mut frame = WorldFrame::IDENTITY;
        while let Some(id) = current {
            if let Some(&cached) = transforms.get(&id) {
                frame = cached;
                break;
            }
            let row = rows[&id];
            chain.push(row);
            current = row.parent;
        }
        for row in chain.drain(..).rev() {
            if row.prefab.is_some() {
                return Err(NavBakeError::UnexpandedPrefab(row.id));
            }
            if let Some(local) = typed::<Transform>(row)? {
                frame = frame
                    .compose(local)
                    .ok_or(NavBakeError::InvalidSceneTransform(row.id))?;
            }
            transforms.insert(row.id, frame);
        }
    }
    Ok(transforms)
}

fn typed<T: Schema>(row: &SceneEntity) -> Result<Option<T>, NavBakeError> {
    row.typed().map_err(|error| NavBakeError::SceneComponent {
        entity: row.id,
        source: Box::new(error),
    })
}
