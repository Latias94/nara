//! Observed source files, companion lookups and importer identity checks.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
};

use nara_asset::{
    AssetScanOptions, AssetSourcePath, NpakEntryKind, ProjectAssetDatabase,
    cook::{ContentFingerprint, DependencyFingerprint, DependencyManifest, hash},
    cooked::NpakArchive,
    source::ProjectAssetSource,
};
use nara_core::{AssetId, vfs::DirAssetSource};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use super::CookReceipt;
use super::{ExternalImporters, FileDigest, invalid, primary_kind};
use crate::{
    baked_scene::{BakeDependencies, BakeDependency, BakeInput, StemResolution},
    delivery::assets::importers::{ImportOrigin, verify_importer},
    source::Inspection,
};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::delivery) struct CookInputs {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(in crate::delivery) textures: BTreeMap<AssetId, nara_asset::image::TextureConstraints>,
    files: BTreeMap<AssetSourcePath, ObservedFile>,
    imports: BTreeMap<AssetId, ObservedImport>,
    incomplete: Option<AssetSourcePath>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedFile {
    id: AssetId,
    sidecar_hash: String,
    content: Option<FileDigest>,
    conflicting_observations: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedImport {
    origin: ImportOrigin,
    entry: AssetSourcePath,
    version: String,
    target: String,
    // The value indicates whether this import observed the companion's content.
    companions: BTreeMap<AssetSourcePath, bool>,
    stems: BTreeSet<StemResolution>,
}

impl CookInputs {
    pub(in crate::delivery) fn record_source(
        &mut self,
        path: &AssetSourcePath,
        id: AssetId,
        sidecar: &str,
        bytes: &[u8],
    ) {
        self.record_file(
            path,
            DependencyFingerprint {
                id,
                meta: hash::hash_bytes(sidecar.as_bytes()),
                content: Some(ContentFingerprint {
                    len: bytes.len() as u64,
                    hash: hash::hash_bytes(bytes),
                }),
            },
        );
    }

    pub(in crate::delivery) fn record_dependencies(
        &mut self,
        entry: &AssetSourcePath,
        id: AssetId,
        origin: ImportOrigin,
        version: &str,
        target: &str,
        dependencies: Option<&DependencyManifest>,
    ) {
        let Some(dependencies) = dependencies else {
            self.incomplete.get_or_insert_with(|| entry.clone());
            return;
        };
        for (path, fingerprint) in dependencies.files() {
            self.record_file(path, *fingerprint);
        }
        self.imports.insert(
            id,
            ObservedImport {
                origin,
                entry: entry.clone(),
                version: version.into(),
                target: target.into(),
                companions: dependencies
                    .files()
                    .iter()
                    .map(|(path, file)| (path.clone(), file.content.is_some()))
                    .collect(),
                stems: dependencies
                    .stem_resolutions()
                    .map(|(stem, extensions, resolved)| StemResolution {
                        stem: stem.clone(),
                        extensions: extensions.to_vec(),
                        resolved: resolved.clone(),
                    })
                    .collect(),
            },
        );
    }

    pub(in crate::delivery) fn record_bake_dependencies(
        &self,
        index: &Inspection,
        id: AssetId,
        primary: NpakEntryKind,
        external_importers: &ExternalImporters,
        import_target: &str,
        bake: &mut BakeDependencies,
    ) -> io::Result<()> {
        let import = self
            .imports
            .get(&id)
            .filter(|import| !import.version.is_empty() && !import.target.is_empty())
            .ok_or_else(|| {
                let path = index
                    .record_for_id(id)
                    .map_or_else(|| id.to_string(), |record| record.path().to_string());
                invalid(format!(
                    "Cook could not fingerprint all inputs for '{path}'"
                ))
            })?;
        let database = &index.scan_report().database;
        let current;
        let tools = if import.origin == ImportOrigin::External {
            let tool = database
                .record_for_path(&import.entry)
                .and_then(nara_asset::AssetRecord::meta)
                .ok_or_else(|| invalid("missing external import metadata"))?
                .importer();
            current = verify_bake_tool(index.directory().root(), tool, external_importers)?;
            &current
        } else {
            external_importers
        };
        import.admit(id, database, primary, tools, import_target, Some(index))?;
        let source = index.source();
        let companions = import
            .companions
            .iter()
            .map(|(path, &observed_content)| (path, observed_content));
        for (path, observed_content) in std::iter::once((&import.entry, true)).chain(companions) {
            let file = self
                .files
                .get(path)
                .ok_or_else(|| invalid(format!("Cook receipt has no observed file '{path}'")))?;
            if file.conflicting_observations {
                return Err(invalid(format!(
                    "Cook could not fingerprint all inputs for '{path}'"
                )));
            }
            let content = if observed_content {
                Some(file.content.as_ref().ok_or_else(|| {
                    invalid(format!("Cook receipt has no content digest for '{path}'"))
                })?)
            } else {
                None
            };
            file.verify(database, &source, path, content)?;
            bake.record(BakeDependency {
                path: path.clone(),
                asset_id: file.id,
                digest: content.map(|content| content.hash.clone()),
                sidecar_digest: file.sidecar_hash.clone(),
                input: if path == &import.entry {
                    BakeInput::Imported {
                        importer_version: import.version.clone(),
                        import_target: import.target.clone(),
                    }
                } else {
                    BakeInput::Companion
                },
            })
            .map_err(invalid)?;
        }
        verify_stems(database, &import.stems)?;
        bake.stems.extend(import.stems.iter().cloned());
        Ok(())
    }

    fn record_file(&mut self, path: &AssetSourcePath, fingerprint: DependencyFingerprint) {
        let observed = ObservedFile {
            id: fingerprint.id,
            sidecar_hash: fingerprint.meta.to_hex().to_string(),
            content: fingerprint.content.map(FileDigest::from),
            conflicting_observations: false,
        };
        if let Some(previous) = self.files.get_mut(path) {
            if previous.id != observed.id
                || previous.sidecar_hash != observed.sidecar_hash
                || (previous.content.is_some()
                    && observed.content.is_some()
                    && previous.content != observed.content)
            {
                previous.conflicting_observations = true;
                self.incomplete.get_or_insert_with(|| path.clone());
            } else if observed.content.is_some() {
                previous.content = observed.content;
            }
        } else {
            self.files.insert(path.clone(), observed);
        }
    }

    pub(super) fn verify(
        &self,
        project: &Path,
        root: &AssetSourcePath,
        options: &AssetScanOptions,
        archive: &NpakArchive,
        external_importers: &ExternalImporters,
        import_target: &str,
    ) -> io::Result<()> {
        if let Some(path) = &self.incomplete {
            return Err(invalid(format!(
                "Cook could not fingerprint all inputs for '{path}'"
            )));
        }
        let directory = DirAssetSource::new(project)?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &directory,
            std::slice::from_ref(root),
            options,
        )
        .map_err(io::Error::other)?;
        let source = ProjectAssetSource::new(&directory, &scan.database);
        for (path, expected) in &self.files {
            expected.verify(&scan.database, &source, path, expected.content.as_ref())?;
        }
        for (&id, observed) in &self.imports {
            observed.admit(
                id,
                &scan.database,
                primary_kind(archive, id)?,
                external_importers,
                import_target,
                None,
            )?;
        }
        verify_stems(
            &scan.database,
            self.imports.values().flat_map(|import| &import.stems),
        )
    }
}

impl ObservedImport {
    fn admit(
        &self,
        id: AssetId,
        database: &ProjectAssetDatabase,
        primary: NpakEntryKind,
        external_importers: &ExternalImporters,
        import_target: &str,
        inspection: Option<&Inspection>,
    ) -> io::Result<()> {
        if self.target != import_target {
            return Err(invalid(format!(
                "import target changed for '{}' since Cook",
                self.entry
            )));
        }
        let meta = database
            .record_for_path(&self.entry)
            .and_then(nara_asset::AssetRecord::meta)
            .filter(|meta| meta.id() == id)
            .ok_or_else(|| invalid(format!("missing or changed Cook input '{}'", self.entry)))?;
        if crate::delivery::raw_primary_forbidden(&self.entry, primary)
            || (meta.importer() == nara_asset::RAW_IMPORTER
                && nara_asset::requires_cooked_importer(&self.entry))
        {
            return Err(invalid(format!(
                "'{}' requires a cooked importer",
                self.entry
            )));
        }
        crate::delivery::product_validation::ensure_importer_available(meta.importer()).map_err(
            |_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    crate::delivery::assets::importers::ImportMismatch::Disabled(
                        meta.importer().into(),
                    ),
                )
            },
        )?;
        crate::delivery::product_validation::check_primary(meta.importer(), primary)
            .map_err(invalid)?;
        crate::delivery::product_validation::ensure_available(primary).map_err(invalid)?;
        verify_importer(
            self.origin,
            meta.importer(),
            &self.version,
            external_importers.get(meta.importer()),
            inspection,
        )
        .map_err(|cause| io::Error::new(io::ErrorKind::InvalidData, cause))
    }
}

fn verify_bake_tool(
    project: &Path,
    id: &str,
    recorded: &ExternalImporters,
) -> io::Result<ExternalImporters> {
    let manifest = crate::project::read_manifest_config(project).map_err(io::Error::other)?;
    let changed = || {
        invalid(format!(
            "external importer '{id}' configuration or binary changed since Cook"
        ))
    };
    let table = manifest
        .plugins
        .get("external_importers")
        .ok_or_else(changed)?;
    let current =
        crate::external_importer::fingerprint_selected_specs(project, table, |tool| tool == id)
            .map_err(io::Error::other)?;
    if current.get(id).ok_or_else(changed)? != recorded.get(id).ok_or_else(changed)? {
        return Err(changed());
    }
    Ok(current)
}

impl ObservedFile {
    fn verify(
        &self,
        database: &ProjectAssetDatabase,
        source: &ProjectAssetSource<'_>,
        path: &AssetSourcePath,
        content: Option<&FileDigest>,
    ) -> io::Result<()> {
        let Some(meta) = database
            .record_for_path(path)
            .and_then(nara_asset::AssetRecord::meta)
        else {
            return Err(invalid(format!("missing or ambiguous Cook input '{path}'")));
        };
        if meta.id() != self.id
            || hash::hash_bytes(meta.as_ron().as_bytes()).to_hex().as_str() != self.sidecar_hash
        {
            return Err(invalid(format!(
                "import settings or identity changed for '{path}'"
            )));
        }
        let mut file = source
            .open_verified_asset(self.id)
            .map_err(|error| invalid(format!("could not verify Cook input '{path}' ({error})")))?;
        if let Some(expected) = content
            && !expected.matches(&mut file)?
        {
            return Err(invalid(format!("source bytes changed for '{path}'")));
        }
        Ok(())
    }
}

fn verify_stems<'a>(
    database: &ProjectAssetDatabase,
    stems: impl IntoIterator<Item = &'a StemResolution>,
) -> io::Result<()> {
    for lookup in stems {
        if !lookup.matches(database) {
            return Err(invalid(format!(
                "companion lookup changed for '{}'",
                lookup.stem
            )));
        }
    }
    Ok(())
}

/// Runs a live Baozi import with the same companion tracking as the Cook cache.
#[cfg(feature = "baozi-importer")]
pub fn import_bake_model(
    index: &crate::source::Inspection,
    asset: crate::source::IndexedAsset<'_>,
) -> Result<(nara_asset::ImportedBundle, BakeDependencies), crate::delivery::DeliveryError> {
    use crate::delivery::DeliveryError;
    use nara_asset::{AssetPathScope, ImportContext};

    let error = |error: nara_asset::ImportError| DeliveryError::AssetImport {
        id: asset.id(),
        path: asset.path().into(),
        source: Box::new(error),
    };
    if asset.meta().importer() != nara_asset::MODEL_IMPORTER {
        return Err(error(nara_asset::ImportError::UnknownImporter(
            asset.meta().importer().into(),
        )));
    }
    let importers = crate::delivery::stock_importers()?;
    let adapter = importers.resolve(asset.meta()).map_err(error)?;
    let source = index.source();
    let bytes = asset
        .read(&source, adapter.source_limit() as u64)
        .map_err(|source| DeliveryError::AssetIo {
            id: asset.id(),
            path: asset.path().into(),
            source,
        })?;
    let platform = nara_asset::cook::host_import_target();
    let context = ImportContext::new(asset.meta(), &platform)
        .with_texture_profile(nara_manifest::TextureProfile::Rgba8)
        .with_project_source(&source, AssetPathScope::under(index.asset_root().clone()));
    let (bundle, dependencies) = importers
        .import_with_dependencies(&bytes, &context)
        .map_err(error)?;
    let path = asset.record().path();
    let mut inputs = CookInputs::default();
    inputs.record_source(path, asset.id(), asset.meta().as_ron(), &bytes);
    inputs.record_dependencies(
        path,
        asset.id(),
        ImportOrigin::Builtin,
        adapter.version(),
        &platform,
        dependencies.as_ref(),
    );
    let mut bake = BakeDependencies::default();
    inputs
        .record_bake_dependencies(
            index,
            asset.id(),
            bundle.primary().kind,
            &BTreeMap::new(),
            &platform,
            &mut bake,
        )
        .map_err(|error| DeliveryError::Asset {
            id: asset.id(),
            path: asset.path().into(),
            message: error.to_string(),
        })?;
    Ok((bundle, bake))
}

#[cfg(all(test, not(feature = "ai")))]
#[test]
fn ai_receipt_requires_the_builtin_importer() {
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let sidecar = format!(r#"AssetMeta(id:"{id}",importer:"nara.ai",settings:())"#);
    std::fs::write(assets.join("guard.ai.ron"), b"()").unwrap();
    std::fs::write(assets.join("guard.ai.ron.meta"), &sidecar).unwrap();
    let entry = AssetSourcePath::new("assets/guard.ai.ron").unwrap();
    let mut inputs = CookInputs::default();
    inputs.record_source(&entry, id, &sidecar, b"()");
    inputs.imports.insert(
        id,
        ObservedImport {
            origin: ImportOrigin::Builtin,
            entry,
            version: "nara.ai.krisixbn.v1.include_symbols=false".into(),
            target: "desktop".into(),
            companions: BTreeMap::new(),
            stems: BTreeSet::new(),
        },
    );
    use nara_asset::cooked::{NpakCompression, NpakInput, encode_npak};
    let bytes = encode_npak(&[NpakInput::new(
        id,
        NpakEntryKind::AiBundle,
        b"fixture",
        NpakCompression::None,
    )])
    .unwrap();
    let archive = NpakArchive::from_bytes(bytes).unwrap();
    let err = inputs
        .verify(
            root.path(),
            &AssetSourcePath::new("assets").unwrap(),
            &AssetScanOptions::default(),
            &archive,
            &BTreeMap::new(),
            "desktop",
        )
        .unwrap_err();
    use crate::delivery::assets::importers::ImportMismatch;
    assert!(
        matches!(err.get_ref().and_then(|cause| cause.downcast_ref::<ImportMismatch>()), Some(ImportMismatch::Disabled(id)) if id == nara_asset::AI_IMPORTER)
    );
}

#[test]
fn receipts_resolve_current_feature_adapters_and_reject_version_drift() {
    use crate::delivery::assets::importers::ImportMismatch;
    use nara_asset::*;
    let stock = crate::delivery::stock_importers().unwrap();
    for (name, enabled) in [
        (AI_IMPORTER, cfg!(feature = "ai")),
        (GAMEPLAY_IMPORTER, cfg!(feature = "gameplay")),
        (MODEL_IMPORTER, cfg!(feature = "baozi-importer")),
        (VIDEO_IMPORTER, true),
        (SHADER_3D_IMPORTER, cfg!(feature = "3d")),
        (MATERIAL_3D_IMPORTER, cfg!(feature = "3d")),
        (SHADER_GRAPH_IMPORTER, cfg!(feature = "3d")),
        (VFX_GRAPH_IMPORTER, cfg!(feature = "3d")),
        (NAV_MESH_3D_IMPORTER, cfg!(feature = "3d")),
        (NAV_MESH_2D_IMPORTER, cfg!(feature = "2d")),
        (TILED_IMPORTER, cfg!(feature = "2d")),
        (LDTK_IMPORTER, cfg!(feature = "2d")),
        (SHADER_2D_IMPORTER, cfg!(feature = "2d")),
        (POST_PROCESS_SHADER_IMPORTER, true),
        (COMPUTE_SHADER_IMPORTER, true),
    ] {
        let adapter = stock.get(name);
        assert_eq!(adapter.is_some(), enabled, "{name}");
        let observed = ObservedImport {
            origin: ImportOrigin::Builtin,
            entry: AssetSourcePath::new("assets/test.bin").unwrap(),
            version: adapter.map_or("foreign", |a| a.version()).into(),
            target: "desktop".into(),
            companions: BTreeMap::new(),
            stems: BTreeSet::new(),
        };
        let receipt: ObservedImport =
            serde_json::from_slice(&serde_json::to_vec(&observed).unwrap()).unwrap();
        let check = |version| verify_importer(receipt.origin, name, version, None, None);
        if enabled {
            check(&receipt.version).unwrap();
            assert!(matches!(check("stale"), Err(ImportMismatch::Changed(..))));
        } else {
            assert!(
                matches!(check(&receipt.version), Err(ImportMismatch::Disabled(id)) if id==name)
            );
        }
    }
}

#[test]
fn bake_rechecks_only_the_selected_external_executable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut config = String::from("[project]\nname='Game'\nversion='1.0.0'\n");
    for id in ["used", "unused"] {
        std::fs::write(root.join(id), b"original").unwrap();
        config.push_str(&format!(
            r#"
[[plugins.external_importers.tools]]
tool_id='vendor.{id}'
executable='{id}'
extensions=['{id}']
version='v1'
timeout_ms=1000
max_stdout_bytes=128
max_stderr_bytes=128
"#
        ));
    }
    std::fs::write(root.join("nara.toml"), config).unwrap();
    let manifest = crate::project::read_manifest_config(root).unwrap();
    let recorded = crate::external_importer::fingerprint_manifest_specs(
        root,
        &manifest.plugins["external_importers"],
    )
    .unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let sidecar = format!(r#"AssetMeta(id:"{id}",importer:"vendor.used",settings:())"#);
    std::fs::write(assets.join("item.used"), b"item").unwrap();
    std::fs::write(assets.join("item.used.meta"), &sidecar).unwrap();
    let index = Inspection::open_metadata_only(root).unwrap();
    let inspect = || {
        crate::project::AuthoringSession::open_with_trust(
            root,
            crate::process::ProjectTrust::Trusted,
        )
        .unwrap()
        .inspect()
        .unwrap()
    };
    let current = inspect();
    std::fs::write(root.join("used"), b"earlier tool").unwrap();
    let stale = inspect();
    std::fs::write(root.join("used"), b"original").unwrap();
    let entry = AssetSourcePath::new("assets/item.used").unwrap();
    let mut inputs = CookInputs::default();
    inputs.record_source(&entry, id, &sidecar, b"item");
    inputs.imports.insert(
        id,
        ObservedImport {
            entry,
            origin: ImportOrigin::External,
            version: recorded["vendor.used"].cache_fingerprint.clone(),
            target: "desktop".into(),
            companions: BTreeMap::new(),
            stems: BTreeSet::new(),
        },
    );
    use nara_asset::cooked::{NpakCompression, NpakInput, encode_npak};
    let bytes = encode_npak(&[NpakInput::new(
        id,
        NpakEntryKind::Raw,
        b"item",
        NpakCompression::None,
    )])
    .unwrap();
    let verified = crate::delivery::BakeArchive {
        archive: NpakArchive::from_bytes(bytes).unwrap(),
        size_bytes: 0,
        blake3: String::new(),
        receipt: CookReceipt {
            asset_root: index.asset_root().clone(),
            preset: None,
            import_target: "desktop".into(),
            texture_profile: Default::default(),
            delivery: None,
            compatibility: None,
            external_importers: recorded,
            inputs,
        },
    };
    let record = |index: &Inspection| {
        verified.record_dependencies(index, id, &mut BakeDependencies::default())
    };
    record(&current).unwrap();
    assert!(
        matches!(record(&stale), Err(crate::delivery::DeliveryError::RecookRequired(error)) if error.to_string().contains("version changed"))
    );
    let missing = crate::project::AuthoringSession::open_source_only(root)
        .unwrap()
        .inspect()
        .unwrap();
    assert!(
        matches!(record(&missing), Err(crate::delivery::DeliveryError::RecookRequired(error)) if error.to_string().contains("missing External"))
    );
    let check = || record(&index);
    std::fs::remove_file(root.join("unused")).unwrap();
    check().unwrap();
    std::fs::write(root.join("used"), b"drift").unwrap();
    assert!(matches!(
        check(),
        Err(crate::delivery::DeliveryError::RecookRequired(_))
    ));
}

#[cfg(all(test, feature = "gameplay"))]
#[test]
fn reserved_catalog_receipt_requires_its_declared_primary_kind() {
    use nara_asset::{AssetMeta, AssetRecord, GAMEPLAY_IMPORTER};
    let meta = AssetMeta::from_ron(r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.gameplay",settings:())"#).unwrap();
    let id = meta.id();
    let entry = AssetSourcePath::new("assets/catalog.gameplay.ron").unwrap();
    let mut database = ProjectAssetDatabase::default();
    database
        .insert(AssetRecord::from_meta(entry.clone(), meta))
        .unwrap();
    let receipt = ObservedImport {
        origin: ImportOrigin::Builtin,
        entry,
        version: crate::delivery::stock_importers()
            .unwrap()
            .get(GAMEPLAY_IMPORTER)
            .unwrap()
            .version()
            .into(),
        target: "desktop".into(),
        companions: BTreeMap::new(),
        stems: BTreeSet::new(),
    };
    let admit = |kind| receipt.admit(id, &database, kind, &BTreeMap::new(), "desktop", None);
    admit(NpakEntryKind::Gameplay).unwrap();
    assert_eq!(
        admit(NpakEntryKind::Image).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}
