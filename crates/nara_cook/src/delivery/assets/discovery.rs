//! Targeted sidecar creation for dropped sprites and maps. General discovery belongs
//! to check --fix. Inspection and capture must remain read-only.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
};

use nara_asset::{
    AssetImporter, AssetPathScope, AssetScanError, AssetScanReport, AssetSourcePath,
    IMAGE_IMPORTER, source::SourceDirectory,
};
use nara_core::{identity::try_uuid_v7, vfs::read_bounded};

use super::DeliveryError;
use crate::{import_2d::cook::Format, project::AuthoringSession};

pub(super) fn automatic(id: &str) -> bool {
    id == nara_asset::SPRITE_ANIMATION_IMPORTER || Format::for_id(id).is_some()
}

pub(super) fn admit(
    session: &AuthoringSession,
    scan: AssetScanReport,
) -> Result<AssetScanReport, DeliveryError> {
    let registry = session.importers();
    let mut pending = BTreeMap::new();
    let mut images = BTreeSet::new();
    for issue in &scan.errors {
        let AssetScanError::MissingSidecar { path } = issue else {
            continue;
        };
        let Some(id) = registry.importer_for_path(path) else {
            continue;
        };
        if registry.get(id).is_none() {
            continue;
        }
        if id == IMAGE_IMPORTER {
            images.insert(path.clone());
        } else if automatic(id) {
            pending.insert(path.clone(), id);
        }
    }
    if !images.is_empty() {
        // An existing source can acquire a new, as yet unindexed companion on edit.
        let existing = scan.database.records().filter_map(|record| {
            let meta = record.meta()?;
            Some((record.path(), Format::for_id(meta.importer())?, Some(meta)))
        });
        let new = pending
            .iter()
            .filter_map(|(path, id)| Some((path, Format::for_id(id)?, None)));
        let scope = AssetPathScope::under(session.asset_root().clone());
        let mut referenced = BTreeSet::new();
        for (path, format, meta) in existing.chain(new) {
            let Some(entry) = scope.relative_path(path) else {
                continue;
            };
            let read = || -> io::Result<_> {
                let (parent, name) = location(session, path)?;
                let mut file = parent.open_file(name)?;
                let bytes = read_bounded(&mut file, format.source_limit())?;
                format
                    .companion_paths(&bytes, entry, meta)
                    .map_err(io::Error::other)
            };
            let relatives = read().map_err(|source| AssetScanError::Io {
                operation: "read 2D image reference in",
                path: path.as_str().into(),
                source,
            })?;
            for relative in relatives {
                let image = session.asset_root().joined(&relative);
                if images.contains(&image) {
                    referenced.insert(image);
                }
            }
        }
        pending.extend(referenced.into_iter().map(|path| (path, IMAGE_IMPORTER)));
    }
    if pending.is_empty() {
        return Ok(scan);
    }
    for (path, importer) in pending {
        publish(session, &path, importer).map_err(|source| AssetScanError::Io {
            operation: "create sprite or map sidecar",
            path: path.meta_path().into(),
            source,
        })?;
    }
    // Recheck UUIDs, path collisions and any winner of a concurrent discovery.
    Ok(session.scan()?)
}

fn location<'a>(
    session: &AuthoringSession,
    path: &'a AssetSourcePath,
) -> io::Result<(SourceDirectory, &'a str)> {
    let mut parts = path.as_str().split('/');
    let name = parts.next_back().expect("nonempty source path");
    let mut parent = SourceDirectory::open_root(session.project())?;
    for part in parts {
        parent = parent.open_dir(part)?;
    }
    Ok((parent, name))
}

fn publish(session: &AuthoringSession, path: &AssetSourcePath, importer: &str) -> io::Result<()> {
    let (parent, name) = location(session, path)?;
    parent.open_file(name)?;
    let id = try_uuid_v7()?;
    let mut staged = parent.stage_file(false)?;
    writeln!(
        staged.file(),
        r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#
    )?;
    staged.file().sync_all()?;
    match staged.publish(&format!("{name}.meta"), false) {
        Ok(()) => parent.sync_entries(),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}
