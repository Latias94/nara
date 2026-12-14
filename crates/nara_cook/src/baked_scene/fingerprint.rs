use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    io::{self, BufReader, Read as _},
    path::Path,
};

use nara_asset::{AssetRecord, AssetSourcePath, ProjectAssetDatabase, source::SourceDirectory};
use nara_core::AssetId;
use serde::{Deserialize, Serialize};

use super::{BAKED_SCENE_IMPORT_VERSION, SceneFiles, SceneFreshness, freshness_filename};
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

impl BakeRecipe {
    fn digest(self, dependencies: &[BakeDependency]) -> String {
        let mut hash = blake3::Hasher::new_derive_key(DOMAIN);
        hash.update(BAKED_SCENE_IMPORT_VERSION.as_bytes());
        hash.update(&[0]);
        let mode = match self.mode {
            BakeLightingMode::Indirect => 0,
            BakeLightingMode::Static => 1,
            BakeLightingMode::MixedShadowmask => 2,
        };
        hash.update(&[mode, u8::from(self.directional)]);
        for value in [self.samples, self.bounces, self.atlas_size] {
            hash.update(&value.to_le_bytes());
        }
        for dependency in dependencies {
            if let Some(version) = &dependency.importer_version {
                for field in [dependency.path.as_str(), version.as_str()] {
                    hash.update(&(field.len() as u64).to_le_bytes());
                    hash.update(field.as_bytes());
                }
            }
        }
        hash.finalize().to_hex().to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BakeDependency {
    pub(crate) path: AssetSourcePath,
    pub(crate) asset_id: AssetId,
    /// Absent when an importer only resolved the companion's identity or sidecar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest: Option<String>,
    pub(crate) sidecar_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) importer_version: Option<String>,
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
        digest: blake3::Hash,
    ) -> Result<(), String> {
        self.record(BakeDependency {
            path: asset.record().path().clone(),
            asset_id: asset.id(),
            digest: Some(digest.to_hex().to_string()),
            sidecar_digest: blake3::hash(asset.meta().as_ron().as_bytes())
                .to_hex()
                .to_string(),
            importer_version: Some("nara.prefab.nprf.v1".into()),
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
                    || current
                        .importer_version
                        .as_ref()
                        .zip(dependency.importer_version.as_ref())
                        .is_some_and(|(old, new)| old != new)
                {
                    return Err(format!(
                        "bake input '{}' changed while it was being read",
                        current.path
                    ));
                }
                current.digest = current.digest.take().or(dependency.digest);
                current.importer_version = current
                    .importer_version
                    .take()
                    .or(dependency.importer_version);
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
    pub authored_scene_path: AssetSourcePath,
    pub authored_scene_digest: String,
    authored_scene_sidecar_digest: String,
    dependencies: Vec<BakeDependency>,
    stem_resolutions: BTreeSet<StemResolution>,
    bake_options: BakeRecipe,
    bake_options_digest: String,
    pub baked_output_digest: String,
    #[serde(default)]
    pub pinned: bool,
}

impl BakedSceneFreshness {
    pub fn new(
        authored: IndexedAsset<'_>,
        digest: blake3::Hash,
        inputs: BakeDependencies,
        recipe: BakeRecipe,
        output: &[u8],
        pinned: bool,
    ) -> Self {
        let dependencies: Vec<_> = inputs.files.into_values().collect();
        Self {
            version: VERSION,
            domain: DOMAIN.into(),
            authored_scene_id: authored.id(),
            authored_scene_path: authored.record().path().clone(),
            authored_scene_digest: digest.to_hex().to_string(),
            authored_scene_sidecar_digest: blake3::hash(authored.meta().as_ron().as_bytes())
                .to_hex()
                .to_string(),
            bake_options_digest: recipe.digest(&dependencies),
            dependencies,
            stem_resolutions: inputs.stems,
            bake_options: recipe,
            baked_output_digest: blake3::hash(output).to_hex().to_string(),
            pinned,
        }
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
        let file = directory.open_file(&freshness_filename(baked))?;
        if file.metadata()?.len() > MAX_MANIFEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "baked scene freshness manifest exceeds the byte limit",
            ));
        }
        let manifest: Self =
            serde_json::from_reader(BufReader::new(file.take(MAX_MANIFEST_BYTES)))?;
        manifest.validate(baked)?;
        Ok(manifest)
    }

    fn validate(&self, baked: AssetId) -> io::Result<()> {
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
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
        if self.bake_options_digest != self.bake_options.digest(&self.dependencies) {
            return Err(invalid("bake options do not match their recorded digest"));
        }
        Ok(())
    }

    pub(super) fn changed_input(
        &self,
        files: &SceneFiles<'_>,
        authored: Option<&AssetRecord>,
        authored_digest: Option<&str>,
    ) -> Option<SceneFreshness> {
        let path = &self.authored_scene_path;
        if authored.is_none_or(|record| record.path() != path) {
            return Some(SceneFreshness::stale(
                path,
                "authored scene is missing, moved, or has a different identity",
            ));
        }
        if let Some(change) = files.changed_sidecar(
            path,
            self.authored_scene_id,
            &self.authored_scene_sidecar_digest,
        ) {
            return Some(change);
        }
        if authored_digest != Some(&self.authored_scene_digest) {
            return Some(SceneFreshness::stale(
                path,
                "authored scene bytes changed or could not be read",
            ));
        }
        for dependency in &self.dependencies {
            let path = &dependency.path;
            if let Some(change) =
                files.changed_sidecar(path, dependency.asset_id, &dependency.sidecar_digest)
            {
                return Some(change);
            }
            if let Some(expected) = &dependency.digest {
                match files.digest(dependency.asset_id) {
                    Ok(digest) if digest == *expected => {}
                    Ok(_) => return Some(SceneFreshness::stale(path, "source bytes changed")),
                    Err(error) => return Some(SceneFreshness::stale(path, error.to_string())),
                }
            } else if let Err(error) = files.source.open_verified_asset(dependency.asset_id) {
                return Some(SceneFreshness::stale(path, error.to_string()));
            }
        }
        self.stem_resolutions
            .iter()
            .find(|lookup| !lookup.matches(files.database))
            .map(|lookup| {
                SceneFreshness::stale(
                    &lookup.resolved,
                    format!("companion lookup changed for '{}'", lookup.stem),
                )
            })
    }
}

impl SceneFiles<'_> {
    fn changed_sidecar(
        &self,
        path: &AssetSourcePath,
        id: AssetId,
        expected: &str,
    ) -> Option<SceneFreshness> {
        let Some(meta) = self.record(path).and_then(AssetRecord::meta) else {
            return Some(SceneFreshness::stale(
                path,
                "dependency or its sidecar is missing or invalid",
            ));
        };
        if meta.id() != id || blake3::hash(meta.as_ron().as_bytes()).to_hex().as_str() != expected {
            return Some(SceneFreshness::stale(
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
