//! Spine export settings use a source-relative atlas. Normal overrides are atlas-relative,
//! keyed by the page name, or a single `normal_map` for a one-page atlas.
use std::collections::{BTreeMap, BTreeSet};

use crate::import_2d::resolve_image_path;
use nara_asset::{
    AssetId, AssetImporter, AssetProductRef, AssetSourcePath, CookedSpine2d, CookedSpinePage,
    IMAGE_IMPORTER, ImportContext, ImportDependencyIo, ImportError, ImportedBundle, NpakEntryKind,
    SPINE_EXTENSIONS, SPINE_IMPORTER, SuffixClassification, classify_authoring_filename,
    image::inspect_png_dimensions,
};
use nara_spine2d::{
    LoadLimits, SpineAsset,
    spine2d::{Atlas, SkelEncodeOptions},
};

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    atlas: Option<String>,
    normal_map: Option<String>,
    normal_maps: BTreeMap<String, String>,
}

pub(crate) struct Spine2dImporter;

pub(crate) struct PagePaths {
    pub texture: AssetSourcePath,
    pub normal: AssetSourcePath,
    explicit: bool,
}

pub(crate) struct Export {
    binary: bool,
    atlas_text: String,
    atlas: Atlas,
    pub pages: Vec<PagePaths>,
}

fn relative(entry: &str, path: &str) -> Result<AssetSourcePath, ImportError> {
    resolve_image_path(entry, path).map_err(ImportError::adapter)
}

fn read(io: &ImportDependencyIo, path: &str, limit: usize) -> Result<Vec<u8>, ImportError> {
    io.read_path(path, limit)
        .map_err(|source| ImportError::ResolveDependency {
            path: path.into(),
            source,
        })
}

pub(crate) fn export(
    ctx: &ImportContext<'_>,
    io: &ImportDependencyIo,
) -> Result<Export, ImportError> {
    let entry = io.entry_path();
    let Some(SuffixClassification::Importer {
        importer: SPINE_IMPORTER,
        suffix,
        ..
    }) = classify_authoring_filename(entry)
    else {
        return Err(ImportError::adapter(
            "expected a Spine JSON or binary export",
        ));
    };
    let mut settings: Settings = ctx.settings()?;
    let path = match settings.atlas {
        Some(path) => relative(entry, &path)?.to_string(),
        None => format!("{}atlas", &entry[..entry.len() - suffix.len()]),
    };
    let limits = LoadLimits::default();
    let atlas_text = String::from_utf8(read(io, &path, limits.max_atlas_bytes)?)
        .map_err(ImportError::adapter)?;
    let atlas =
        Atlas::parse_with_limits(&atlas_text, &limits.runtime).map_err(ImportError::adapter)?;
    if settings.normal_map.is_some()
        && (atlas.pages().len() != 1 || !settings.normal_maps.is_empty())
    {
        return Err(ImportError::adapter(
            "use normal_maps alone for per-page overrides",
        ));
    }
    let mut pages = Vec::with_capacity(atlas.pages().len());
    for page in atlas.pages() {
        let texture = relative(&path, &page.texture_path)?;
        let configured = settings
            .normal_map
            .take()
            .or_else(|| settings.normal_maps.remove(&page.texture_path));
        let normal = match &configured {
            Some(name) => relative(&path, name)?,
            None => {
                let name = texture.as_str();
                let stem = name
                    .rsplit_once('.')
                    .filter(|(_, ext)| !ext.contains('/'))
                    .map_or(name, |(stem, _)| stem);
                AssetSourcePath::new(format!("{stem}_normal.png")).map_err(ImportError::adapter)?
            }
        };
        pages.push(PagePaths {
            texture,
            normal,
            explicit: configured.is_some(),
        });
    }
    if let Some(name) = settings.normal_maps.keys().next() {
        return Err(ImportError::adapter(format!(
            "unknown Spine atlas page '{name}'"
        )));
    }
    Ok(Export {
        binary: suffix == "skel",
        atlas_text,
        atlas,
        pages,
    })
}

fn image(io: &ImportDependencyIo, path: &AssetSourcePath) -> Result<AssetId, ImportError> {
    let meta = io.resolve_path_with_meta(path.as_str()).map_err(|source| {
        ImportError::ResolveDependency {
            path: path.to_string(),
            source,
        }
    })?;
    if meta.importer() != IMAGE_IMPORTER {
        return Err(ImportError::adapter(format!(
            "expected image at '{path}', found {}",
            meta.importer()
        )));
    }
    Ok(meta.id())
}

// A failed dependency read would discard the whole manifest. Check registration before
// opening optional files, and include the candidate set in the disk cache key.
fn registered_normals(io: &ImportDependencyIo) -> BTreeSet<&str> {
    let prefix = io.scope_prefix();
    io.catalog_paths()
        .filter_map(|path| {
            let path = path.as_str();
            let name = if prefix.is_empty() {
                path
            } else {
                path.strip_prefix(prefix)?.strip_prefix('/')?
            };
            name.ends_with("_normal.png").then_some(name)
        })
        .collect()
}

impl AssetImporter for Spine2dImporter {
    fn id(&self) -> &str {
        SPINE_IMPORTER
    }
    fn version(&self) -> &str {
        "nara.spine2d.nspn.v1"
    }
    fn extensions(&self) -> &[&str] {
        SPINE_EXTENSIONS
    }
    fn source_limit(&self) -> usize {
        LoadLimits::default().max_binary_bytes
    }

    fn cache_settings_fingerprint(
        &self,
        ctx: &ImportContext<'_>,
    ) -> Result<Option<u64>, ImportError> {
        let io = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
        let mut hash = blake3::Hasher::new();
        for name in registered_normals(&io) {
            hash.update(name.as_bytes()).update(&[0]);
        }
        let mut bytes = [0; 8];
        hash.finalize_xof().fill(&mut bytes);
        Ok(Some(u64::from_le_bytes(bytes)))
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let io = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
        let export = export(ctx, &io)?;
        let limits = LoadLimits::default();
        let skel_bytes = if export.binary {
            SpineAsset::parse_skel(bytes, limits).map_err(ImportError::adapter)?;
            bytes.to_vec()
        } else {
            let json = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
            SpineAsset::cook_json_to_skel(json, limits, SkelEncodeOptions::default())
                .map_err(ImportError::adapter)?
        };
        let normals = registered_normals(&io);
        let mut pages = Vec::with_capacity(export.pages.len());
        let mut dependencies = BTreeSet::new();
        for (page, paths) in export.atlas.pages().iter().zip(export.pages) {
            let texture = image(&io, &paths.texture)?;
            let normal_map = (paths.explicit || normals.contains(paths.normal.as_str()))
                .then(|| image(&io, &paths.normal))
                .transpose()?;
            let (width, height) = if page.width == 0 || page.height == 0 {
                let png = read(
                    &io,
                    paths.texture.as_str(),
                    ImportDependencyIo::MAX_FILE_BYTES,
                )?;
                let size = inspect_png_dimensions(&png).map_err(ImportError::adapter)?;
                (size.width, size.height)
            } else {
                (page.width, page.height)
            };
            let binding = CookedSpinePage {
                texture,
                normal_map,
                width,
                height,
                pma: page.pma,
            };
            dependencies.extend(binding.images().map(AssetProductRef::primary));
            pages.push(binding);
        }
        let cooked = CookedSpine2d {
            skel_bytes,
            atlas_text: export.atlas_text,
            pages,
        };
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            NpakEntryKind::Spine2d,
            cooked.encode_cooked().map_err(ImportError::adapter)?,
            dependencies.into_iter().collect(),
        ))
    }
}
