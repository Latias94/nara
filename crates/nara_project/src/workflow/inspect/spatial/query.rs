use std::{
    collections::BTreeMap,
    fs::File,
    io,
    path::{Component, Path},
};

use nara_core::{AssetId, DocumentId, EntityUuid, Vec2, Vec3, fs::SafeDir};
use nara_dev_protocol::session_rpc::{
    RouteClearanceQuery, RouteClearanceReport, SightlineQuery, SightlineReport,
};
use nara_scene::authoring::SceneEntity;
use serde::{Deserialize, Serialize};

use super::{
    super::{Diagnostic, INSPECT_SCHEMA_VERSION, InspectError, diagnostics_ok},
    SpatialScene, collision, navigation,
};

const SPEC_LIMIT: usize = 64 * 1024;

/// World-space spatial operations. Distances are in meters and vectors are JSON arrays.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpatialQuerySpec {
    RouteClearance(RouteClearanceQuery),
    CameraSightline(SightlineQuery),
    #[serde(rename = "raycast_2d")]
    Raycast2d {
        origin: [f32; 2],
        direction: [f32; 2],
        max_distance: f32,
        exclude_entity: Option<EntityUuid>,
    },
    #[serde(rename = "raycast_3d")]
    Raycast3d {
        origin: [f32; 3],
        direction: [f32; 3],
        max_distance: f32,
        exclude_entity: Option<EntityUuid>,
    },
    /// Tests the authored shape at the entity's world pose against other solid statics.
    #[serde(rename = "overlap_2d")]
    Overlap2d {
        entity: EntityUuid,
    },
    #[serde(rename = "overlap_3d")]
    Overlap3d {
        entity: EntityUuid,
    },
    /// Finds the closest or most deeply penetrating contact within the distance bound.
    #[serde(rename = "clearance_2d")]
    Clearance2d {
        entity: EntityUuid,
        max_distance: f32,
    },
    #[serde(rename = "clearance_3d")]
    Clearance3d {
        entity: EntityUuid,
        max_distance: f32,
    },
    NavPath {
        start: [f32; 3],
        goal: [f32; 3],
        #[serde(default = "default_snap_distance")]
        max_snap_distance: f32,
        /// An explicit `.nav3d.ron` asset path or UUID if automatic selection is ambiguous.
        navmesh: Option<String>,
    },
    NavReachability {
        start: [f32; 3],
        goal: [f32; 3],
        #[serde(default = "default_snap_distance")]
        max_snap_distance: f32,
        navmesh: Option<String>,
    },
    /// Traces the walkable surface between the start and end XZ positions.
    NavRaycast {
        start: [f32; 3],
        end: [f32; 3],
        navmesh: Option<String>,
    },
}

fn default_snap_distance() -> f32 {
    1.0
}

#[derive(Debug, Serialize)]
pub struct SpatialQueryInspection {
    pub schema_version: u32,
    pub ok: bool,
    pub asset_id: AssetId,
    pub document_id: DocumentId,
    pub scene_rev: String,
    pub spatial_read_revs: BTreeMap<EntityUuid, String>,
    /// BLAKE3 of each external navigation recipe or collision mesh source read by this query.
    pub external_asset_digests: BTreeMap<AssetId, String>,
    pub result: SpatialQueryResult,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpatialQueryResult {
    RouteClearance(RouteClearanceReport),
    CameraSightline(SightlineReport),
    Unknown {
        reason: SpatialUnknownReason,
    },
    #[serde(rename = "raycast_2d")]
    Raycast2d {
        hit: Option<SpatialRayHit<[f32; 2]>>,
    },
    #[serde(rename = "raycast_3d")]
    Raycast3d {
        hit: Option<SpatialRayHit<[f32; 3]>>,
    },
    #[serde(rename = "overlap_2d")]
    Overlap2d {
        contacts: Vec<SpatialContact<[f32; 2]>>,
    },
    #[serde(rename = "overlap_3d")]
    Overlap3d {
        contacts: Vec<SpatialContact<[f32; 3]>>,
    },
    #[serde(rename = "clearance_2d")]
    Clearance2d {
        contact: Option<SpatialContact<[f32; 2]>>,
    },
    #[serde(rename = "clearance_3d")]
    Clearance3d {
        contact: Option<SpatialContact<[f32; 3]>>,
    },
    NavPath {
        navmesh: AssetId,
        reachability: SpatialReachability,
        points: Vec<[f32; 3]>,
        links: Vec<SpatialNavLink>,
    },
    NavReachability {
        navmesh: AssetId,
        reachability: SpatialReachability,
    },
    NavRaycast {
        navmesh: AssetId,
        outcome: SpatialNavRaycast,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpatialUnknownReason {
    NoStaticGeometry,
    IncompleteStaticGeometry,
    EntityColliderUnavailable,
    UnsupportedContact,
    NavmeshUnavailable,
}

#[derive(Debug, Serialize)]
pub struct SpatialRayHit<V> {
    pub entity: EntityUuid,
    pub distance: f32,
    pub point: V,
    pub normal: V,
}

#[derive(Debug, Serialize)]
pub struct SpatialContact<V> {
    pub entity: EntityUuid,
    pub point: V,
    pub query_point: V,
    pub normal: V,
    pub penetration_depth: f32,
    pub surface_clearance: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpatialReachability {
    Reachable,
    Partial,
    Unreachable,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct SpatialNavLink {
    pub tag: u32,
    pub start_index: usize,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SpatialNavRaycast {
    NoSurface,
    Clear,
    Hit {
        point: [f32; 3],
        t: f32,
        triangle: u32,
    },
}

/// Loads inline JSON or a bounded regular file at an explicit absolute or project-relative path.
/// For remote callers, deserialize [`SpatialQuerySpec`] directly to keep queries inline.
pub fn load_spatial_query_spec(
    project_dir: &Path,
    input: &str,
) -> Result<SpatialQuerySpec, InspectError> {
    let input = input.trim();
    if input.starts_with(['{', '[']) {
        return decode(input.as_bytes(), None);
    }
    let path = Path::new(input);
    let file = if path.is_absolute() {
        open_absolute_spec(path)
    } else {
        open_relative_spec(project_dir, path)
    };
    let bytes = file
        .and_then(|mut file| nara_core::vfs::read_bounded(&mut file, SPEC_LIMIT))
        .map_err(|error| {
            let code = if error.kind() == io::ErrorKind::FileTooLarge {
                "nara.spatial.query_too_large"
            } else {
                "nara.spatial.query_read"
            };
            Diagnostic::error(code, "spatial", error.to_string()).at_path(input)
        })?;
    decode(&bytes, Some(input))
}

fn open_absolute_spec(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    nara_core::vfs::verify_filesystem_path(path)?;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path
        .file_name()
        .and_then(|part| part.to_str())
        .ok_or(io::ErrorKind::InvalidInput)?;
    SafeDir::open_root(parent)?.open_file(name)
}

fn open_relative_spec(project_dir: &Path, path: &Path) -> io::Result<File> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a project-relative file path",
        )
    };
    let mut parts = path
        .components()
        .filter(|part| *part != Component::CurDir)
        .peekable();
    let mut root = SafeDir::open_root(project_dir)?;
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            return Err(invalid());
        };
        let name = part.to_str().ok_or_else(invalid)?;
        if parts.peek().is_none() {
            return root.open_file(name);
        }
        root = root.open_dir(name)?;
    }
    Err(invalid())
}

fn decode(bytes: &[u8], path: Option<&str>) -> Result<SpatialQuerySpec, InspectError> {
    let locate = |mut diagnostic: Diagnostic| {
        diagnostic.path = path.map(str::to_owned);
        diagnostic
    };
    if bytes.len() > SPEC_LIMIT {
        return Err(locate(Diagnostic::error(
            "nara.spatial.query_too_large",
            "spatial",
            format!("query exceeds {SPEC_LIMIT} bytes"),
        ))
        .into());
    }
    let spec: SpatialQuerySpec = serde_json::from_slice(bytes).map_err(|error| {
        let mut diagnostic =
            Diagnostic::error("nara.spatial.query_parse", "spatial", error.to_string());
        diagnostic.line = Some(error.line()).filter(|&line| line != 0);
        diagnostic.column = Some(error.column()).filter(|&column| column != 0);
        locate(diagnostic)
    })?;
    spec.validate(path)?;
    Ok(spec)
}

impl SpatialQuerySpec {
    fn validate(&self, path: Option<&str>) -> Result<(), InspectError> {
        let validation = match self {
            Self::RouteClearance(q) => q.validate(),
            Self::CameraSightline(q) => q.validate(),
            _ => Ok(()),
        };
        let valid = match self {
            Self::RouteClearance(_) | Self::CameraSightline(_) => validation.is_ok(),
            Self::Raycast2d {
                origin,
                direction,
                max_distance,
                ..
            } => {
                finite(origin)
                    && finite(direction)
                    && *direction != [0.0; 2]
                    && distance(*max_distance)
            }
            Self::Raycast3d {
                origin,
                direction,
                max_distance,
                ..
            } => {
                finite(origin)
                    && finite(direction)
                    && *direction != [0.0; 3]
                    && distance(*max_distance)
            }
            Self::Clearance2d { max_distance, .. } | Self::Clearance3d { max_distance, .. } => {
                distance(*max_distance)
            }
            Self::NavPath {
                start,
                goal,
                max_snap_distance,
                ..
            }
            | Self::NavReachability {
                start,
                goal,
                max_snap_distance,
                ..
            } => finite(start) && finite(goal) && distance(*max_snap_distance),
            Self::NavRaycast { start, end, .. } => finite(start) && finite(end),
            Self::Overlap2d { .. } | Self::Overlap3d { .. } => true,
        };
        if !valid {
            let mut diagnostic = Diagnostic::error(
                "nara.spatial.invalid_query",
                "spatial",
                validation.err().as_deref().unwrap_or("Use finite coordinates and nonnegative distances. Ray directions must be nonzero."),
            );
            diagnostic.path = path.map(str::to_owned);
            return Err(diagnostic.into());
        }
        Ok(())
    }

    fn subject(&self) -> Option<EntityUuid> {
        match self {
            Self::Overlap2d { entity }
            | Self::Overlap3d { entity }
            | Self::Clearance2d { entity, .. }
            | Self::Clearance3d { entity, .. } => Some(*entity),
            Self::Raycast2d { exclude_entity, .. } | Self::Raycast3d { exclude_entity, .. } => {
                *exclude_entity
            }
            _ => None,
        }
    }

    fn reads_entity(&self, row: &SceneEntity) -> bool {
        Some(row.id) == self.subject()
            || match self {
                Self::Raycast2d { .. } | Self::Overlap2d { .. } | Self::Clearance2d { .. } => {
                    collision::has_2d_geometry(row)
                }
                Self::Raycast3d { .. } | Self::Overlap3d { .. } | Self::Clearance3d { .. } => {
                    collision::has_3d_geometry(row)
                }
                Self::CameraSightline(_)
                | Self::RouteClearance(_)
                | Self::NavPath { .. }
                | Self::NavReachability { .. }
                | Self::NavRaycast { .. } => true,
            }
    }
}

fn finite<const N: usize>(values: &[f32; N]) -> bool {
    values.iter().all(|value| value.is_finite())
}
fn distance(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

/// Queries a scene's expanded, authored geometry with the shared revision contract.
pub fn inspect_spatial_query(
    project_dir: &Path,
    scene: Option<&str>,
    spec: &SpatialQuerySpec,
) -> Result<SpatialQueryInspection, InspectError> {
    query_interruptible(project_dir, scene, spec, &mut || false)
}

pub(in crate::workflow) fn query_interruptible(
    project_dir: &Path,
    scene: Option<&str>,
    spec: &SpatialQuerySpec,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SpatialQueryInspection, InspectError> {
    spec.validate(None)?;
    let context = super::InspectionContext::open(project_dir)?;
    let mut scene = SpatialScene::required(&context, scene, stop)?;
    let mut diagnostics = std::mem::take(&mut scene.diagnostics);
    let mut meshes = collision::MeshSources::new(scene.index);
    let mut external_asset_digests = BTreeMap::new();
    let result = match spec {
        SpatialQuerySpec::RouteClearance(_) | SpatialQuerySpec::CameraSightline(_) => {
            collision::diagnose(&scene, &mut meshes, &mut diagnostics, spec, stop)
        }
        SpatialQuerySpec::Raycast2d {
            origin,
            direction,
            max_distance,
            exclude_entity,
        } => collision::raycast_2d(
            &scene,
            &mut diagnostics,
            Vec2::from_array(*origin),
            Vec2::from_array(*direction),
            *max_distance,
            *exclude_entity,
        ),
        SpatialQuerySpec::Raycast3d {
            origin,
            direction,
            max_distance,
            exclude_entity,
        } => collision::raycast_3d(
            &scene,
            &mut meshes,
            &mut diagnostics,
            Vec3::from_array(*origin),
            Vec3::from_array(*direction),
            *max_distance,
            *exclude_entity,
        ),
        SpatialQuerySpec::Overlap2d { entity } => {
            collision::contacts_2d(&scene, &mut diagnostics, *entity, None)
        }
        SpatialQuerySpec::Overlap3d { entity } => {
            collision::contacts_3d(&scene, &mut meshes, &mut diagnostics, *entity, None)
        }
        SpatialQuerySpec::Clearance2d {
            entity,
            max_distance,
        } => collision::contacts_2d(&scene, &mut diagnostics, *entity, Some(*max_distance)),
        SpatialQuerySpec::Clearance3d {
            entity,
            max_distance,
        } => collision::contacts_3d(
            &scene,
            &mut meshes,
            &mut diagnostics,
            *entity,
            Some(*max_distance),
        ),
        SpatialQuerySpec::NavPath { .. }
        | SpatialQuerySpec::NavReachability { .. }
        | SpatialQuerySpec::NavRaycast { .. } => Ok(navigation::query(
            &scene,
            &mut meshes,
            spec,
            &mut external_asset_digests,
            &mut diagnostics,
        )),
    }
    .map_err(|error| error.with_context(std::mem::take(&mut diagnostics)))?;
    if let SpatialQueryResult::Unknown { reason } = result {
        diagnostics.push(scene.diagnostic(
            "nara.spatial.query_unknown",
            super::DiagnosticSeverity::Info,
            reason.message(),
            spec.subject(),
        ));
    }
    let owners = scene
        .document()
        .entities
        .iter()
        .filter(|row| spec.reads_entity(row))
        .map(|row| row.id);
    let spatial_read_revs = scene.snapshot.spatial_read_revs(owners);
    external_asset_digests.extend(meshes.into_digests());
    diagnostics.sort_unstable();
    diagnostics.dedup();
    Ok(SpatialQueryInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        ok: diagnostics_ok(&diagnostics),
        asset_id: scene.asset_id,
        document_id: scene.snapshot.document_id,
        scene_rev: scene.snapshot.base_scene_rev,
        spatial_read_revs,
        external_asset_digests,
        result,
        diagnostics,
    })
}

impl SpatialUnknownReason {
    fn message(self) -> &'static str {
        match self {
            Self::NoStaticGeometry => {
                "This scene has no usable solid static colliders for the requested dimension."
            }
            Self::IncompleteStaticGeometry => {
                "Some of the scene's static geometry could not be resolved."
            }
            Self::EntityColliderUnavailable => {
                "The requested entity has no usable solid collider in this dimension."
            }
            Self::UnsupportedContact => {
                "The physics solver could not determine contact for one or more candidate shapes."
            }
            Self::NavmeshUnavailable => "A navigation mesh is unavailable for the selected scene.",
        }
    }
}
