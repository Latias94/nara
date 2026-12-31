use std::{collections::BTreeSet, io, path::Path};

use nara_asset::cook::hash;
use nara_core::{ProjectWorkspaceLayout, fs::SafeDir};
use nara_manifest::ProjectDelivery;
use nara_reflect::ComponentSchemaCatalog;

use super::{
    CookPolicy, DeliveryError, ExportPlan, ExportTarget, SchemaPublication,
    assets::{self, Cooker},
    check_stop,
};
use crate::{
    cargo::{BuildEvent, BuildRequest},
    process::ProjectTrust,
    project::{AuthoringSession, CargoPackage, ProjectCheckError},
    schema::{
        SCHEMA_BINARY, SCHEMA_CACHE_PATH, produce_schema, read_at, read_schema_cache, scene_schemas,
    },
};

pub(super) fn prepare(
    session: &AuthoringSession,
    export: Option<&ExportPlan>,
    mut policy: CookPolicy,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<Cooker, DeliveryError> {
    let manifest = session.manifest();
    let project = session.project();
    check_stop(stop)?;
    let profile = super::delivery_profile(manifest)?;
    // One-off capture uses the local host configuration.
    let (target, features, tags) = if let Some(plan) = export {
        policy.limits = plan.limits(policy.limits);
        // Discovery is a Cook operation, but only local authoring features may seed the shared catalog.
        if matches!(
            policy.schema_publication,
            SchemaPublication::DeliveryAndAuthoring
        ) && (plan.target != ExportTarget::Host
            || !plan.profile.feature_tags.is_empty()
            || plan.profile.features.iter().collect::<BTreeSet<_>>()
                != profile.features.iter().collect::<BTreeSet<_>>())
        {
            policy.schema_publication = SchemaPublication::Delivery;
        }
        (
            plan.target,
            &plan.profile.features,
            plan.profile.feature_tags.as_slice(),
        )
    } else {
        (ExportTarget::Host, &profile.features, &[][..])
    };
    let project_schemas = if profile_uses_project_schemas(profile) {
        load_schemas(project, features, tags, target, &policy, stop, emit)?
    } else {
        ComponentSchemaCatalog::default()
    };
    if !manifest.bitmasks.is_empty() {
        manifest.validate_bitmasks(&scene_schemas(&project_schemas)?)?;
    }
    Cooker::open(session, export, policy, project_schemas)
}

fn profile_uses_project_schemas(profile: &ProjectDelivery) -> bool {
    !profile.scenes.is_empty() || !profile.assets.is_empty() || !profile.boot_assets.is_empty()
}

pub(super) fn active_cook_schema_fingerprint(
    project: &Path,
    delivery: &ProjectDelivery,
    plan: &ExportPlan,
) -> Result<nara_reflect::CatalogFingerprint, DeliveryError> {
    let mut schemas = ComponentSchemaCatalog::default();
    if profile_uses_project_schemas(delivery) {
        schemas = load_schemas(
            project,
            &plan.profile.features,
            &plan.profile.feature_tags,
            plan.target,
            &ProjectTrust::Untrusted.into(),
            &mut || false,
            &mut |_| {},
        )?;
    }
    Ok(ComponentSchemaCatalog::from_components(scene_schemas(&schemas)?)?.fingerprint())
}

pub(super) fn load_schemas(
    project: &Path,
    selected_features: &[String],
    tags: &[String],
    target: ExportTarget,
    policy: &CookPolicy,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<ComponentSchemaCatalog, DeliveryError> {
    let trusted = policy.trust == ProjectTrust::Trusted;
    let fallback = || match target {
        ExportTarget::Host => Ok(read_schema_cache(project)?.unwrap_or_default()),
        #[cfg(feature = "web-export")]
        ExportTarget::Web => Ok(ComponentSchemaCatalog::default()),
    };
    let package = match CargoPackage::read(project) {
        Ok(package) => package,
        Err(ProjectCheckError::Read { source, .. })
            if !trusted && source.kind() == io::ErrorKind::NotFound =>
        {
            return fallback();
        }
        Err(error) => return Err(error.into()),
    };
    let game = package.default_binary();
    let mut features = build_features(&package, game, selected_features);
    features.extend(
        package
            .required_features(SCHEMA_BINARY)
            .iter()
            .map(String::as_str),
    );
    features.sort_unstable();
    features.dedup();
    // Feature tags affect release identity even when Cargo features coincide.
    let cache = || {
        let tags = tags
            .iter()
            .map(|tag| format!("#tag:{tag}"))
            .collect::<Vec<_>>();
        let mut keys = features.clone();
        keys.extend(tags.iter().map(String::as_str));
        schema_cache_path(target, package.name(), game, &keys)
    };
    if trusted && package.has_binary(project, SCHEMA_BINARY) {
        let artifacts = tempfile::tempdir()?;
        // Run nara_schema on the host with the delivery target's features.
        let request = BuildRequest {
            features: &features,
            lockfile: policy.lockfile,
            release: true,
            no_default_features: true,
            artifact_directory: Some(artifacts.path()),
            ..BuildRequest::new(project, package.name(), SCHEMA_BINARY)
        };
        let produced = produce_schema(&request, policy.trust, &mut *stop, emit)?;
        match policy.schema_publication {
            SchemaPublication::None => {}
            SchemaPublication::Delivery => produced.publish(&cache(), stop)?,
            SchemaPublication::DeliveryAndAuthoring => {
                produced.publish(&cache(), &mut *stop)?;
                // Seed authoring schema cache if absent so fresh projects/MCP cook expose schemas,
                // without overwriting an existing dev-feature authoring cache with release-only types.
                let directory = SafeDir::open_root(project)?
                    .open_nested_dir(ProjectWorkspaceLayout::SCHEMA_COMPONENTS)?;
                match directory.file_entry(ProjectWorkspaceLayout::AUTHORING_SCHEMA_FILE) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        produced.publish(SCHEMA_CACHE_PATH, stop)?;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        return Ok(produced.catalog);
    }
    // The release catalog describes this delivery profile even after an authoring refresh.
    if let Some(catalog) = read_at(project, &cache())? {
        return Ok(catalog);
    }
    fallback()
}

pub(super) fn schema_cache_path(
    target: ExportTarget,
    package: &str,
    game: &str,
    features: &[&str],
) -> String {
    let mut digest = hash::Hasher::new();
    digest.update(b"nara.delivery.schema.release.v1\0");
    let host = assets::host_platform();
    let platform = target.platform();
    for piece in [host.as_str(), platform.as_str(), package, game]
        .into_iter()
        .chain(features.iter().copied().collect::<BTreeSet<_>>())
    {
        digest.update(&(piece.len() as u64).to_le_bytes());
        digest.update(piece.as_bytes());
    }
    ProjectWorkspaceLayout::delivery_schema_rel(&digest.finalize().to_hex())
}

pub(super) fn build_features<'a>(
    package: &'a CargoPackage,
    binary: &str,
    extra: &'a [String],
) -> Vec<&'a str> {
    let mut features: Vec<_> = package
        .required_features(binary)
        .iter()
        .chain(extra)
        .map(String::as_str)
        .collect();
    features.sort_unstable();
    features.dedup();
    features
}

#[cfg(unix)]
#[test]
fn a_dangling_cargo_manifest_is_not_a_source_only_project() {
    let root = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("missing", root.path().join("Cargo.toml")).unwrap();
    let result = load_schemas(
        root.path(),
        &[],
        &[],
        ExportTarget::Host,
        &ProjectTrust::Untrusted.into(),
        &mut || false,
        &mut |_| panic!("unexpected build"),
    );
    assert!(matches!(
        result,
        Err(DeliveryError::Project(ProjectCheckError::Read { .. }))
    ));
}
