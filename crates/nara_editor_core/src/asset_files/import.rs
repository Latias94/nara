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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum ImageCompression {
    #[default]
    Rgba8,
    Bc4,
    Bc5,
    Bc7,
    Auto,
}

// Unified wire parser for all desktop and mobile compression values so malformed sidecars
// report the actual field error instead of blaming a desktop codec against a mobile-only enum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
enum WireImageCompression {
    #[default]
    Rgba8,
    Bc4,
    Bc5,
    Bc7,
    Etc2Rgb8,
    Etc2Rgba8,
    Astc4x4,
    Auto,
}

impl WireImageCompression {
    fn split(self) -> (ImageCompression, Option<MobileCompression>) {
        match self {
            Self::Rgba8 => (ImageCompression::Rgba8, None),
            Self::Bc4 => (ImageCompression::Bc4, None),
            Self::Bc5 => (ImageCompression::Bc5, None),
            Self::Bc7 => (ImageCompression::Bc7, None),
            Self::Auto => (ImageCompression::Auto, None),
            Self::Astc4x4 => (ImageCompression::Auto, Some(MobileCompression::Astc4x4)),
            Self::Etc2Rgb8 => (ImageCompression::Auto, Some(MobileCompression::Etc2Rgb8)),
            Self::Etc2Rgba8 => (ImageCompression::Auto, Some(MobileCompression::Etc2Rgba8)),
        }
    }
}

// The native inspector cycles through a closed set of desktop choices. Preserve a
// mobile sidecar's original codec when editing unrelated fields through that inspector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
enum MobileCompression {
    #[default]
    Astc4x4,
    Etc2Rgb8,
    Etc2Rgba8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ContainerCompression {
    Auto,
    None,
    Lz4,
    Zstd,
}

/// Mutually exclusive color/usage intent for an authored image import sidecar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageColorUsage {
    Srgb { premultiplied_alpha: bool },
    Linear { premultiplied_alpha: bool },
    NormalMap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename = "ImageImportSettings")]
pub struct ImageSettingsFields<C> {
    pub srgb: bool,
    pub filter: ImageFilter,
    pub mipmaps: bool,
    pub compression: C,
    pub alpha_cutoff: Option<u8>,
    pub alpha_edge_dilation: Option<u8>,
    pub normal_map: bool,
    pub premultiplied_alpha: bool,
    pub container_compression: ContainerCompression,
}

pub type ImageSettings = ImageSettingsFields<ImageCompression>;

impl<C> ImageSettingsFields<C> {
    fn with_compression<T>(self, compression: T) -> ImageSettingsFields<T> {
        ImageSettingsFields {
            srgb: self.srgb,
            filter: self.filter,
            mipmaps: self.mipmaps,
            compression,
            alpha_cutoff: self.alpha_cutoff,
            alpha_edge_dilation: self.alpha_edge_dilation,
            normal_map: self.normal_map,
            premultiplied_alpha: self.premultiplied_alpha,
            container_compression: self.container_compression,
        }
    }
}

impl ImageSettings {
    /// Validates mutually exclusive color/normal-map/alpha combinations before persisting.
    pub const fn validate(&self) -> Result<(), &'static str> {
        if let Some(code) = self.alpha_cutoff {
            if code == 0 || code == 255 {
                return Err("alpha_cutoff must be in 1..=254");
            }
            if !self.mipmaps {
                return Err("alpha_cutoff requires mipmaps: true");
            }
            if matches!(
                self.compression,
                ImageCompression::Bc4 | ImageCompression::Bc5
            ) {
                return Err("Cutouts require a format that preserves alpha");
            }
        }
        if self.premultiplied_alpha && self.alpha_edge_dilation.is_some() {
            return Err("Transparent RGB dilation requires straight alpha");
        }
        if self.premultiplied_alpha && matches!(self.compression, ImageCompression::Bc4) {
            return Err("Bc4 discards alpha and cannot encode premultiplied alpha");
        }
        if self.normal_map && self.srgb {
            return Err("Normal maps require linear color");
        }
        if self.normal_map && self.premultiplied_alpha {
            return Err("Normal maps cannot use premultiplied alpha");
        }
        Ok(())
    }

    /// Projects the wire fields into a closed color/usage intent enum.
    pub const fn usage(&self) -> Result<ImageColorUsage, &'static str> {
        if let Err(error) = self.validate() {
            return Err(error);
        }
        Ok(if self.normal_map {
            ImageColorUsage::NormalMap
        } else if self.srgb {
            ImageColorUsage::Srgb {
                premultiplied_alpha: self.premultiplied_alpha,
            }
        } else {
            ImageColorUsage::Linear {
                premultiplied_alpha: self.premultiplied_alpha,
            }
        })
    }

    /// Updates `srgb`, `normal_map`, and `premultiplied_alpha` atomically to a valid usage.
    pub fn set_usage(&mut self, usage: ImageColorUsage) {
        match usage {
            ImageColorUsage::Srgb {
                premultiplied_alpha,
            } => {
                self.srgb = true;
                self.normal_map = false;
                self.premultiplied_alpha = premultiplied_alpha;
            }
            ImageColorUsage::Linear {
                premultiplied_alpha,
            } => {
                self.srgb = false;
                self.normal_map = false;
                self.premultiplied_alpha = premultiplied_alpha;
            }
            ImageColorUsage::NormalMap => {
                self.srgb = false;
                self.normal_map = true;
                self.premultiplied_alpha = false;
            }
        }
    }
}

impl<C: Default> Default for ImageSettingsFields<C> {
    fn default() -> Self {
        Self {
            srgb: true,
            filter: ImageFilter::Nearest,
            mipmaps: false,
            compression: C::default(),
            alpha_cutoff: None,
            alpha_edge_dilation: None,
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
    Ok(AssetMeta::generated(id, importer)?)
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
    original_mobile: Option<MobileCompression>,
    mobile: Option<MobileCompression>,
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
        let mut mobile = None;
        let image = if meta.importer() == IMAGE_IMPORTER
            && classification.is_some_and(|rule| rule.suffix() == "png")
        {
            Some(if meta.settings::<()>().is_ok() {
                ImageSettings::default()
            } else {
                let parsed = meta
                    .settings::<ImageSettingsFields<WireImageCompression>>()
                    .map_err(|e| AssetFileError::Settings(e.to_string()))?;
                let (compression, preserved_mobile) = parsed.compression.split();
                mobile = preserved_mobile;
                parsed.with_compression(compression)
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
            original_mobile: mobile,
            mobile,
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

    /// Drops any preserved mobile-only codec so `ImageCompression::Auto` persists as `Auto`.
    pub fn clear_mobile_compression(&mut self) {
        self.mobile = None;
    }

    fn effective_mobile(&self) -> Option<MobileCompression> {
        self.mobile.filter(|_| {
            self.image
                .is_some_and(|settings| settings.compression == ImageCompression::Auto)
        })
    }

    /// Validates the full draft, including preserved mobile codecs such as `Etc2Rgb8`.
    pub fn validate(&self) -> Result<(), &'static str> {
        let Some(settings) = self.image else {
            return Ok(());
        };
        settings.validate()?;
        if self.effective_mobile() == Some(MobileCompression::Etc2Rgb8)
            && settings.alpha_cutoff.is_some()
        {
            return Err("Etc2Rgb8 discards cutout alpha");
        }
        Ok(())
    }

    pub fn is_dirty(&self) -> bool {
        self.original != self.image || self.original_mobile != self.effective_mobile()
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
        self.validate()
            .map_err(|message| AssetFileError::Settings(message.into()))?;
        let meta = match self.image {
            Some(settings) => {
                let id = self.meta.id();
                let importer = self.meta.importer();
                if let Some(codec) = self.effective_mobile() {
                    encode(Sidecar {
                        id,
                        importer,
                        settings: settings.with_compression(codec),
                    })?
                } else {
                    encode(Sidecar {
                        id,
                        importer,
                        settings,
                    })?
                }
            }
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
        self.mobile = self.effective_mobile();
        self.original_mobile = self.mobile;
        self.original = self.image;
        Ok(())
    }
}
