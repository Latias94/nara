//! Stages spatial and camera source rewrites from a project's authored asset inventory.
mod camera;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs, io,
    path::{Path, PathBuf},
};

use nara_animation::{
    MAX_PROPERTY_ANIMATION_SOURCE_BYTES, PropertyAnimationClip,
    graph::{AnimationGraphSource, MAX_ANIMATION_GRAPH_SOURCE_BYTES},
    timeline::{MAX_TIMELINE_SOURCE_BYTES, TimelineSource, TimelineTarget, TimelineTrack},
};
use nara_asset::{
    ANIMATION_GRAPH_IMPORTER, AssetProductRef, AssetScanError, AssetSourcePath, PREFAB_IMPORTER,
    PROPERTY_ANIMATION_IMPORTER, SCENE_IMPORTER, SuffixClassification, TIMELINE_IMPORTER,
    classify_authoring_suffix,
};
use nara_core::{AssetId, EntityUuid, vfs::to_slash_path};
use nara_reflect::{ComponentFieldPath, ComponentSchemaCatalog, ComponentTypeId, Schema};
use nara_scene::{
    authoring::{
        MigrationDocumentSet, SceneDocument, migrate_spatial_sources,
        prefab::{ExpandedScene, expand_prefabs_for_editor, resolve_prefab_variant_chain},
        spatial_track_destinations,
    },
    components::AnimationSource,
    spatial::RenderOrder2d,
};

use crate::{
    diagnostics::Diagnostic,
    process::private_tempdir_in,
    project::AuthoringSession,
    schema::read_schema_cache,
    source::{
        IndexedAsset, InspectError, Inspection, inspection_catalog_with_cache, read_scene_document,
    },
};

/// Stages changed scene, prefab, and property animation sources at their project-relative paths
/// in a new directory outside the asset scan. Graphs are preflighted against the original clips.
/// Supply source UUIDs for painter depth bindings made in game code. Source bindings are inferred.
pub fn stage_spatial_migration(
    project: &Path,
    output: &Path,
    depth_targets: &BTreeSet<EntityUuid>,
) -> Result<Vec<String>, InspectError> {
    stage(project, output, Some(depth_targets)).map(|report| report.files)
}

#[derive(Debug)]
pub struct MigrationReport {
    pub files: Vec<String>,
    pub unchanged: usize,
}

/// Stage unified camera sources outside the scanned tree without modifying the project.
pub fn stage_camera_migration(
    project: &Path,
    output: &Path,
) -> Result<MigrationReport, InspectError> {
    stage(project, output, None)
}

fn stage(
    project: &Path,
    output: &Path,
    depth_targets: Option<&BTreeSet<EntityUuid>>,
) -> Result<MigrationReport, InspectError> {
    let session =
        AuthoringSession::open_source_only(project).map_err(|error| Diagnostic::from(&error))?;
    let index = session.inspect()?;
    for error in &index.scan_report().errors {
        if blocks_migration(error) {
            return Err(Diagnostic::from(error).into());
        }
    }
    let staged = plan(&index, session.project(), depth_targets)?;
    let scope = if depth_targets.is_none() {
        "camera"
    } else {
        "spatial"
    };
    let failure = |action: &str, error: io::Error| {
        Diagnostic::error(
            &format!("nara.{scope}.migration_{action}"),
            scope,
            error.to_string(),
        )
        .at_path(output.to_string_lossy())
    };
    let output = staging_path(&index, project, output, &staged, depth_targets.is_none())
        .map_err(|e| failure("output", e))?;
    if !staged.is_empty() {
        publish(&output, &staged).map_err(|e| failure("write", e))?;
    }
    let total = index
        .scan_report()
        .database
        .records()
        .filter_map(IndexedAsset::new)
        .filter(|a| migration_importer(a.meta().importer()))
        .count();
    Ok(MigrationReport {
        unchanged: total - staged.len(),
        files: staged.into_keys().collect(),
    })
}

fn migration_importer(importer: &str) -> bool {
    matches!(
        importer,
        SCENE_IMPORTER
            | PREFAB_IMPORTER
            | PROPERTY_ANIMATION_IMPORTER
            | ANIMATION_GRAPH_IMPORTER
            | TIMELINE_IMPORTER
    )
}

fn blocks_migration(error: &AssetScanError) -> bool {
    let could_be_source = |sidecar: &str| {
        !sidecar.strip_suffix(".meta").is_some_and(|path| {
            AssetSourcePath::new(path).is_ok_and(|path| {
                matches!(classify_authoring_suffix(&path),
                    Some(SuffixClassification::Importer { importer, .. }) if !migration_importer(importer))
            })
        })
    };
    match error {
        AssetScanError::MissingSidecar { path }
        | AssetScanError::AmbiguousImporter { path, .. }
        | AssetScanError::UnsupportedDiscovery { path, .. } => {
            matches!(classify_authoring_suffix(path),
                Some(SuffixClassification::Importer { importer, .. }) if migration_importer(importer))
        }
        AssetScanError::OrphanSidecar { path } => could_be_source(path.as_str()),
        AssetScanError::InvalidSidecar { path, .. } => could_be_source(path.as_str()),
        AssetScanError::Io {
            operation: "read asset sidecar",
            path,
            ..
        } => path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(could_be_source),
        // The inventory may have omitted an entire directory or excluded a conflicting record.
        _ => true,
    }
}

fn plan(
    index: &Inspection,
    project: &Path,
    depth_targets: Option<&BTreeSet<EntityUuid>>,
) -> Result<BTreeMap<String, String>, InspectError> {
    let locate = |asset: IndexedAsset<'_>, message: String| -> InspectError {
        if depth_targets.is_some() {
            at_asset(asset, message)
        } else {
            asset
                .locate(camera::error(format!("{}: {message}", asset.path())))
                .into()
        }
    };
    let cache = read_schema_cache(project).map_err(|error| Diagnostic::from(&error))?;
    let catalog = inspection_catalog_with_cache(cache.as_ref())?;
    let source = index.source();
    let mut original = MigrationDocumentSet::default();
    let mut scene_files = Vec::new();
    let mut prefab_files = BTreeMap::new();
    let mut clips = BTreeMap::new();
    let mut clip_files = BTreeMap::new();
    let mut graphs = Vec::new();
    let mut timelines = Vec::new();
    for asset in index
        .scan_report()
        .database
        .records()
        .filter_map(IndexedAsset::new)
    {
        let read = |limit| {
            let bytes = asset
                .read(&source, limit)
                .map_err(|error| locate(asset, error.to_string()))?;
            String::from_utf8(bytes).map_err(|error| locate(asset, error.to_string()))
        };
        match asset.meta().importer() {
            SCENE_IMPORTER => {
                original
                    .documents
                    .push(read_scene_document(index, asset, &catalog)?);
                scene_files.push(asset);
            }
            PREFAB_IMPORTER => {
                original
                    .prefabs
                    .insert(asset.id(), read_scene_document(index, asset, &catalog)?);
                prefab_files.insert(asset.id(), asset);
            }
            PROPERTY_ANIMATION_IMPORTER => {
                let clip = PropertyAnimationClip::from_ron(&read(
                    MAX_PROPERTY_ANIMATION_SOURCE_BYTES as u64,
                )?)
                .map_err(|error| locate(asset, error.to_string()))?;
                let key = AssetProductRef::primary(asset.id());
                clips.insert(key, clip);
                clip_files.insert(key, asset);
            }
            ANIMATION_GRAPH_IMPORTER => {
                let graph =
                    AnimationGraphSource::from_ron(&read(MAX_ANIMATION_GRAPH_SOURCE_BYTES as u64)?)
                        .map_err(|error| locate(asset, error.to_string()))?;
                graphs.push((asset, graph));
            }
            TIMELINE_IMPORTER => {
                let timeline = TimelineSource::from_ron(&read(MAX_TIMELINE_SOURCE_BYTES as u64)?)
                    .map_err(|error| locate(asset, error.to_string()))?;
                timelines.push((asset, timeline));
            }
            _ => {}
        }
    }

    let mut migrated = original.clone();
    let mut staged = BTreeMap::new();
    if let Some(depth_targets) = depth_targets {
        let changed_clips: Vec<_> = clips
            .iter()
            .filter(|(_, clip)| {
                clip.tracks()
                    .iter()
                    .any(|track| is_spatial_track(&track.component, &track.path))
            })
            .collect();
        for (asset, graph) in graphs {
            if !changed_clips.is_empty() {
                graph
                    .validate_spatial_migration(&clips)
                    .map_err(|error| locate(asset, error.to_string()))?;
            }
        }
        migrate_documents(
            &mut migrated,
            &catalog,
            depth_targets,
            clips.iter().map(|(id, clip)| (clip_files[id], clip)),
            &timelines,
        )?;
        for (&key, clip) in changed_clips {
            let asset = clip_files[&key];
            let migrated = clip
                .migrate_spatial_tracks()
                .and_then(|clip| clip.to_ron())
                .map_err(|error| locate(asset, error.to_string()))?;
            staged.insert(asset.path().to_owned(), migrated);
        }
    } else {
        nara_scene::authoring::migrate_camera_sources(&mut migrated, &catalog).map_err(|e| {
            // The scene migrator reports document IDs. Sidecar asset IDs may differ.
            let mut diagnostic = camera::error(e.to_string());
            let mut documents = original.documents.iter().zip(&scene_files).chain(
                original
                    .prefabs
                    .iter()
                    .map(|(id, doc)| (doc, &prefab_files[id])),
            );
            if let Some((_, asset)) = documents.find(|(doc, asset)| {
                e.location.starts_with(&doc.id.to_string())
                    || e.location.starts_with(&asset.id().to_string())
            }) {
                diagnostic = asset.locate(diagnostic);
            }
            diagnostic
        })?;
        let bindings = std::cell::OnceCell::new();
        let resolve = |asset| {
            bindings
                .get_or_init(|| {
                    camera::Bindings::new(&original, &catalog).and_then(|before| {
                        camera::Bindings::new(&migrated, &catalog).map(|after| (before, after))
                    })
                })
                .as_ref()
                .map_err(|e| locate(asset, e.clone()))
        };
        for (key, clip) in &clips {
            if !clip
                .tracks()
                .iter()
                .any(|track| camera::retired(&track.component, &track.path))
            {
                continue;
            }
            let asset = clip_files[key];
            let (targets, after) = resolve(asset)?;
            for (graph_asset, graph) in &graphs {
                if graph.clip_dependencies().contains(key) {
                    return Err(locate(
                        *graph_asset,
                        format!(
                            "cannot establish runtime animation owner for migrated clip {}",
                            asset.path()
                        ),
                    ));
                }
            }
            let updated = clip
                .migrate_camera_tracks_with_bindings(|child| targets.clip(asset.id(), child))
                .map_err(|e| locate(asset, e.to_string()))?;
            targets
                .validate_clip(after, asset.id(), clip, &updated, &catalog)
                .map_err(|e| locate(asset, e))?;
            staged.insert(
                asset.path().to_owned(),
                updated.to_ron().map_err(|e| locate(asset, e.to_string()))?,
            );
        }
        for (asset, timeline) in timelines {
            if !has_retired_timeline_tracks(&timeline.tracks).map_err(|e| locate(asset, e))? {
                continue;
            }
            let (targets, after) = resolve(asset)?;
            let updated = timeline
                .clone()
                .migrate_camera_tracks_with_bindings(|target| targets.timeline(target))
                .map_err(|e| locate(asset, e.to_string()))?;
            after
                .validate_timeline(&timeline, &updated, &catalog)
                .map_err(|e| locate(asset, e))?;
            staged.insert(
                asset.path().to_owned(),
                camera::timeline_text(&updated).map_err(|e| locate(asset, e))?,
            );
        }
    }
    let scenes = migrated
        .documents
        .iter()
        .zip(&original.documents)
        .zip(scene_files);
    let prefabs = migrated
        .prefabs
        .iter()
        .map(|(id, doc)| ((doc, &original.prefabs[id]), prefab_files[id]));
    for ((document, before), asset) in scenes.chain(prefabs) {
        if document != before {
            let text = document
                .to_ron_for_path(Path::new(asset.path()), catalog.components())
                .map_err(|error| locate(asset, error.to_string()))?;
            staged.insert(asset.path().to_owned(), text);
        }
    }
    Ok(staged)
}

fn migrate_documents<'a>(
    sources: &mut MigrationDocumentSet,
    catalog: &ComponentSchemaCatalog,
    manual: &BTreeSet<EntityUuid>,
    clips: impl Iterator<Item = (IndexedAsset<'a>, &'a PropertyAnimationClip)>,
    timelines: &[(IndexedAsset<'_>, TimelineSource)],
) -> Result<(), InspectError> {
    let known: BTreeSet<_> = sources
        .documents
        .iter()
        .chain(sources.prefabs.values())
        .flat_map(|document| {
            document.entities.iter().chain(
                document
                    .variant
                    .iter()
                    .flat_map(|variant| &variant.added_children),
            )
        })
        .map(|row| row.id)
        .collect();
    if let Some(target) = manual.difference(&known).next() {
        return Err(migration_error(format!(
            "--depth-target {target} does not match a scene, prefab, or variant source entity"
        ))
        .into());
    }
    let mut targets = manual.clone();
    let mut depth_clips = BTreeMap::new();
    for (asset, clip) in clips {
        let mut bindings = DepthClip {
            asset,
            targets: BTreeSet::new(),
            legacy_owner: false,
        };
        for track in clip.tracks() {
            if !is_depth_track(&track.component, &track.path) {
                continue;
            }
            bindings.targets.insert(track.target_child);
            bindings.legacy_owner |=
                track.target_child.is_none() && is_spatial_track(&track.component, &track.path);
        }
        if !bindings.targets.is_empty() {
            depth_clips.insert(asset.id(), bindings);
        }
    }
    for (asset, timeline) in timelines {
        for track in timeline_properties(&timeline.tracks) {
            let (target, component, path) = track.map_err(|error| at_asset(*asset, error))?;
            if is_depth_track(&component, &path)
                && let TimelineTarget::EntityUuid(uuid) = target
            {
                if !known.contains(uuid) {
                    return Err(missing_depth_target(*asset, *uuid));
                }
                targets.insert(*uuid);
            }
            if is_spatial_track(&component, &path) {
                return Err(at_asset(
                    *asset,
                    format!(
                        "Migrate timeline track {component}.{path} for {target:?} with TimelineSource::migrate_spatial_tracks before staging project sources."
                    ),
                ));
            }
        }
    }
    // Resolve AnimationSource after the documents' legacy variant and mount overrides can decode.
    let migrate = |sources: &mut MigrationDocumentSet,
                   targets: &BTreeSet<EntityUuid>|
     -> Result<(), InspectError> {
        migrate_spatial_sources(sources, catalog, targets)
            .map_err(|error| migration_error(error.to_string()).into())
    };
    migrate(sources, &targets)?;
    if !depth_clips.is_empty() {
        let authored = animation_depth_targets(sources, catalog, &depth_clips, &known, manual)?;
        if !authored.is_subset(&targets) {
            targets.extend(authored);
            migrate(sources, &targets)?;
        }
    }
    Ok(())
}

struct DepthClip<'a> {
    asset: IndexedAsset<'a>,
    targets: BTreeSet<Option<EntityUuid>>,
    legacy_owner: bool,
}

fn animation_depth_targets(
    sources: &MigrationDocumentSet,
    catalog: &ComponentSchemaCatalog,
    clips: &BTreeMap<AssetId, DepthClip<'_>>,
    known: &BTreeSet<EntityUuid>,
    manual: &BTreeSet<EntityUuid>,
) -> Result<BTreeSet<EntityUuid>, InspectError> {
    let mut targets = BTreeSet::new();
    let mut bound = BTreeSet::new();
    let load = |id| {
        sources
            .prefabs
            .get(&id)
            .cloned()
            .ok_or("missing prefab source")
    };
    let mut collect = |document: &SceneDocument, is_prefab: bool| {
        let expanded = expand_prefabs_for_editor(document, catalog, load)
            .map_err(|error| migration_error(format!("document {}: {error}", document.id)))?;
        collect_animation_targets(&expanded, is_prefab, clips, &mut bound, &mut targets)
    };
    for document in &sources.documents {
        collect(document, false)?;
    }
    for (&id, document) in &sources.prefabs {
        let resolved = resolve_prefab_variant_chain(id, document, catalog, load)
            .map_err(|error| migration_error(format!("prefab {id}: {error}")))?;
        collect(&resolved, true)?;
    }
    for (&id, clip) in clips {
        for &target in &clip.targets {
            if bound.contains(&(id, target)) {
                continue;
            }
            if let Some(uuid) = target {
                if !known.contains(&uuid) {
                    return Err(missing_depth_target(clip.asset, uuid));
                }
                targets.insert(uuid);
            } else if clip.legacy_owner && manual.is_empty() {
                return Err(at_asset(
                    clip.asset,
                    "Supply --depth-target for the entities playing this clip's legacy painter depth track.",
                ));
            }
        }
    }
    Ok(targets)
}

fn collect_animation_targets(
    scene: &ExpandedScene,
    is_prefab: bool,
    clips: &BTreeMap<AssetId, DepthClip<'_>>,
    bound: &mut BTreeSet<(AssetId, Option<EntityUuid>)>,
    targets: &mut BTreeSet<EntityUuid>,
) -> Result<(), InspectError> {
    let entities = &scene.document.entities;
    for row in entities {
        let animation = row.typed::<AnimationSource>().map_err(|error| {
            migration_error(format!(
                "document {}, entity {}: {error}",
                scene.document.id, row.id
            ))
        })?;
        let Some((id, clip)) = animation.and_then(|animation| clips.get_key_value(&animation.clip))
        else {
            continue;
        };
        for &authored in &clip.targets {
            let target = authored.map_or(row.id, |target| {
                scene.document.animation_targets.resolve(row.id, target)
            });
            if entities
                .binary_search_by_key(&target, |row| row.id)
                .is_err()
            {
                // A prefab on its own can omit a target supplied by the mounting scene.
                if is_prefab {
                    continue;
                }
                return Err(at_asset(
                    clip.asset,
                    format!(
                        "painter depth track targets {}, which is missing for animation owner {} in scene {}",
                        authored.unwrap_or(target),
                        row.id,
                        scene.document.id,
                    ),
                ));
            }
            let source = scene
                .provenance
                .get(&target)
                .and_then(|origin| origin.child_path.last().copied())
                .unwrap_or(target);
            targets.insert(source);
            bound.insert((*id, authored));
        }
    }
    Ok(())
}

fn missing_depth_target(asset: IndexedAsset<'_>, target: EntityUuid) -> InspectError {
    at_asset(
        asset,
        format!(
            "painter depth track targets {target}, which is missing from the project's source entities"
        ),
    )
}

fn is_depth_track(component: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    let depth = ComponentFieldPath::from_fields(["sub_order"]);
    spatial_track_destinations(component, path)
        .into_iter()
        .any(|(component, path)| component.as_str() == RenderOrder2d::COMPONENT_ID && path == depth)
}

pub(crate) fn is_retired_track(component: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    is_spatial_track(component, path) || camera::retired(component, path)
}

fn is_spatial_track(component: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    spatial_track_destinations(component, path)
        .iter()
        .any(|(destination, _)| destination != component)
}

pub(crate) fn has_retired_timeline_tracks(tracks: &[TimelineTrack]) -> Result<bool, String> {
    for track in timeline_properties(tracks) {
        let (_, component, path) = track?;
        if is_retired_track(&component, &path) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn timeline_properties(
    tracks: &[TimelineTrack],
) -> impl Iterator<Item = Result<(&TimelineTarget, ComponentTypeId, ComponentFieldPath), String>> {
    tracks.iter().filter_map(|track| {
        let TimelineTrack::Property {
            target,
            component_type,
            field_path,
            ..
        } = track
        else {
            return None;
        };
        Some((|| {
            let component = ComponentTypeId::try_new(component_type.as_str())
                .map_err(|error| error.to_string())?;
            let path = field_path
                .parse::<ComponentFieldPath>()
                .map_err(|error| error.to_string())?;
            Ok((target, component, path))
        })())
    })
}

fn migration_error(message: impl Into<String>) -> Diagnostic {
    Diagnostic::error("nara.spatial.migration", "spatial", message)
}

fn at_asset(asset: IndexedAsset<'_>, message: impl Display) -> InspectError {
    asset.locate(migration_error(message.to_string())).into()
}

fn staging_path(
    index: &Inspection,
    project_path: &Path,
    output: &Path,
    files: &BTreeMap<String, String>,
    require_new: bool,
) -> io::Result<PathBuf> {
    use nara_core::{
        fs::{CanonicalPath, SafeDir},
        vfs::{reject_link_components, reject_link_components_under},
    };

    let name = output.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a new staging directory",
        )
    })?;
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let project = CanonicalPath::resolve_existing(index.directory().root())?;

    // Check link traversal beneath the trusted project root without flagging trusted
    // OS ancestors (e.g. macOS `/var`, `/tmp`, `/etc` or a symlinked workspace mount).
    let abs_parent = std::path::absolute(parent)?;
    let abs_project = std::path::absolute(project_path)?;
    if path_stays_under(&abs_project, &abs_parent) {
        reject_link_components_under(&abs_project, &abs_parent)?;
    } else if path_stays_under(project.as_path(), &abs_parent) {
        reject_link_components_under(project.as_path(), &abs_parent)?;
    } else {
        reject_link_components(&abs_parent)?;
    }

    let _parent_dir = SafeDir::open_canonical_root(parent)?;
    let output = CanonicalPath::resolve_existing(parent)?.join_portable(name);
    let output_is_link = match nara_core::fs::is_link_at(&output) {
        Ok(link) => link,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    if require_new && (output.try_exists()? || output_is_link) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "migration output already exists",
        ));
    }
    if output_is_link {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output path traverses a link",
        ));
    }
    let asset_root =
        CanonicalPath::resolve_existing(&project.join_portable(index.asset_root().as_str()))?;
    let resolved = CanonicalPath::resolve(&output)?;
    let inside = asset_root.contains(&resolved);
    if require_new && inside {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "camera staging directory is inside the scanned asset root",
        ));
    }
    if !inside {
        return Ok(output);
    }
    let relative = to_slash_path(resolved.strip_prefix(&project).map_err(io::Error::other)?);
    let ignores = &index.scan_report().ignore_rules;
    let ignored = ignores.matches(&relative, true)
        && (!ignores.has_exceptions()
            || files
                .keys()
                .all(|path| ignores.matches(&format!("{relative}/{path}"), false)));
    if ignored {
        return Ok(output);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "staging directory is inside the scanned asset root '{}'. Choose a location outside that root or explicitly ignore the directory.",
            index.asset_root(),
        ),
    ))
}

fn path_stays_under(base: &Path, target: &Path) -> bool {
    use std::path::Component;

    let base_norm = nara_core::vfs::strip_verbatim_prefix(base);
    let target_norm = nara_core::vfs::strip_verbatim_prefix(target);
    let mut base_components = base_norm.components();
    let mut target_components = target_norm.components();
    for expected in &mut base_components {
        let Some(actual) = target_components.next() else {
            return false;
        };
        #[cfg(windows)]
        let same = expected
            .as_os_str()
            .eq_ignore_ascii_case(actual.as_os_str());
        #[cfg(not(windows))]
        let same = expected == actual;
        if !same {
            return false;
        }
    }
    let mut depth = 0usize;
    for component in target_components {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            Component::Prefix(_) | Component::RootDir => return false,
        }
    }
    true
}

fn publish(output: &Path, files: &BTreeMap<String, String>) -> io::Result<()> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = private_tempdir_in(parent, ".nara-spatial-")?;
    for (path, contents) in files {
        let relative = Path::new(path);
        let parent = relative.parent().unwrap_or(Path::new(""));
        fs::create_dir_all(directory.path().join(parent))?;
        fs::write(directory.path().join(relative), contents)?;
    }
    nara_core::fs::publish_dir_noreplace(directory.path(), output)?;
    let _ = directory.keep();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&status.stdout),
                String::from_utf8_lossy(&status.stderr)
            );
        }
    }

    #[test]
    fn staging_path_allows_trusted_ancestor_link_but_rejects_project_interior_link() {
        let sandbox = tempfile::tempdir().unwrap();
        let real_mount = sandbox.path().join("real_mount");
        let real_project = real_mount.join("proj");
        fs::create_dir_all(real_project.join("assets")).unwrap();
        fs::create_dir_all(real_project.join("real_sub")).unwrap();
        fs::write(
            real_project.join("nara.toml"),
            "[project]\nname = 'StagingLinkTest'\nversion = '0.1.0'\n",
        )
        .unwrap();

        // Simulate macOS `/var/folders` or a symlinked workspace mount above the project root.
        let linked_mount = sandbox.path().join("linked_mount");
        create_dir_link(&real_mount, &linked_mount);
        let linked_project = linked_mount.join("proj");

        // Clean output beneath the linked project root must succeed.
        let report =
            stage_camera_migration(&linked_project, &linked_project.join("converted")).unwrap();
        assert!(report.files.is_empty());

        // An interior link beneath the project root must still be rejected.
        create_dir_link(
            &real_project.join("real_sub"),
            &real_project.join("bad_link"),
        );
        assert!(
            stage_camera_migration(&linked_project, &linked_project.join("bad_link/converted"))
                .is_err()
        );
        assert!(!real_project.join("real_sub/converted").exists());
    }
}
