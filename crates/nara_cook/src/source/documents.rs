//! Pin and load scene and prefab documents against one inspection inventory.

use super::{Cancelled, IndexedAsset, InspectError, Inspection, scene_code};
use crate::diagnostics::Diagnostic;
use nara_asset::{PREFAB_IMPORTER, SCENE_IMPORTER, cook::hash};
use nara_core::AssetId;
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog};
use nara_scene::{MAX_SOURCE_DOCUMENT_BYTES, authoring::SceneDocument};
use std::io::{self, Read};

impl Inspection {
    /// Pins scene and prefab contents to the inventory's byte counts for a Verify run.
    pub fn pin_scene_documents(&mut self) {
        self.pin_scene_documents_interruptible(&mut || false)
            .expect("no cancellation signal");
    }

    pub fn pin_scene_documents_interruptible(
        &mut self,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), Cancelled> {
        self.document_hashes = self
            .scan
            .database
            .records()
            .filter_map(IndexedAsset::new)
            .filter(|asset| matches!(asset.meta().importer(), SCENE_IMPORTER | PREFAB_IMPORTER))
            .map(|asset| {
                // The callback observes the completed snapshot of this document.
                // An edit made during the callback must be flagged on the next read.
                let hash = self.pin_document(asset);
                if stop() {
                    return Err(Cancelled);
                }
                Ok((asset.id(), hash))
            })
            .collect::<Result<_, _>>()?;
        Ok(())
    }

    fn pin_document(&self, asset: IndexedAsset<'_>) -> Result<hash::Hash, InspectError> {
        let read_error = |error| document_read_error(asset, error);
        let file = self
            .source()
            .open_verified_asset(asset.id())
            .map_err(read_error)?;
        let len = file.metadata().map_err(read_error)?.len();
        if len > MAX_SOURCE_DOCUMENT_BYTES as u64 {
            return Err(read_error(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("file exceeds {MAX_SOURCE_DOCUMENT_BYTES} bytes"),
            )));
        }
        if self.scan.byte_size(asset.record().path()) != Some(len) {
            return Err(stale_document(asset));
        }
        // A single extra byte detects growth without retaining the document during Verify.
        let mut digest = hash::Hasher::new();
        let read = io::copy(&mut file.take(len + 1), &mut digest).map_err(read_error)?;
        if read != len {
            return Err(stale_document(asset));
        }
        Ok(digest.finalize())
    }

    fn document_bytes(
        &self,
        asset: IndexedAsset<'_>,
    ) -> Result<(Vec<u8>, Option<hash::Hash>), InspectError> {
        let pinned = self
            .document_hashes
            .get(&asset.id())
            .map(Result::as_ref)
            .transpose()
            .map_err(Clone::clone)?;
        let bytes = asset
            .read(&self.source(), MAX_SOURCE_DOCUMENT_BYTES as u64)
            .map_err(|error| document_read_error(asset, error))?;
        if let Some(expected) = pinned
            && (self.scan.byte_size(asset.record().path()) != Some(bytes.len() as u64)
                || hash::hash_bytes(&bytes) != *expected)
        {
            return Err(stale_document(asset));
        }
        Ok((bytes, pinned.copied()))
    }
}

pub fn read_scene_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
) -> Result<SceneDocument, InspectError> {
    check_scene_importer(asset)?;
    read_document(index, asset, catalog.components())
}

pub fn read_scene_document_with_digest(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
) -> Result<(SceneDocument, hash::Hash), InspectError> {
    check_scene_importer(asset)?;
    read_document_with_digest(index, asset, catalog.components())
}

fn check_scene_importer(asset: IndexedAsset<'_>) -> Result<(), InspectError> {
    if !matches!(asset.meta.importer(), SCENE_IMPORTER | PREFAB_IMPORTER) {
        return Err(asset
            .locate(Diagnostic::error(
                scene_code::WRONG_IMPORTER,
                "scene",
                format!(
                    "expected a scene or prefab, found importer {:?}",
                    asset.meta.importer()
                ),
            ))
            .into());
    }
    Ok(())
}

fn read_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    let (bytes, _) = index.document_bytes(asset)?;
    parse_document(asset, schemas, &bytes)
}

fn read_document_with_digest(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
) -> Result<(SceneDocument, hash::Hash), InspectError> {
    let (bytes, pinned) = index.document_bytes(asset)?;
    let document = parse_document(asset, schemas, &bytes)?;
    Ok((document, pinned.unwrap_or_else(|| hash::hash_bytes(&bytes))))
}

fn parse_document(
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
    bytes: &[u8],
) -> Result<SceneDocument, InspectError> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            scene_code::INVALID_UTF8,
            "scene",
            error.to_string(),
        ))
    })?;
    SceneDocument::parse_with(text, schemas)
        .map_err(|error| asset.locate(Diagnostic::from(&error)).into())
}

fn document_read_error(asset: IndexedAsset<'_>, error: io::Error) -> InspectError {
    asset
        .locate(Diagnostic::error(
            scene_code::READ,
            "scene",
            error.to_string(),
        ))
        .into()
}

fn stale_document(asset: IndexedAsset<'_>) -> InspectError {
    asset.locate(Diagnostic::error(
        scene_code::STALE_SOURCE, "scene",
        "Scene or prefab changed during verification. Rerun Verify to measure the current file.",
    )).into()
}

pub fn load_prefab(
    index: &Inspection,
    id: AssetId,
    schema: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    read_document(index, prefab_asset(index, id)?, schema)
}

pub fn load_prefab_with_digest<'a>(
    index: &'a Inspection,
    id: AssetId,
    schema: &[ComponentSchema],
) -> Result<(IndexedAsset<'a>, SceneDocument, hash::Hash), InspectError> {
    let asset = prefab_asset(index, id)?;
    let (document, digest) = read_document_with_digest(index, asset, schema)?;
    Ok((asset, document, digest))
}

fn prefab_asset(index: &Inspection, id: AssetId) -> Result<IndexedAsset<'_>, InspectError> {
    let Some(asset) = index
        .record_for_id(id)
        .and_then(|record| index.indexed_asset(record))
    else {
        let mut diagnostic = Diagnostic::error(
            scene_code::MISSING_PREFAB,
            "scene",
            format!("prefab {id} is not in the asset inventory"),
        );
        diagnostic.asset_id = Some(id);
        return Err(diagnostic.into());
    };
    if asset.meta.importer() != PREFAB_IMPORTER {
        return Err(asset
            .locate(Diagnostic::error(
                scene_code::WRONG_PREFAB_IMPORTER,
                "scene",
                format!(
                    "expected a prefab, found importer {:?}",
                    asset.meta.importer()
                ),
            ))
            .into());
    }
    Ok(asset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cancelled_repin_keeps_the_previous_scene_digest() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::create_dir(root.join("assets")).unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname='Verify'\nversion='1.0.0'\n",
        )
        .unwrap();
        let path = root.join("assets/main.scene.ron");
        let id = "0193a100-1111-7000-8000-000000000001";
        fs::write(&path, b"first").unwrap();
        fs::write(
            root.join("assets/main.scene.ron.meta"),
            format!(r#"AssetMeta(id: "{id}", importer: "{SCENE_IMPORTER}", settings: ())"#),
        )
        .unwrap();
        let mut index = Inspection::open_metadata_only(root).unwrap();
        index
            .pin_scene_documents_interruptible(&mut || {
                fs::write(&path, b"other").unwrap();
                false
            })
            .unwrap();
        let asset = index.resolve(id).unwrap();
        let error = index.document_bytes(asset).unwrap_err();
        assert_eq!(error.diagnostics()[0].code, "nara.scene.stale_source");
        fs::write(&path, b"first").unwrap();
        assert_eq!(
            index.document_bytes(asset).unwrap().1,
            Some(hash::hash_bytes(b"first"))
        );
        fs::write(&path, b"other").unwrap();
        assert_eq!(
            index.pin_scene_documents_interruptible(&mut || true),
            Err(Cancelled)
        );
        let error = index
            .document_bytes(index.resolve(id).unwrap())
            .unwrap_err();
        assert_eq!(error.diagnostics()[0].code, "nara.scene.stale_source");
        fs::write(&path, b"longer").unwrap();
        index.pin_scene_documents();
        let error = index
            .document_bytes(index.resolve(id).unwrap())
            .unwrap_err();
        assert_eq!(error.diagnostics()[0].code, "nara.scene.stale_source");
    }
}
