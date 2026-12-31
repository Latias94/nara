use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    io,
    path::Path,
};

use nara_asset::cook::hash;
use nara_asset::{AssetRecord, AssetSourcePath, ProjectAssetDatabase, source::SourceDirectory};
use nara_core::{AssetId, DocumentId};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema, SchemaHash};
use nara_scene::Name;
use serde::{Deserialize, Serialize};
#[cfg(feature = "delivery")]
use {super::BakeValidation, nara_scene::authoring::SceneDocument};

use super::{
    BAKED_SCENE_IMPORT_VERSION, FreshnessChange, InputFreshness, SceneFiles, freshness_filename,
};
use crate::source::IndexedAsset;

const VERSION: u32 = 1;
const DOMAIN: &str = "nara.baked-scene-freshness.v1";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BakeLightingMode {
    /// Bake diffuse bounce and retain live direct lighting.
    #[default]
    Indirect,
    /// Bake diffuse bounce and direct diffuse light, then strip the baked lights.
    Static,
    /// Bake diffuse bounce and static visibility while retaining live direct lighting.
    MixedShadowmask,
}

/// Effective bake parameters as used by the baker.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BakeRecipe {
    pub mode: BakeLightingMode,
    pub directional: bool,
    pub samples: u32,
    pub bounces: u32,
    pub atlas_size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BakeDependency {
    pub(crate) path: AssetSourcePath,
    pub(crate) asset_id: AssetId,
    /// Only a companion observed by identity can omit its content digest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest: Option<String>,
    pub(crate) sidecar_digest: String,
    pub(crate) input: BakeInput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum BakeInput {
    Companion,
    Prefab,
    Imported {
        importer_version: String,
        import_target: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct StemResolution {
    pub(crate) stem: AssetSourcePath,
    pub(crate) extensions: Vec<String>,
    pub(crate) resolved: AssetSourcePath,
}

impl StemResolution {
    pub(crate) fn matches(&self, database: &ProjectAssetDatabase) -> bool {
        let mut matches = self.extensions.iter().filter_map(|extension| {
            let candidate = AssetSourcePath::new(format!("{}.{extension}", self.stem)).ok()?;
            let path = database.record_for_path_ignoring_case(&candidate)?.path();
            let suffix = path
                .as_str()
                .strip_prefix(self.stem.as_str())?
                .strip_prefix('.')?;
            suffix.eq_ignore_ascii_case(extension).then_some(path)
        });
        matches.next() == Some(&self.resolved) && matches.next().is_none()
    }
}

/// File observations from prefab expansion and the selected bake asset imports.
#[derive(Default)]
pub struct BakeDependencies {
    files: BTreeMap<AssetSourcePath, BakeDependency>,
    pub(crate) stems: BTreeSet<StemResolution>,
}

impl BakeDependencies {
    pub fn record_prefab(
        &mut self,
        asset: IndexedAsset<'_>,
        digest: hash::Hash,
    ) -> Result<(), String> {
        self.record(BakeDependency {
            path: asset.record().path().clone(),
            asset_id: asset.id(),
            digest: Some(digest.to_hex().to_string()),
            sidecar_digest: hash::hash_bytes(asset.meta().as_ron().as_bytes())
                .to_hex()
                .to_string(),
            input: BakeInput::Prefab,
        })
    }

    pub(crate) fn record(&mut self, dependency: BakeDependency) -> Result<(), String> {
        match self.files.entry(dependency.path.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(dependency);
            }
            Entry::Occupied(mut entry) => {
                let current = entry.get_mut();
                if current.asset_id != dependency.asset_id
                    || current.sidecar_digest != dependency.sidecar_digest
                    || current
                        .digest
                        .as_ref()
                        .zip(dependency.digest.as_ref())
                        .is_some_and(|(old, new)| old != new)
                    || (current.input != BakeInput::Companion
                        && dependency.input != BakeInput::Companion
                        && current.input != dependency.input)
                {
                    return Err(format!(
                        "bake input '{}' changed while it was being read",
                        current.path
                    ));
                }
                current.digest = current.digest.take().or(dependency.digest);
                if current.input == BakeInput::Companion {
                    current.input = dependency.input;
                }
            }
        }
        Ok(())
    }

    pub fn extend(&mut self, other: &Self) -> Result<(), String> {
        for dependency in other.files.values() {
            self.record(dependency.clone())?;
        }
        self.stems.extend(other.stems.iter().cloned());
        Ok(())
    }
}

/// The v1 manifest stored alongside a baked scene. The sidecar declares its presence.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BakedSceneFreshness {
    version: u32,
    domain: String,
    pub authored_scene_id: AssetId,
    pub(super) authored_document_id: DocumentId,
    pub authored_scene_path: AssetSourcePath,
    pub authored_scene_digest: String,
    authored_scene_sidecar_digest: String,
    dependencies: Vec<BakeDependency>,
    stem_resolutions: BTreeSet<StemResolution>,
    component_schemas: Vec<(ComponentTypeId, SchemaHash)>,
    bake_options: BakeRecipe,
    bake_options_digest: String,
    pub baked_output_digest: String,
    #[serde(default)]
    pub pinned: bool,
}

impl BakedSceneFreshness {
    #[cfg(feature = "delivery")]
    pub fn new(
        (authored, digest): (IndexedAsset<'_>, hash::Hash),
        document: &SceneDocument,
        catalog: &ComponentSchemaCatalog,
        inputs: BakeDependencies,
        recipe: BakeRecipe,
        output: &[u8],
        pinned: bool,
    ) -> io::Result<Self> {
        // The flattened scene encoder emits the entity component columns and the implicit Name
        // column. Collect these after the baker has finished adding and stripping components.
        let mut types: BTreeSet<_> = document
            .entities
            .iter()
            .flat_map(|entity| entity.components.keys().cloned())
            .collect();
        if !document.entities.is_empty() {
            types.insert(ComponentTypeId::new(Name::COMPONENT_ID));
        }
        let component_schemas = types
            .into_iter()
            .map(|id| {
                let hash = component_schema_hash(catalog, &id)
                    .ok_or_else(|| invalid(format!("missing Postcard schema for '{id}'")))?;
                Ok((id, hash))
            })
            .collect::<io::Result<_>>()?;
        let mut manifest = Self {
            version: VERSION,
            domain: DOMAIN.into(),
            authored_scene_id: authored.id(),
            authored_document_id: document.id,
            authored_scene_path: authored.record().path().clone(),
            authored_scene_digest: digest.to_hex().to_string(),
            authored_scene_sidecar_digest: hash::hash_bytes(authored.meta().as_ron().as_bytes())
                .to_hex()
                .to_string(),
            dependencies: inputs.files.into_values().collect(),
            stem_resolutions: inputs.stems,
            component_schemas,
            bake_options: recipe,
            bake_options_digest: String::new(),
            baked_output_digest: hash::hash_bytes(output).to_hex().to_string(),
            pinned,
        };
        manifest.bake_options_digest = manifest.recipe_digest()?;
        Ok(manifest)
    }

    pub fn encode(&self, baked: AssetId) -> io::Result<Vec<u8>> {
        self.validate(baked)?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "baked scene freshness manifest exceeds the byte limit",
            ));
        }
        Ok(bytes)
    }

    pub(super) fn read(project: &Path, path: &AssetSourcePath, baked: AssetId) -> io::Result<Self> {
        let mut directory = SourceDirectory::open_root(project)?;
        if let Some((parent, _)) = path.as_str().rsplit_once('/') {
            for name in parent.split('/') {
                directory = directory.open_dir(name)?;
            }
        }
        let mut file = directory.open_file(&freshness_filename(baked))?;
        let bytes = nara_core::vfs::read_bounded(&mut file, MAX_MANIFEST_BYTES as usize)?;
        let manifest: Self = serde_json::from_slice(&bytes)?;
        manifest.validate(baked)?;
        Ok(manifest)
    }

    fn recipe_digest(&self) -> io::Result<String> {
        let mut hash = hash::Hasher::new_derive_key(DOMAIN);
        serde_json::to_writer(
            &mut hash,
            &(
                BAKED_SCENE_IMPORT_VERSION,
                self.bake_options,
                &self.dependencies,
                &self.stem_resolutions,
                &self.component_schemas,
            ),
        )?;
        Ok(hash.finalize().to_hex().to_string())
    }

    fn validate(&self, baked: AssetId) -> io::Result<()> {
        if self.version != VERSION || self.domain != DOMAIN {
            return Err(invalid(
                "unsupported baked scene freshness version or domain",
            ));
        }
        if self
            .dependencies
            .windows(2)
            .any(|pair| pair[0].path >= pair[1].path)
            || self
                .dependencies
                .iter()
                .any(|dependency| dependency.asset_id == baked)
        {
            return Err(invalid(
                "baked scene dependencies must be sorted, unique, and independent of the output",
            ));
        }
        if self
            .component_schemas
            .windows(2)
            .any(|pair| pair[0].0 >= pair[1].0)
        {
            return Err(invalid("baked component schemas must be sorted and unique"));
        }
        for digest in [
            &self.authored_scene_digest,
            &self.authored_scene_sidecar_digest,
            &self.baked_output_digest,
        ] {
            hash::Hash::from_hex(digest).map_err(|_| invalid("invalid baked scene digest"))?;
        }
        for dependency in &self.dependencies {
            if hash::Hash::from_hex(&dependency.sidecar_digest).is_err()
                || match &dependency.digest {
                    Some(digest) => hash::Hash::from_hex(digest).is_err(),
                    None => dependency.input != BakeInput::Companion,
                }
            {
                return Err(invalid(format!(
                    "missing or invalid digest for '{}'",
                    dependency.path
                )));
            }
        }
        if self.bake_options_digest != self.recipe_digest()? {
            return Err(invalid(
                "bake recipe and inputs do not match their recorded digest",
            ));
        }
        Ok(())
    }

    pub(super) fn input_freshness(
        &self,
        files: &SceneFiles<'_>,
        authored: Option<&AssetRecord>,
        authored_digest: Option<&str>,
        stop: &mut dyn FnMut() -> bool,
        #[cfg(feature = "delivery")] live: BakeValidation<'_>,
    ) -> Result<InputFreshness, crate::source::Cancelled> {
        if let Some(change) = self.changed_input(files, authored, authored_digest, stop)? {
            return Ok(InputFreshness::Changed(change));
        }
        #[cfg(feature = "delivery")]
        return self.verify_importers(files, live, stop);
        #[cfg(not(feature = "delivery"))]
        Ok(
            if self
                .dependencies
                .iter()
                .any(|dependency| matches!(&dependency.input, BakeInput::Imported { .. }))
            {
                InputFreshness::Unverified("Cook importers are unavailable".into())
            } else {
                InputFreshness::Fresh
            },
        )
    }

    pub(super) fn changed_component_schema(
        &self,
        catalog: &ComponentSchemaCatalog,
    ) -> Option<&ComponentTypeId> {
        self.component_schemas.iter().find_map(|(component, hash)| {
            (component_schema_hash(catalog, component) != Some(*hash)).then_some(component)
        })
    }

    fn changed_input(
        &self,
        files: &SceneFiles<'_>,
        authored: Option<&AssetRecord>,
        authored_digest: Option<&str>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<FreshnessChange>, crate::source::Cancelled> {
        let path = &self.authored_scene_path;
        if authored.is_none_or(|record| record.path() != path) {
            return Ok(Some(FreshnessChange::new(
                path,
                "authored scene is missing, moved, or has a different identity",
            )));
        }
        if let Some(change) = files.changed_sidecar(
            path,
            self.authored_scene_id,
            &self.authored_scene_sidecar_digest,
        ) {
            return Ok(Some(change));
        }
        if authored_digest != Some(&self.authored_scene_digest) {
            return Ok(Some(FreshnessChange::new(
                path,
                "authored scene bytes changed or could not be read",
            )));
        }
        for dependency in &self.dependencies {
            if stop() {
                return Err(crate::source::Cancelled);
            }
            let path = &dependency.path;
            if let Some(change) =
                files.changed_sidecar(path, dependency.asset_id, &dependency.sidecar_digest)
            {
                return Ok(Some(change));
            }
            if let Some(expected) = &dependency.digest {
                match files.digest(dependency.asset_id) {
                    Ok(digest) if digest == *expected => {}
                    Ok(_) => return Ok(Some(FreshnessChange::new(path, "source bytes changed"))),
                    Err(error) => return Ok(Some(FreshnessChange::new(path, error.to_string()))),
                }
            } else if let Err(error) = files.source.open_verified_asset(dependency.asset_id) {
                return Ok(Some(FreshnessChange::new(path, error.to_string())));
            }
        }
        for lookup in &self.stem_resolutions {
            if stop() {
                return Err(crate::source::Cancelled);
            }
            if !lookup.matches(files.database) {
                return Ok(Some(FreshnessChange::new(
                    &lookup.resolved,
                    format!("companion lookup changed for '{}'", lookup.stem),
                )));
            }
        }
        Ok(None)
    }

    #[cfg(feature = "delivery")]
    fn verify_importers(
        &self,
        files: &SceneFiles<'_>,
        live: BakeValidation<'_>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<InputFreshness, crate::source::Cancelled> {
        let changed = |path: &AssetSourcePath, reason| {
            Ok(InputFreshness::Changed(FreshnessChange::new(path, reason)))
        };
        let mut unverified = None;
        for dependency in &self.dependencies {
            if stop() {
                return Err(crate::source::Cancelled);
            }
            let BakeInput::Imported {
                importer_version,
                import_target,
            } = &dependency.input
            else {
                continue;
            };
            let path = &dependency.path;
            let Some(meta) = files.record(path).and_then(AssetRecord::meta) else {
                return changed(path, "import sidecar is missing or invalid".into());
            };
            let importer = match live.importers.resolve(meta) {
                Ok(importer) => importer,
                Err(error) if live.inspecting => {
                    unverified.get_or_insert_with(|| format!("'{path}' requires {error}"));
                    continue;
                }
                Err(error) => return changed(path, error.to_string()),
            };
            if importer.version() != importer_version {
                return changed(
                    path,
                    format!(
                        "importer '{}' changed version from '{importer_version}' to '{}'",
                        importer.id(),
                        importer.version()
                    ),
                );
            }
            // A stock lighting input is identified by source, sidecar, companions and
            // adapter version above. Only target-dependent adapters also bind the bake
            // to a delivery platform and preset.
            if !crate::delivery::portable_bake_importer(importer) && live.target != import_target {
                return changed(
                    path,
                    format!(
                        "import target changed from '{import_target}' to '{}'",
                        live.target
                    ),
                );
            }
        }
        Ok(unverified.map_or(InputFreshness::Fresh, InputFreshness::Unverified))
    }
}

fn component_schema_hash(
    catalog: &ComponentSchemaCatalog,
    id: &ComponentTypeId,
) -> Option<SchemaHash> {
    if id.as_str() == Name::COMPONENT_ID {
        return Name::type_schema()
            .ok()
            .map(|schema| schema.postcard_schema_hash());
    }
    let schemas = catalog.components();
    let index = schemas
        .binary_search_by(|schema| schema.id().cmp(id))
        .ok()?;
    schemas[index]
        .supports_postcard()
        .then(|| schemas[index].postcard_schema_hash())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl SceneFiles<'_> {
    fn changed_sidecar(
        &self,
        path: &AssetSourcePath,
        id: AssetId,
        expected: &str,
    ) -> Option<FreshnessChange> {
        let Some(meta) = self.record(path).and_then(AssetRecord::meta) else {
            return Some(FreshnessChange::new(
                path,
                "dependency or its sidecar is missing or invalid",
            ));
        };
        if meta.id() != id
            || hash::hash_bytes(meta.as_ron().as_bytes()).to_hex().as_str() != expected
        {
            return Some(FreshnessChange::new(
                path.meta_path(),
                "import settings or identity changed",
            ));
        }
        None
    }
}

pub(super) fn manifest_path(path: &AssetSourcePath, baked: AssetId) -> String {
    let name = freshness_filename(baked);
    path.as_str()
        .rsplit_once('/')
        .map_or_else(|| name.clone(), |(parent, _)| format!("{parent}/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_manifest_fails_before_json_parsing() {
        let root = tempfile::tempdir().unwrap();
        let baked = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let path = AssetSourcePath::new("level.scene.ron").unwrap();
        std::fs::File::create(root.path().join(freshness_filename(baked)))
            .unwrap()
            .set_len(MAX_MANIFEST_BYTES + 1)
            .unwrap();
        let result = BakedSceneFreshness::read(root.path(), &path, baked);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::FileTooLarge));
    }

    #[test]
    fn dropping_a_recorded_content_digest_invalidates_the_manifest() {
        let authored_scene_id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let baked = crate::source::baked_scene_id(authored_scene_id).unwrap();
        let digest = hash::hash_bytes(b"fixture").to_hex().to_string();
        for input in [
            BakeInput::Prefab,
            BakeInput::Imported {
                importer_version: "1".into(),
                import_target: "fixture".into(),
            },
            BakeInput::Companion,
        ] {
            let mut manifest = BakedSceneFreshness {
                version: VERSION,
                domain: DOMAIN.into(),
                authored_scene_id,
                authored_document_id: authored_scene_id.to_string().parse().unwrap(),
                authored_scene_path: AssetSourcePath::new("assets/world.scene.ron").unwrap(),
                authored_scene_digest: digest.clone(),
                authored_scene_sidecar_digest: digest.clone(),
                dependencies: vec![BakeDependency {
                    path: AssetSourcePath::new("assets/input.fixture").unwrap(),
                    asset_id: "0193a100-1111-7000-8000-000000000002".parse().unwrap(),
                    digest: Some(digest.clone()),
                    sidecar_digest: digest.clone(),
                    input,
                }],
                stem_resolutions: BTreeSet::new(),
                component_schemas: Vec::new(),
                bake_options: BakeRecipe {
                    mode: BakeLightingMode::Indirect,
                    directional: false,
                    samples: 1,
                    bounces: 0,
                    atlas_size: 64,
                },
                bake_options_digest: String::new(),
                baked_output_digest: digest.clone(),
                pinned: false,
            };
            manifest.bake_options_digest = manifest.recipe_digest().unwrap();
            let mut json: serde_json::Value =
                serde_json::from_slice(&manifest.encode(baked).unwrap()).unwrap();
            json["dependencies"][0]
                .as_object_mut()
                .unwrap()
                .remove("digest")
                .unwrap();
            let stripped: BakedSceneFreshness = serde_json::from_value(json.clone()).unwrap();
            assert!(stripped.validate(baked).is_err());

            json.as_object_mut()
                .unwrap()
                .remove("authored_scene_digest")
                .unwrap();
            assert!(serde_json::from_value::<BakedSceneFreshness>(json).is_err());
        }
    }
}
