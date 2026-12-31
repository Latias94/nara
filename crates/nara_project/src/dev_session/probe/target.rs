use super::*;

pub(super) fn normalize_joined_path(base: &Path, rel: impl AsRef<Path>) -> PathBuf {
    let joined = join_native_path(base, rel);
    CanonicalPath::resolve(&joined).map_or(joined, CanonicalPath::into_path_buf)
}

/// Resolves a user-supplied asset probe target consistently across CLI and MCP:
/// checks `<project>/<path>` first, then falls back to `<project>/<assets_dir>/<path>`
/// for relative paths when not already found at the project root.
pub fn resolve_probe_target(project: &Path, path: &str, assets_dir: Option<&str>) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return candidate.to_path_buf();
    }
    let direct = normalize_joined_path(project, candidate);
    if direct.exists() {
        return direct;
    }
    if let Some(assets_dir) = assets_dir {
        let assets_root = normalize_joined_path(project, assets_dir);
        let under_assets = normalize_joined_path(&assets_root, candidate);
        if under_assets.exists() {
            return under_assets;
        }
    }
    direct
}

/// Whether the isolated probe has a handler for this source format.
pub fn is_probable_media_path(path: &str) -> bool {
    capability(classify_authoring_filename(path)).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeCapability {
    Graph,
    Image,
    Audio,
    Gltf { binary: bool },
    Mesh(&'static str),
    Animation(AnimationSource),
}

// An importer can own several formats with different levels of probe support.
pub(super) fn capability(
    classification: Option<SuffixClassification<'static>>,
) -> Option<ProbeCapability> {
    use ProbeCapability as Probe;
    use nara_asset_core as asset;
    match classification? {
        SuffixClassification::UnsupportedDiscovery { suffix: "ktx2" } => Some(Probe::Image),
        SuffixClassification::Importer {
            importer,
            suffix,
            primary_kind: Some(_),
        } => match importer {
            asset::SHADER_GRAPH_IMPORTER | asset::VFX_GRAPH_IMPORTER => Some(Probe::Graph),
            asset::IMAGE_IMPORTER | asset::HDR_IMAGE_IMPORTER => Some(Probe::Image),
            asset::AUDIO_IMPORTER => Some(Probe::Audio),
            asset::MODEL_IMPORTER => match suffix {
                "glb" | "gltf" => Some(Probe::Gltf {
                    binary: suffix == "glb",
                }),
                "obj" | "ply" | "stl" => Some(Probe::Mesh(suffix)),
                _ => None,
            },
            asset::SPRITE_ANIMATION_IMPORTER | asset::ASEPRITE_IMPORTER => {
                Some(Probe::Animation(AnimationSource::Sprite(suffix)))
            }
            asset::PROPERTY_ANIMATION_IMPORTER
            | asset::ANIMATION_GRAPH_IMPORTER
            | asset::TIMELINE_IMPORTER => Some(Probe::Animation(AnimationSource::Property(suffix))),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn project_root(request: &ProbeRequest) -> io::Result<Option<CanonicalPath>> {
    request
        .project_root
        .as_deref()
        .map(|root| {
            let path = CanonicalPath::resolve_existing(Path::new(root))?;
            if !path.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            Ok(path)
        })
        .transpose()
}

pub(super) fn resolve_target_path(request: &ProbeRequest) -> PathBuf {
    let raw = PathBuf::from(&request.path);
    if raw.is_absolute() {
        raw
    } else if let Some(root) = &request.project_root {
        join_native_path(Path::new(root), raw)
    } else {
        raw
    }
}

pub(super) fn detect_kind(path: &str, classification: Option<SuffixClassification<'_>>) -> String {
    if let Some(classification) = classification {
        return match classification {
            SuffixClassification::Importer { importer, .. } => importer.to_owned(),
            SuffixClassification::RequiresExplicitMeta { suffix, .. } => {
                format!("ambiguous.{suffix}")
            }
            SuffixClassification::UnsupportedDiscovery { suffix } => format!("external.{suffix}"),
        };
    }
    path.rsplit('.')
        .next()
        .map(|ext| format!("raw.{}", ext.to_ascii_lowercase()))
        .unwrap_or_else(|| "unknown".into())
}
