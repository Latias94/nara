use std::path::PathBuf;

use nara_asset::{IMAGE_IMPORTER, RAW_IMPORTER, SuffixClassification, source::content_digest};
use nara_core::{AssetId, identity::try_uuid_v7};
use serde::{Deserialize, Serialize};

use super::*;

// The asset codec is optional and its settings are deserialize-only. Keep the wire values
// explicit and round-trip them through the production importer in the shell tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ImageFilter {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ImageCompression {
    Rgba8,
    Bc4,
    Bc5,
    Bc7,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ContainerCompression {
    Auto,
    None,
    Lz4,
    Zstd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename = "ImageImportSettings")]
pub struct ImageSettings {
    pub srgb: bool,
    pub filter: ImageFilter,
    pub mipmaps: bool,
    pub compression: ImageCompression,
    pub normal_map: bool,
    pub premultiplied_alpha: bool,
    pub container_compression: ContainerCompression,
}

impl Default for ImageSettings {
    fn default() -> Self {
        Self {
            srgb: true,
            filter: ImageFilter::Nearest,
            mipmaps: false,
            compression: ImageCompression::Rgba8,
            normal_map: false,
            premultiplied_alpha: false,
            container_compression: ContainerCompression::Auto,
        }
    }
}

#[derive(Serialize)]
#[serde(rename = "AssetMeta")]
struct Sidecar<'a, T> {
    id: AssetId,
    importer: &'a str,
    settings: T,
}

fn encode<T: Serialize>(meta: Sidecar<'_, T>) -> Result<AssetMeta, AssetFileError> {
    let config = ron::ser::PrettyConfig::default().new_line("\n");
    let mut source =
        ron::ser::to_string_pretty(&meta, config).map_err(AssetMetaError::Serialize)?;
    source.push('\n');
    Ok(AssetMeta::from_ron(source)?)
}

pub(super) fn default_meta(path: &str) -> Result<AssetMeta, AssetFileError> {
    let importer = match classify_authoring_filename(path) {
        Some(SuffixClassification::Importer { importer, .. }) => importer,
        None => RAW_IMPORTER,
        _ => return Err(AssetFileError::InvalidPath(path.into())),
    };
    let id = AssetId::try_from_uuid(try_uuid_v7()?).map_err(io::Error::other)?;
    AssetMeta::generated(id, importer).map_err(|e| AssetMetaError::Serialize(e).into())
}

#[derive(Debug)]
pub struct AssetImportDraft {
    project: PathBuf,
    path: String,
    meta: AssetMeta,
    asset_path: String,
    asset_digest: [u8; 32],
    baseline: Option<[u8; 32]>,
    original: Option<ImageSettings>,
    image: Option<ImageSettings>,
}

impl AssetImportDraft {
    pub fn load(project: &Path, path: &str) -> Result<Self, AssetFileError> {
        let asset_path = project_path(project, path)?;
        let tx = AuthoringTransaction::new(project)?;
        let mut file = tx
            .open_input(&asset_path)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let asset_digest = nara_core::fs::journal::hash_file(&mut file)?.into();
        let bytes = tx
            .open_input(&format!("{asset_path}.meta"))?
            .map(|file| read_stream_bounded(file, 64 * 1024))
            .transpose()?;
        let classification = classify_authoring_filename(path);
        let meta = if let Some(bytes) = &bytes {
            parse_meta(bytes)?
        } else {
            default_meta(path)?
        };
        let image = if meta.importer() == IMAGE_IMPORTER
            && classification.is_some_and(|rule| rule.suffix() == "png")
        {
            Some(if meta.settings::<()>().is_ok() {
                ImageSettings::default()
            } else {
                meta.settings()
                    .map_err(|e| AssetFileError::Settings(e.to_string()))?
            })
        } else {
            None
        };
        Ok(Self {
            project: project.to_owned(),
            path: path.into(),
            meta,
            asset_path,
            asset_digest,
            baseline: bytes.as_deref().map(content_digest),
            original: image,
            image,
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn meta(&self) -> &AssetMeta {
        &self.meta
    }

    pub fn image(&self) -> Option<&ImageSettings> {
        self.image.as_ref()
    }

    pub fn image_mut(&mut self) -> Option<&mut ImageSettings> {
        self.image.as_mut()
    }

    pub fn is_dirty(&self) -> bool {
        self.original != self.image
    }

    pub fn can_apply(&self) -> bool {
        self.baseline.is_none() || self.is_dirty()
    }

    pub fn revert(&mut self) -> Result<(), AssetFileError> {
        *self = Self::load(&self.project, &self.path)?;
        Ok(())
    }

    pub fn apply(&mut self) -> Result<(), AssetFileError> {
        if !self.can_apply() {
            return Ok(());
        }
        let meta = match self.image {
            Some(settings) if settings.normal_map && settings.srgb => {
                return Err(AssetFileError::Settings(
                    "Normal maps require linear color".into(),
                ));
            }
            Some(settings) => encode(Sidecar {
                id: self.meta.id(),
                importer: self.meta.importer(),
                settings,
            })?,
            None => self.meta.clone(),
        };
        if project_path(&self.project, &self.path)? != self.asset_path {
            return Err(AssetFileError::Conflict(self.path.clone()));
        }
        let bytes = meta.as_ron().as_bytes();
        let mut tx = AuthoringTransaction::new(&self.project)?;
        let sidecar = format!("{}.meta", self.asset_path);
        tx.expect_digest(&self.asset_path, Some(self.asset_digest));
        tx.expect_digest(&sidecar, self.baseline);
        tx.push(TxOp::WriteFile {
            rel_path: sidecar,
            bytes: bytes.to_vec(),
            overwrite: self.baseline.is_some(),
        });
        tx.commit().map_err(|err| match err {
            err if err.is_pending_recovery() => AssetFileError::Transaction(err),
            TxError::Conflict(_) => AssetFileError::Conflict(self.path.clone()),
            other => other.into(),
        })?;
        self.baseline = Some(content_digest(bytes));
        self.meta = meta;
        self.original = self.image;
        Ok(())
    }
}
