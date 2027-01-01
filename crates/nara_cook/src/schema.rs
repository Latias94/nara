use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::OnceLock,
};

use nara_core::{ProjectWorkspaceLayout, fs::SafeDir};
use nara_reflect::{
    ComponentCatalogFileError, ComponentCatalogFileLimits, ComponentCodecError, ComponentSchema,
    ComponentSchemaCatalog,
};
use thiserror::Error;

use nara_manifest::BitmaskLabelError;
#[cfg(feature = "schema-2d")]
pub use nara_physics2d::RigidBody2d;

use crate::{
    cargo::{BuildError, BuildEvent, BuildRequest, build_interruptible},
    process::{ProjectTrust, capture_stdout},
    project::{ProjectCheckError, read_manifest_config},
};

pub const SCHEMA_BINARY: &str = "nara_schema";
pub const SCHEMA_CACHE_PATH: &str = ProjectWorkspaceLayout::AUTHORING_SCHEMA_REL;

/// Returns the subsystem schemas available to Cook and the editor.
pub fn builtin_subsystem_schemas() -> Result<Vec<ComponentSchema>, ComponentCodecError> {
    let mut schemas = nara_render_data::builtin_render_data_schemas()?;
    #[cfg(feature = "schema-3d")]
    schemas.extend(nara_render_data_3d::builtin_render_data_3d_schemas()?);
    schemas.extend(nara_audio::builtin_audio_schemas()?);
    #[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
    schemas.extend(nara_camera_rig::builtin_camera_rig_schemas()?);
    #[cfg(feature = "schema-3d")]
    schemas.extend(nara_animation::builtin_pose_schemas()?);
    #[cfg(feature = "schema-2d")]
    schemas.extend(nara_physics2d::builtin_physics2d_schemas()?);
    #[cfg(feature = "schema-3d")]
    for schema in nara_physics3d::builtin_physics3d_schemas()? {
        // Both physics plugins publish the same contact material.
        if !schemas.contains(&schema) {
            schemas.push(schema);
        }
    }
    Ok(schemas)
}

pub fn scene_schemas(
    project: &ComponentSchemaCatalog,
) -> Result<Vec<ComponentSchema>, ComponentCodecError> {
    Ok(scene_schema_refs(project)?.into_iter().cloned().collect())
}

pub(crate) fn builtin_scene_catalog() -> Result<&'static ComponentSchemaCatalog, ComponentCodecError>
{
    static BUILTIN: OnceLock<Result<ComponentSchemaCatalog, ComponentCodecError>> = OnceLock::new();

    BUILTIN
        .get_or_init(|| {
            let mut schemas = nara_scene::authoring::builtin_component_schemas()?;
            schemas.extend(builtin_subsystem_schemas()?);
            ComponentSchemaCatalog::from_components(schemas)
                .map_err(|error| ComponentCodecError::Message(error.to_string()))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Built-in 3D components whose asset-product links are validated only when `schema-3d` is compiled in.
#[cfg(not(feature = "schema-3d"))]
const SCHEMA_3D_LINK_VALIDATED_IDS: &[&str] = &[
    "nara.BiomeScatter3d",
    "nara.CloudWeatherMap3d",
    "nara.DetailLayer3d",
    "nara.FoliageField3dSource",
    "nara.GpuParticleEmitter3d",
    "nara.IrradianceProbe3d",
    "nara.LightCookie3d",
    "nara.LightmapAtlas3d",
    "nara.LodGroup3d",
    "nara.MultiMesh3d",
    "nara.Terrain3dSource",
    "nara.WorldUi3d",
];

/// Borrows the enabled built-in and project schemas, validating shared component IDs.
pub fn scene_schema_refs(
    project: &ComponentSchemaCatalog,
) -> Result<Vec<&ComponentSchema>, ComponentCodecError> {
    let builtin = builtin_scene_catalog()?.components();
    let mut schemas = Vec::with_capacity(builtin.len() + project.components().len());
    schemas.extend(builtin);
    for schema in project.components() {
        #[cfg(not(feature = "schema-3d"))]
        if SCHEMA_3D_LINK_VALIDATED_IDS.contains(&schema.id().as_str()) {
            return Err(ComponentCodecError::Message(format!(
                "built-in 3D component '{}' requires nara_cook feature 'schema-3d' (or '3d') for asset-link validation",
                schema.id()
            )));
        }
        match builtin.binary_search_by(|internal| internal.id().cmp(schema.id())) {
            Ok(index) => {
                let internal = &builtin[index];
                let compatible = internal == schema
                    || (schema.authoring_initial_value().is_none()
                        && internal.authoring_initial_value().is_some_and(|initial| {
                            &schema.clone().with_authoring_initial_value(initial.clone())
                                == internal
                        }));
                if !compatible {
                    return Err(ComponentCodecError::Message(format!(
                        "built-in component '{}' schema exported by project does not match cook built-in schema",
                        schema.id()
                    )));
                }
            }
            Err(_) => schemas.push(schema),
        }
    }
    Ok(schemas)
}

#[derive(Debug, Error)]
pub enum SchemaCacheError {
    #[error("building and running a Schema exporter requires a trusted project")]
    UntrustedProject,
    #[error("Schema refresh requires the {SCHEMA_BINARY} Cargo binary")]
    WrongBinary,
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error("could not run the Schema exporter: {0}")]
    ProducerIo(#[source] io::Error),
    #[error("the Schema exporter failed ({0})")]
    ProducerFailed(ExitStatus),
    #[error("Schema refresh was interrupted")]
    Interrupted,
    #[error("the Schema catalog exceeds {limit} bytes")]
    TooLarge { limit: usize },
    #[error("invalid Schema catalog: {0}")]
    InvalidCatalog(#[from] ComponentCatalogFileError),
    #[error(transparent)]
    Project(#[from] ProjectCheckError),
    #[error(transparent)]
    Schema(#[from] ComponentCodecError),
    #[error(transparent)]
    BitmaskLabels(#[from] BitmaskLabelError),
    #[error("could not access the Schema cache: {0}")]
    CacheIo(#[from] io::Error),
}

/// Builds and runs the project's `nara_schema` target and publishes its stdout catalog.
///
/// Cargo diagnostics and the exporter's stderr are delivered to `emit`. The exporter must
/// write one catalog JSON document to stdout and exit successfully. Failed builds, unsuccessful
/// exits, and invalid catalogs leave the previous cache available through [`read_schema_cache`].
pub fn refresh_schema(
    request: &BuildRequest<'_>,
    trust: ProjectTrust,
    emit: impl FnMut(BuildEvent),
) -> Result<ComponentSchemaCatalog, SchemaCacheError> {
    refresh_schema_interruptible(request, trust, || false, emit)
}

/// Refreshes Schema and stops the active build or exporter when cancellation is requested.
/// The previous cache stays available if cancellation is observed before publication.
/// The output callback runs on the supervising thread and must return promptly.
pub fn refresh_schema_interruptible(
    request: &BuildRequest<'_>,
    trust: ProjectTrust,
    interrupted: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<ComponentSchemaCatalog, SchemaCacheError> {
    let mut interrupted = interrupted;
    let produced = produce_schema(request, trust, &mut interrupted, emit)?;
    produced.publish(SCHEMA_CACHE_PATH, interrupted)?;
    Ok(produced.catalog)
}

pub(super) struct ProducedSchema {
    project_dir: PathBuf,
    bytes: Vec<u8>,
    pub(super) catalog: ComponentSchemaCatalog,
}

impl ProducedSchema {
    pub(super) fn publish(
        &self,
        cache: &str,
        interrupted: impl FnMut() -> bool,
    ) -> Result<(), SchemaCacheError> {
        publish_schema(&self.project_dir, cache, &self.bytes, interrupted)
    }
}

pub(super) fn produce_schema(
    request: &BuildRequest<'_>,
    trust: ProjectTrust,
    mut interrupted: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<ProducedSchema, SchemaCacheError> {
    if trust != ProjectTrust::Trusted {
        return Err(SchemaCacheError::UntrustedProject);
    }
    if request.binary != SCHEMA_BINARY {
        return Err(SchemaCacheError::WrongBinary);
    }
    let project_dir = request.project_dir.canonicalize().map_err(BuildError::Io)?;
    let request = BuildRequest {
        project_dir: &project_dir,
        ..*request
    };

    let executable = match build_interruptible(&request, trust, &mut interrupted, &mut emit) {
        Err(BuildError::Interrupted) => return Err(SchemaCacheError::Interrupted),
        result => result?,
    };
    if interrupted() {
        return Err(SchemaCacheError::Interrupted);
    }
    let limit = catalog_limit();
    let mut cancelled = false;
    let output = capture_stdout(
        &project_dir,
        &executable,
        &[],
        limit,
        || {
            cancelled = cancelled || interrupted();
            cancelled
        },
        |line| emit(BuildEvent::Output(line)),
    );
    let (status, stdout) = output.map_err(|error| {
        if error.kind() == io::ErrorKind::FileTooLarge {
            SchemaCacheError::TooLarge { limit }
        } else {
            SchemaCacheError::ProducerIo(error)
        }
    })?;
    let catalog =
        validate_produced_schema(&project_dir, status, &stdout, || cancelled || interrupted())?;
    Ok(ProducedSchema {
        project_dir,
        bytes: stdout,
        catalog,
    })
}

/// Loads the last successful cache without building or executing the project.
pub fn read_schema_cache(
    project_dir: &Path,
) -> Result<Option<ComponentSchemaCatalog>, SchemaCacheError> {
    read_at(project_dir, SCHEMA_CACHE_PATH)
}

pub(super) fn read_at(
    project_dir: &Path,
    cache: &str,
) -> Result<Option<ComponentSchemaCatalog>, SchemaCacheError> {
    let mut file = match open_cache(project_dir, cache) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let limit = catalog_limit();
    let bytes = nara_core::vfs::read_bounded(&mut file, limit).map_err(|error| {
        if error.kind() == io::ErrorKind::FileTooLarge {
            SchemaCacheError::TooLarge { limit }
        } else {
            error.into()
        }
    })?;
    Ok(Some(ComponentSchemaCatalog::from_json_bytes(&bytes)?))
}

fn catalog_limit() -> usize {
    ComponentCatalogFileLimits::default().encoded_bytes().get()
}

#[cfg(all(test, feature = "schema-2d"))]
pub(crate) fn finish_refresh(
    project_dir: &Path,
    status: ExitStatus,
    stdout: &[u8],
    mut interrupted: impl FnMut() -> bool,
) -> Result<ComponentSchemaCatalog, SchemaCacheError> {
    let catalog = validate_produced_schema(project_dir, status, stdout, &mut interrupted)?;
    publish_schema(project_dir, SCHEMA_CACHE_PATH, stdout, interrupted)?;
    Ok(catalog)
}

fn validate_produced_schema(
    project_dir: &Path,
    status: ExitStatus,
    stdout: &[u8],
    mut interrupted: impl FnMut() -> bool,
) -> Result<ComponentSchemaCatalog, SchemaCacheError> {
    if interrupted() {
        return Err(SchemaCacheError::Interrupted);
    }
    if !status.success() {
        return Err(SchemaCacheError::ProducerFailed(status));
    }
    let catalog = ComponentSchemaCatalog::from_json_bytes(stdout)?;
    let _ = scene_schema_refs(&catalog)?;
    match read_manifest_config(project_dir) {
        Ok(manifest) if !manifest.bitmasks.is_empty() => {
            manifest.validate_bitmasks(&scene_schemas(&catalog)?)?;
        }
        Ok(_) => {}
        Err(ProjectCheckError::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
        }
        Err(error) => return Err(error.into()),
    }
    if interrupted() {
        return Err(SchemaCacheError::Interrupted);
    }
    Ok(catalog)
}

fn publish_schema(
    project_dir: &Path,
    cache: &str,
    bytes: &[u8],
    mut interrupted: impl FnMut() -> bool,
) -> Result<(), SchemaCacheError> {
    let name = cache_filename(cache)?;
    let root = SafeDir::open_root(project_dir)?;
    let directory = root.ensure_nested_dir(ProjectWorkspaceLayout::SCHEMA_COMPONENTS)?;
    let mut staged = directory.stage_file(false)?;
    staged.file().write_all(bytes)?;
    staged.file().sync_all()?;
    if interrupted() {
        return Err(SchemaCacheError::Interrupted);
    }
    if !directory
        .is_same_directory(&root.open_nested_dir(ProjectWorkspaceLayout::SCHEMA_COMPONENTS)?)?
    {
        return Err(io::Error::other("Schema cache directory changed during publication").into());
    }
    staged.publish(name, true)?;
    directory.sync_entries()?;
    root.sync_entries()?;
    Ok(())
}

fn cache_filename(cache: &str) -> io::Result<&str> {
    cache
        .strip_prefix(ProjectWorkspaceLayout::SCHEMA_DIR_REL)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the Schema cache path must live under {}/",
                    ProjectWorkspaceLayout::SCHEMA_DIR_REL
                ),
            )
        })
}

fn open_cache(project_dir: &Path, cache: &str) -> io::Result<File> {
    let filename = cache_filename(cache)?;
    SafeDir::open_root(project_dir)?
        .open_nested_dir(ProjectWorkspaceLayout::SCHEMA_COMPONENTS)?
        .open_file(filename)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_reflect::Schema;
    use nara_render_data::RenderLayers;
    use std::fs;

    #[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
    #[test]
    fn camera_catalog_is_unique_across_pipeline_features() {
        let builtin = scene_schemas(&Default::default()).unwrap();
        let project = ComponentSchemaCatalog::from_components(builtin).unwrap();
        let merged = scene_schemas(&project).unwrap();
        for id in [
            "nara.Camera",
            "nara.CameraBrain",
            "nara.VirtualCamera",
            "nara.CameraFollow",
            "nara.CameraFraming",
            "nara.CameraShake",
            "nara.CameraConfiner",
            "nara.AtmosphereVolume",
            "nara.AtmosphereSettings",
            #[cfg(feature = "schema-3d")]
            "nara.CameraLens",
            #[cfg(feature = "schema-3d")]
            "nara.TelephotoRig",
        ] {
            assert_eq!(
                merged
                    .iter()
                    .filter(|schema| schema.id().as_str() == id)
                    .count(),
                1,
                "{id}"
            );
        }
    }

    #[test]
    fn publication_rejects_nested_paths_and_cleans_up_staging() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        assert!(
            publish_schema(
                project,
                ".nara/derived/schema/../outside",
                b"invalid",
                || false
            )
            .is_err()
        );
        assert!(publish_schema(project, ".nara/../outside", b"invalid", || false).is_err());
        assert!(!project.join("outside").exists());
        assert!(
            fs::read_dir(ProjectWorkspaceLayout::new(project).schema_dir())
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn publication_rejects_a_replaced_cache_directory() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let cache = ProjectWorkspaceLayout::new(project).schema_dir();
        let moved = project.join("moved");
        publish_schema(project, SCHEMA_CACHE_PATH, b"original", || false).unwrap();
        let result = publish_schema(project, SCHEMA_CACHE_PATH, b"updated", || {
            fs::rename(&cache, &moved).unwrap();
            fs::create_dir(&cache).unwrap();
            false
        });
        assert!(result.is_err());
        assert_eq!(
            fs::read(moved.join(ProjectWorkspaceLayout::AUTHORING_SCHEMA_FILE)).unwrap(),
            b"original"
        );
        assert!(fs::read_dir(cache).unwrap().next().is_none());
    }

    #[test]
    fn cook_reuses_normalized_builtins_and_rejects_conflicting_project_definitions() {
        let native = RenderLayers::type_schema().unwrap();
        let equal = ComponentSchemaCatalog::from_components([native.clone()]).unwrap();
        let combined = scene_schemas(&equal).unwrap();
        assert_eq!(
            combined
                .iter()
                .filter(|schema| schema.id() == native.id())
                .count(),
            1
        );
        let conflict = ComponentSchemaCatalog::from_components([
            native.with_group("Conflicting project group")
        ])
        .unwrap();
        let error = scene_schemas(&conflict).unwrap_err();
        assert!(error.to_string().contains("nara.RenderLayers"));
        assert!(
            error
                .to_string()
                .contains("does not match cook built-in schema"),
            "unexpected error: {error}"
        );

        // Exporting an engine built-in whose native type_schema() omits authoring_initial_value
        // must remain compatible with the enriched built-in catalog.
        let native_sprite = nara_scene::components::SpriteSource::type_schema().unwrap();
        assert!(native_sprite.authoring_initial_value().is_none());
        let project_sprite =
            ComponentSchemaCatalog::from_components([native_sprite.clone()]).unwrap();
        let merged = scene_schemas(&project_sprite).unwrap();
        let resolved = merged
            .iter()
            .find(|schema| schema.id() == native_sprite.id())
            .unwrap();
        assert!(resolved.authoring_initial_value().is_some());

        let conflicting_sprite = ComponentSchemaCatalog::from_components([
            native_sprite.with_group("Conflicting sprite group")
        ])
        .unwrap();
        assert!(scene_schemas(&conflicting_sprite).is_err());
    }
    #[cfg(all(feature = "schema-2d", unix))]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(all(feature = "schema-2d", windows))]
    use std::os::windows::process::ExitStatusExt as _;

    #[test]
    fn untrusted_schema_refresh_stops_before_building() {
        let temp = tempfile::tempdir().unwrap();
        let request = BuildRequest::new(temp.path(), "my-game", SCHEMA_BINARY);
        let error = refresh_schema(&request, ProjectTrust::Untrusted, |_| {
            panic!("the build must not start")
        })
        .unwrap_err();
        assert!(matches!(error, SchemaCacheError::UntrustedProject));
        assert!(read_schema_cache(temp.path()).unwrap().is_none());
    }

    #[test]
    fn a_schema_request_cannot_select_a_manifest_outside_the_trusted_root() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let outside_manifest = temp.path().join("Cargo.toml");
        fs::create_dir(&project).unwrap();
        fs::write(&outside_manifest, "").unwrap();
        let request = BuildRequest {
            manifest_path: &outside_manifest,
            ..BuildRequest::new(&project, "my-game", SCHEMA_BINARY)
        };
        let error = refresh_schema(&request, ProjectTrust::Trusted, |_| {
            panic!("the build must not start")
        })
        .unwrap_err();
        assert!(matches!(
            error,
            SchemaCacheError::Build(BuildError::ManifestOutsideProject)
        ));
    }

    #[cfg(feature = "schema-2d")]
    #[test]
    fn only_successful_valid_producer_output_replaces_the_schema_cache() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache_path = nara_core::vfs::join_native_path(root, SCHEMA_CACHE_PATH);
        let success = ExitStatus::from_raw(0);
        let failure = ExitStatus::from_raw(256);
        let catalog = ComponentSchemaCatalog::default();
        let json = catalog.to_json_string().unwrap();

        assert_eq!(read_schema_cache(root).unwrap(), None);
        assert_eq!(
            finish_refresh(root, success, json.as_bytes(), || false).unwrap(),
            catalog
        );
        assert_eq!(read_schema_cache(root).unwrap(), Some(catalog));

        assert!(matches!(
            finish_refresh(root, failure, json.as_bytes(), || false),
            Err(SchemaCacheError::ProducerFailed(_))
        ));
        assert!(matches!(
            finish_refresh(root, success, b"{}", || false),
            Err(SchemaCacheError::InvalidCatalog(_))
        ));
        let mut cancelled = false;
        let replacement = format!("{json}\r\n");
        assert!(matches!(
            finish_refresh(root, success, replacement.as_bytes(), || {
                let previous = cancelled;
                cancelled = true;
                previous
            }),
            Err(SchemaCacheError::Interrupted)
        ));
        assert_eq!(fs::read_to_string(&cache_path).unwrap(), json);

        fs::write(root.join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[bitmasks.collision_layers]\n32 = 'Out of range'\n").unwrap();
        assert!(matches!(
            finish_refresh(root, success, replacement.as_bytes(), || false),
            Err(SchemaCacheError::BitmaskLabels(BitmaskLabelError {
                bit: 32,
                width: 32,
                ..
            }))
        ));
        assert_eq!(fs::read_to_string(&cache_path).unwrap(), json);

        fs::write(root.join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[bitmasks.collision_layers]\n31 = 'Valid'\n").unwrap();
        finish_refresh(root, success, replacement.as_bytes(), || false).unwrap();
        assert_eq!(fs::read(cache_path).unwrap(), replacement.as_bytes());
    }

    #[cfg(all(feature = "schema-2d", not(feature = "schema-3d")))]
    #[test]
    fn schema_2d_rejects_builtin_3d_link_validated_components_on_cold_and_warm_cache() {
        use nara_reflect::{ComponentSchemaVersion, ComponentTypeId};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let schema = ComponentSchema::new(
            ComponentTypeId::new("nara.CloudWeatherMap3d"),
            "CloudWeatherMap3d",
            ComponentSchemaVersion(1),
        );
        let catalog = ComponentSchemaCatalog::from_components([schema]).unwrap();
        let json = catalog.to_json_string().unwrap();

        // Warm cache path: scene_schema_refs must reject built-in 3D link-validated IDs.
        let warm_err = scene_schema_refs(&catalog).unwrap_err();
        assert!(warm_err.to_string().contains("schema-3d"), "{warm_err}");
        assert!(
            warm_err.to_string().contains("nara.CloudWeatherMap3d"),
            "{warm_err}"
        );

        // Cold refresh path: finish_refresh must reject before writing schema_cache.json.
        let success = ExitStatus::from_raw(0);
        let cold_err = finish_refresh(root, success, json.as_bytes(), || false).unwrap_err();
        assert!(
            matches!(cold_err, SchemaCacheError::Schema(ref e) if e.to_string().contains("schema-3d")),
            "{cold_err}"
        );
        assert!(read_schema_cache(root).unwrap().is_none());
    }
}
