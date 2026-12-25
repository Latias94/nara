use std::{collections::BTreeMap, ops::Range};

use nara_core::{Affine2, Affine3A, EntityUuid, Quat, Vec2, Vec3};
use nara_dev_protocol::spatial_eval::{
    RouteBodyContact, RouteHit, RoutePhysicsProbe, SIGHTLINE_TARGET_EPSILON,
};
use nara_physics::RigidBodyMode;
use nara_physics2d::stateless::{StaticQueryFilter, StaticRayHit, StaticShapeContacts};
use nara_physics3d::{
    Collider3d, PhysicsPose3d,
    stateless::{StaticCollisionScene, rapier::prelude::Collider, shape_collider},
};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneEntity, SpatialUnresolvedPrefab},
    spatial::{GlobalTransform, Transform},
};
use std::cell::RefCell;

use super::{
    Diagnostic, DiagnosticSeverity, InspectError, SpatialScene,
    query::{SpatialContact, SpatialQueryResult, SpatialRayHit, SpatialUnknownReason},
};

mod mesh;
mod planar;
mod solid;

pub(super) use mesh::MeshSources;
pub(super) use planar::{gather_2d, has_2d_geometry};
pub(super) use solid::{gather_3d, has_3d_geometry, model_frames};

pub(super) const SUPPORT_GAP: f32 = 0.05;
pub(super) const PENETRATION_EPSILON: f32 = 0.001;

#[derive(Clone, Copy)]
struct Motion {
    mode: RigidBodyMode,
    gravity: f32,
}

impl Motion {
    const STATIC: Self = Self {
        mode: RigidBodyMode::Static,
        gravity: 0.0,
    };

    fn from_scene<T: Schema>(
        row: &SceneEntity,
        mode: RigidBodyMode,
        gravity: impl FnOnce() -> Result<f32, GeometryProblem>,
    ) -> Result<Self, GeometryProblem> {
        if mode.requires_root() && row.parent.is_some() {
            return Err(GeometryProblem::invalid::<T>(format!(
                "A {mode:?} body must be a scene root."
            )));
        }
        let gravity = if mode == RigidBodyMode::Dynamic {
            gravity()?
        } else {
            0.0
        };
        Ok(Self { mode, gravity })
    }
}

pub(super) struct Geometry<C> {
    pub(super) statics: BTreeMap<EntityUuid, Vec<C>>,
    pub(super) moving: BTreeMap<EntityUuid, (C, f32)>,
    pub(super) missing_static: bool,
    pub(super) missing_moving: bool,
}

impl<C> Geometry<C> {
    fn new(scene: &SpatialScene, components: &[&str]) -> Self {
        let unresolved = scene.expanded.is_none() || scene.snapshot.unresolved_prefabs.iter().any(|issue| {
            matches!(issue, SpatialUnresolvedPrefab::DeferredOverride { component, .. } if components.contains(&component.as_str()))
        });
        Self {
            statics: BTreeMap::new(),
            moving: BTreeMap::new(),
            missing_static: unresolved,
            missing_moving: unresolved,
        }
    }

    fn record(
        &mut self,
        scene: &SpatialScene,
        diagnostics: &mut Vec<Diagnostic>,
        entity: EntityUuid,
        motion: Motion,
        collider: Result<C, GeometryProblem>,
    ) {
        match (motion.mode, collider) {
            (RigidBodyMode::Static, Ok(collider)) => {
                self.statics.entry(entity).or_default().push(collider)
            }
            (_, Ok(collider)) => {
                self.moving.insert(entity, (collider, motion.gravity));
            }
            (_, Err(problem)) => self.problem(scene, diagnostics, entity, motion, problem),
        }
    }

    fn generated(
        &mut self,
        scene: &SpatialScene,
        diagnostics: &mut Vec<Diagnostic>,
        owner: EntityUuid,
        colliders: Result<Vec<C>, GeometryProblem>,
    ) {
        match colliders {
            Ok(colliders) if !colliders.is_empty() => {
                self.statics.entry(owner).or_default().extend(colliders)
            }
            Ok(_) => {}
            Err(problem) => self.problem(scene, diagnostics, owner, Motion::STATIC, problem),
        }
    }

    fn problem(
        &mut self,
        scene: &SpatialScene,
        diagnostics: &mut Vec<Diagnostic>,
        entity: EntityUuid,
        motion: Motion,
        problem: GeometryProblem,
    ) {
        if motion.mode == RigidBodyMode::Static {
            self.missing_static = true;
        } else {
            self.missing_moving = true;
        }
        diagnostics.push(problem.diagnostic(scene, entity, "nara.spatial.collider_unavailable"));
    }

    fn missing_motion(
        &mut self,
        scene: &SpatialScene,
        diagnostics: &mut Vec<Diagnostic>,
        entity: EntityUuid,
        problem: GeometryProblem,
    ) {
        self.missing_static = true;
        self.missing_moving = true;
        diagnostics.push(problem.diagnostic(scene, entity, "nara.spatial.motion_unavailable"));
    }

    pub(super) fn static_parts(&self) -> StaticParts<'_, C> {
        StaticParts(
            self.statics
                .iter()
                .flat_map(|(&entity, parts)| parts.iter().map(move |part| (entity, part)))
                .collect(),
        )
    }

    fn entity_parts(&self, entity: EntityUuid) -> &[C] {
        if let Some((collider, _)) = self.moving.get(&entity) {
            return std::slice::from_ref(collider);
        }
        self.statics.get(&entity).map_or(&[], Vec::as_slice)
    }

    fn query_unavailable(&self) -> Option<SpatialUnknownReason> {
        if self.missing_static {
            Some(SpatialUnknownReason::IncompleteStaticGeometry)
        } else if self.statics.is_empty() {
            Some(SpatialUnknownReason::NoStaticGeometry)
        } else {
            None
        }
    }
}

pub(super) struct StaticParts<'a, C>(Vec<(EntityUuid, &'a C)>);

impl<C: Clone> StaticParts<'_, C> {
    pub(super) fn inputs(&self) -> impl Iterator<Item = (u128, C)> + '_ {
        self.0
            .iter()
            .enumerate()
            .map(|(index, &(_, collider))| (index as u128, collider.clone()))
    }

    fn owner(&self, id: u128) -> Option<EntityUuid> {
        self.0.get(usize::try_from(id).ok()?).map(|&(id, _)| id)
    }

    fn exclusions(&self, entity: Option<EntityUuid>) -> Vec<u128> {
        let range = entity.map_or(0..0, |id| self.range(id));
        range.map(|index| index as u128).collect()
    }

    fn range(&self, entity: EntityUuid) -> Range<usize> {
        self.0.partition_point(|&(id, _)| id < entity)
            ..self.0.partition_point(|&(id, _)| id <= entity)
    }
}

struct GeometryProblem {
    failure: GeometryFailure,
    component: ComponentTypeId,
}

enum GeometryFailure {
    Invalid(String),
    Unavailable(String),
    Asset(Box<Diagnostic>),
}

impl GeometryProblem {
    fn invalid<T: Schema>(error: impl ToString) -> Self {
        Self {
            failure: GeometryFailure::Invalid(error.to_string()),
            component: ComponentTypeId::new(T::COMPONENT_ID),
        }
    }

    fn unavailable<T: Schema>(error: impl ToString) -> Self {
        Self {
            failure: GeometryFailure::Unavailable(error.to_string()),
            component: ComponentTypeId::new(T::COMPONENT_ID),
        }
    }

    fn mesh_source<T: Schema>(error: mesh::MeshSourceError) -> Self {
        match error {
            mesh::MeshSourceError::Unavailable(message) => Self::unavailable::<T>(message),
            mesh::MeshSourceError::Import(diagnostic) => Self::asset::<T>((*diagnostic).clone()),
        }
    }

    fn asset<T: Schema>(diagnostic: Diagnostic) -> Self {
        Self {
            failure: GeometryFailure::Asset(Box::new(diagnostic)),
            component: ComponentTypeId::new(T::COMPONENT_ID),
        }
    }

    fn diagnostic(self, scene: &SpatialScene, entity: EntityUuid, code: &str) -> Diagnostic {
        let mut diagnostic = match self.failure {
            GeometryFailure::Invalid(message) => {
                scene.diagnostic(code, DiagnosticSeverity::Error, message, Some(entity))
            }
            GeometryFailure::Unavailable(message) => {
                scene.diagnostic(code, DiagnosticSeverity::Warning, message, Some(entity))
            }
            GeometryFailure::Asset(mut diagnostic) => {
                diagnostic.document_id = Some(scene.snapshot.document_id);
                diagnostic.entity_id = Some(entity);
                diagnostic.owner_ref = Some(nara_asset::AssetProductRef::primary(scene.asset_id));
                diagnostic.owner_path = Some(scene.path.clone());
                *diagnostic
            }
        };
        diagnostic.component_id = Some(self.component);
        diagnostic
    }
}

fn typed<T: Schema>(row: &SceneEntity) -> Result<Option<T>, GeometryProblem> {
    row.typed().map_err(GeometryProblem::invalid::<T>)
}

fn has<T: Schema>(row: &SceneEntity) -> bool {
    row.components
        .contains_key(&ComponentTypeId::new(T::COMPONENT_ID))
}

#[derive(Clone, Copy)]
pub(super) struct SpatialFrame {
    pub(super) affine: Affine3A,
    // Rapier uses the composed orientation even when the geometry affine contains shear.
    rotation: Quat,
}

impl SpatialFrame {
    const IDENTITY: Self = Self {
        affine: Affine3A::IDENTITY,
        rotation: Quat::IDENTITY,
    };

    pub(super) fn planar(self) -> Affine2 {
        let (translation, x, y, _) = GlobalTransform::from_affine(self.affine).affine_2d_axes();
        Affine2::from_cols(x, y, translation)
    }
}

pub(super) type WorldFrames = BTreeMap<EntityUuid, Option<SpatialFrame>>;

// Use the snapshot's affines, compose the solver orientation, and pass both through relays.
pub(super) fn world_frames(scene: &SpatialScene) -> WorldFrames {
    let mut frames = WorldFrames::new();
    let mut chain = Vec::new();
    for row in &scene.snapshot.entities {
        let mut next = Some(row);
        let mut parent = Some(SpatialFrame::IDENTITY);
        while let Some(row) = next {
            if let Some(&known) = frames.get(&row.entity) {
                parent = known;
                break;
            }
            frames.insert(row.entity, None);
            chain.push(row);
            next = row.parent.and_then(|id| scene.snapshot.entity(id));
            if row.parent.is_some() && next.is_none() {
                parent = None;
            }
        }
        for row in chain.drain(..).rev() {
            parent = parent.and_then(|parent| match row.local_transform {
                Some(local) => Some(SpatialFrame {
                    affine: row.world_affine?,
                    rotation: parent.rotation * local.orientation(),
                }),
                None if row
                    .component_types
                    .iter()
                    .any(|id| id == Transform::COMPONENT_ID) =>
                {
                    None
                }
                None => Some(parent),
            });
            frames.insert(row.entity, parent);
        }
    }
    frames
}

fn unknown(reason: SpatialUnknownReason) -> SpatialQueryResult {
    SpatialQueryResult::Unknown { reason }
}

fn query_failure(scene: &SpatialScene, error: impl ToString) -> InspectError {
    scene
        .diagnostic(
            "nara.spatial.collision_query",
            DiagnosticSeverity::Error,
            error.to_string(),
            None,
        )
        .into()
}

fn owner<C: Clone>(
    scene: &SpatialScene,
    parts: &StaticParts<C>,
    id: u128,
) -> Result<EntityUuid, InspectError> {
    parts
        .owner(id)
        .ok_or_else(|| query_failure(scene, format!("Physics returned unknown collider {id}.")))
}

fn ray_hit<C: Clone, V, W>(
    scene: &SpatialScene,
    parts: &StaticParts<C>,
    hit: StaticRayHit<V>,
    vector: impl Fn(V) -> W,
) -> Result<SpatialRayHit<W>, InspectError> {
    Ok(SpatialRayHit {
        entity: owner(scene, parts, hit.id)?,
        distance: hit.distance,
        point: vector(hit.point),
        normal: vector(hit.normal),
    })
}

fn contacts<C: Clone, V, W>(
    scene: &SpatialScene,
    parts: &StaticParts<C>,
    results: impl IntoIterator<Item = Result<StaticShapeContacts<V>, InspectError>>,
    vector: impl Fn(V) -> W,
) -> Result<Option<Vec<SpatialContact<W>>>, InspectError> {
    let mut contacts = BTreeMap::<EntityUuid, SpatialContact<W>>::new();
    for result in results {
        let result = result?;
        if !result.unsupported_ids.is_empty() {
            return Ok(None);
        }
        for contact in result.contacts {
            let entity = owner(scene, parts, contact.id)?;
            let entry = contacts.entry(entity);
            if let std::collections::btree_map::Entry::Occupied(previous) = &entry
                && previous.get().surface_clearance <= contact.surface_clearance
            {
                continue;
            }
            entry.insert_entry(SpatialContact {
                entity,
                point: vector(contact.point),
                query_point: vector(contact.query_point),
                normal: vector(contact.normal),
                penetration_depth: contact.penetration_depth,
                surface_clearance: contact.surface_clearance,
            });
        }
    }
    Ok(Some(contacts.into_values().collect()))
}

fn closest<V>(contacts: Vec<SpatialContact<V>>) -> Option<SpatialContact<V>> {
    contacts.into_iter().min_by(|a, b| {
        a.surface_clearance
            .total_cmp(&b.surface_clearance)
            .then_with(|| a.entity.cmp(&b.entity))
    })
}

pub(super) fn raycast_2d(
    scene: &SpatialScene,
    diagnostics: &mut Vec<Diagnostic>,
    origin: Vec2,
    direction: Vec2,
    max_distance: f32,
    exclude: Option<EntityUuid>,
) -> Result<SpatialQueryResult, InspectError> {
    let geometry = gather_2d(scene, &world_frames(scene), diagnostics);
    if let Some(reason) = geometry.query_unavailable() {
        return Ok(unknown(reason));
    }
    let parts = geometry.static_parts();
    let static_scene = nara_physics2d::stateless::StaticCollisionScene::with_ids(parts.inputs())
        .map_err(|error| query_failure(scene, error))?;
    let hit = static_scene
        .cast_ray(
            origin,
            direction,
            max_distance,
            query_filter(&parts.exclusions(exclude)),
        )
        .map_err(|error| query_failure(scene, error))?
        .map(|hit| ray_hit(scene, &parts, hit, |point| point.to_array()))
        .transpose()?;
    Ok(SpatialQueryResult::Raycast2d { hit })
}

pub(super) fn raycast_3d(
    scene: &SpatialScene,
    meshes: &mut MeshSources<'_>,
    diagnostics: &mut Vec<Diagnostic>,
    origin: Vec3,
    direction: Vec3,
    max_distance: f32,
    exclude: Option<EntityUuid>,
) -> Result<SpatialQueryResult, InspectError> {
    let geometry = gather_3d(scene, &world_frames(scene), meshes, diagnostics);
    if let Some(reason) = geometry.query_unavailable() {
        return Ok(unknown(reason));
    }
    let parts = geometry.static_parts();
    let static_scene = nara_physics3d::stateless::StaticCollisionScene::with_ids(parts.inputs())
        .map_err(|error| query_failure(scene, error))?;
    let hit = static_scene
        .cast_ray(
            origin,
            direction,
            max_distance,
            query_filter(&parts.exclusions(exclude)),
        )
        .map_err(|error| query_failure(scene, error))?
        .map(|hit| ray_hit(scene, &parts, hit, |point| point.to_array()))
        .transpose()?;
    Ok(SpatialQueryResult::Raycast3d { hit })
}

pub(super) fn contacts_2d(
    scene: &SpatialScene,
    diagnostics: &mut Vec<Diagnostic>,
    entity: EntityUuid,
    clearance: Option<f32>,
) -> Result<SpatialQueryResult, InspectError> {
    let geometry = gather_2d(scene, &world_frames(scene), diagnostics);
    let query = geometry.entity_parts(entity);
    if query.is_empty() {
        return Ok(unknown(SpatialUnknownReason::EntityColliderUnavailable));
    }
    if let Some(reason) = geometry.query_unavailable() {
        return Ok(unknown(reason));
    }
    let parts = geometry.static_parts();
    let static_scene = nara_physics2d::stateless::StaticCollisionScene::with_ids(parts.inputs())
        .map_err(|error| query_failure(scene, error))?;
    let exclude = parts.exclusions(Some(entity));
    let hits = query.iter().map(|collider| {
        static_scene
            .shape_contacts(
                collider.shape(),
                *collider.position(),
                clearance.unwrap_or_default(),
                query_filter(&exclude),
            )
            .map_err(|error| query_failure(scene, error))
    });
    let Some(contacts) = contacts(scene, &parts, hits, |point| point.to_array())? else {
        return Ok(unknown(SpatialUnknownReason::UnsupportedContact));
    };
    Ok(if clearance.is_some() {
        SpatialQueryResult::Clearance2d {
            contact: closest(contacts),
        }
    } else {
        SpatialQueryResult::Overlap2d { contacts }
    })
}

pub(super) fn contacts_3d(
    scene: &SpatialScene,
    meshes: &mut MeshSources<'_>,
    diagnostics: &mut Vec<Diagnostic>,
    entity: EntityUuid,
    clearance: Option<f32>,
) -> Result<SpatialQueryResult, InspectError> {
    let geometry = gather_3d(scene, &world_frames(scene), meshes, diagnostics);
    let query = geometry.entity_parts(entity);
    if query.is_empty() {
        return Ok(unknown(SpatialUnknownReason::EntityColliderUnavailable));
    }
    if let Some(reason) = geometry.query_unavailable() {
        return Ok(unknown(reason));
    }
    let parts = geometry.static_parts();
    let static_scene = nara_physics3d::stateless::StaticCollisionScene::with_ids(parts.inputs())
        .map_err(|error| query_failure(scene, error))?;
    let exclude = parts.exclusions(Some(entity));
    let hits = query.iter().map(|collider| {
        static_scene
            .shape_contacts(
                collider.shape(),
                *collider.position(),
                clearance.unwrap_or_default(),
                query_filter(&exclude),
            )
            .map_err(|error| query_failure(scene, error))
    });
    let Some(contacts) = contacts(scene, &parts, hits, |point| point.to_array())? else {
        return Ok(unknown(SpatialUnknownReason::UnsupportedContact));
    };
    Ok(if clearance.is_some() {
        SpatialQueryResult::Clearance3d {
            contact: closest(contacts),
        }
    } else {
        SpatialQueryResult::Overlap3d { contacts }
    })
}

pub(super) fn query_filter(exclude: &[u128]) -> StaticQueryFilter<'_> {
    StaticQueryFilter {
        exclude,
        include_sensors: false,
    }
}

pub(super) fn diagnose(
    scene: &SpatialScene,
    meshes: &mut MeshSources<'_>,
    diagnostics: &mut Vec<Diagnostic>,
    spec: &super::SpatialQuerySpec,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SpatialQueryResult, InspectError> {
    use super::SpatialQuerySpec;
    use crate::dev_session::spatial::{Projection, route_clearance};
    use nara_scene::components::{CameraKind, CameraSource};
    let frames = world_frames(scene);
    let mut geometry = gather_3d(scene, &frames, meshes, diagnostics);
    if geometry.missing_static {
        return Ok(unknown(SpatialUnknownReason::IncompleteStaticGeometry));
    }
    let error = |msg: &str| query_failure(scene, msg);
    let rows = &scene.document().entities;
    let resolve = |key: &str| {
        if let Ok(id) = key.parse::<EntityUuid>() {
            return Ok(id);
        }
        let mut found = rows.iter().filter(|row| row.name == key);
        let id = found.next().ok_or_else(|| error("Unknown entity"))?.id;
        if found.next().is_some() {
            return Err(error("Ambiguous name, use an entity UUID"));
        }
        Ok(id)
    };
    if let SpatialQuerySpec::RouteClearance(q) = spec {
        for key in &q.exclude_entities {
            geometry.statics.remove(&resolve(key)?);
        }
    }
    let parts = geometry.static_parts();
    let world =
        StaticCollisionScene::with_ids(parts.inputs()).map_err(|e| query_failure(scene, e))?;
    let ray = |origin, dir, length, exclude| {
        let skip = parts.exclusions(exclude);
        world
            .cast_ray(origin, dir, length, query_filter(&skip))
            .map_err(|e| query_failure(scene, e))?
            .map(|hit| Ok((owner(scene, &parts, hit.id)?.to_string(), hit.distance)))
            .transpose()
    };
    if let SpatialQuerySpec::RouteClearance(q) = spec {
        // Entity exclusions were applied before assigning stable collider indices.
        let probe = OfflineProbe {
            world: &world,
            parts: &parts,
            stop: RefCell::new(stop),
            error: RefCell::new(None),
        };
        let report = route_clearance(q, &probe).map_err(|e| error(&e))?;
        return match probe.error.into_inner() {
            Some(e) => Err(error(&e)),
            None => Ok(SpatialQueryResult::RouteClearance(report)),
        };
    }
    let SpatialQuerySpec::CameraSightline(q) = spec else {
        unreachable!()
    };
    let (row, camera) = rows
        .iter()
        .filter_map(|row| {
            let c = row.typed::<CameraSource>().ok()??;
            (c.enabled
                && c.pipeline == CameraKind::Pbr3d
                && q.camera_name.as_ref().is_none_or(|name| *name == row.name))
            .then_some((row, c))
        })
        .min_by_key(|(_, c)| c.order)
        .ok_or_else(|| error("3D camera unavailable"))?;
    let frame = |id| {
        frames
            .get(&id)
            .copied()
            .flatten()
            .ok_or_else(|| error("Missing world transform"))
    };
    let pose = frame(row.id)?;
    let eye = Vec3::from(pose.affine.translation);
    let projection = Projection {
        name: row.name.clone(),
        viewport: camera
            .viewport
            .map(|r| [r.x, r.y, r.width, r.height].map(|v| v as f32)),
        normalized: camera
            .normalized_viewport
            .map(|r| [r.left, r.top, r.right, r.bottom]),
        aspect: camera.aspect_ratio,
        fov_y: camera.fov_y,
        ortho_height: camera.orthographic_height.map(|h| h / camera.zoom),
        near: camera.near,
        far: camera.far.or(camera.orthographic_height.map(|_| 1000.)),
    };
    projection
        .sightline(
            q,
            |key| Ok(frame(resolve(key)?)?.affine.translation.to_array()),
            |point| (pose.rotation.conjugate() * (Vec3::from_array(point) - eye)).to_array(),
            |origin, point, key| {
                let origin = eye + pose.rotation * Vec3::from_array(origin);
                let dir = Vec3::from_array(point) - origin;
                if dir.length() <= SIGHTLINE_TARGET_EPSILON {
                    return Ok(None);
                }
                ray(
                    origin,
                    dir,
                    dir.length() - SIGHTLINE_TARGET_EPSILON,
                    Some(resolve(key)?),
                )
            },
        )
        .map(SpatialQueryResult::CameraSightline)
}

// The protocol probe is infallible. Preserve the first geometry error and skip later work.
struct OfflineProbe<'a> {
    world: &'a StaticCollisionScene,
    parts: &'a StaticParts<'a, Collider>,
    stop: RefCell<&'a mut dyn FnMut() -> bool>,
    error: RefCell<Option<String>>,
}
impl OfflineProbe<'_> {
    fn checked<T>(&self, result: Result<T, impl ToString>) -> Option<T> {
        result
            .map_err(|e| self.error.replace(Some(e.to_string())))
            .ok()
    }
    fn ray(&self, origin: Vec3, dir: Vec3, d: f32, skip: &[u128]) -> Option<RouteHit<usize>> {
        if self.error.borrow().is_some() {
            return None;
        }
        if self.stop.borrow_mut()() {
            self.error.replace(Some("Route query interrupted".into()));
            return None;
        }
        let hit = self.checked(self.world.cast_ray(origin, dir, d, query_filter(skip)))??;
        Some(RouteHit {
            hit_id: hit.id as usize,
            entity_label: self.parts.owner(hit.id).map(|id| id.to_string()),
            distance: hit.distance,
        })
    }
}
impl RoutePhysicsProbe for OfflineProbe<'_> {
    type HitId = usize;
    fn raycast_down(&self, o: Vec3, d: f32, _: &[String]) -> Option<RouteHit<usize>> {
        self.ray(o, -Vec3::Y, d, &[])
    }
    fn raycast_up(
        &self,
        o: Vec3,
        d: f32,
        _: &[String],
        exclude: Option<&usize>,
    ) -> Option<RouteHit<usize>> {
        self.ray(o, Vec3::Y, d, exclude.map(|&id| id as u128).as_slice())
    }
    fn body_contacts(
        &self,
        [x, z]: [f32; 2],
        bottom: f32,
        top: f32,
        radius: f32,
        _: &[String],
        exclude: &[usize],
    ) -> Vec<RouteBodyContact<usize>> {
        if self.error.borrow().is_some() {
            return vec![];
        }
        let body = Collider3d::CylinderY {
            half_height: (top - bottom) * 0.5,
            radius,
        };
        let pose = PhysicsPose3d::new(Vec3::new(x, (top + bottom) * 0.5, z), Quat::IDENTITY);
        let Some(c) = self.checked(shape_collider(&body, pose)) else {
            return vec![];
        };
        let skip = exclude.iter().map(|&id| id as u128).collect::<Vec<_>>();
        let Some(hits) = self.checked(self.world.shape_contacts(
            c.shape(),
            *c.position(),
            0.,
            query_filter(&skip),
        )) else {
            return vec![];
        };
        if !hits.unsupported_ids.is_empty() {
            self.error.replace(Some("Unsupported body contact".into()));
            return vec![];
        }
        hits.contacts
            .into_iter()
            .map(|hit| RouteBodyContact {
                hit_id: hit.id as usize,
                entity_label: self.parts.owner(hit.id).map(|id| id.to_string()),
                penetration: hit.penetration_depth,
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/route_probe.rs"]
mod route_probe;
