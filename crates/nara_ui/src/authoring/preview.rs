use super::*;
use crate::{UiDocument, document::BundleProgram, mounted_asset::UiResources};
use nara_asset::image::{ImageAsset, ImageColorSpace};

/// Mount the first exported component with project-local assets and keep compiler warnings.
pub fn compile_fret_project_for_preview(
    entry: &str,
    read: impl Fn(&str) -> io::Result<Option<Vec<u8>>>,
) -> Result<(UiDocument, Vec<FretDiagnosticEntry>), FretCompileDiagnosticsError> {
    let (result, diagnostics, read_source) =
        compile_project(entry, None, &read, |pkg, compiled, files, atlases| {
            let bytes = compiled
                .fretb
                .as_deref()
                .ok_or_else(|| io::Error::other("missing Fret image"))?;
            let image =
                FretBundle::from_fretb(bytes, &Default::default()).map_err(io::Error::other)?;
            let bindings = host_bindings(pkg, entry, compiled, bytes).map_err(io::Error::other)?;
            let template = image
                .entry_names()
                .map_err(io::Error::other)?
                .into_iter()
                .filter(|name| {
                    !compiled
                        .internal_row_entries
                        .iter()
                        .any(|row| row == name.as_str())
                })
                .min()
                .ok_or_else(|| io::Error::other("no exported Fret component"))?
                .to_string();
            let resources = preview_resources(compiled, &files.borrow(), atlases, &read)
                .map_err(io::Error::other)?;
            let program = BundleProgram {
                image,
                bindings: Arc::new(bindings),
                internal_row_entries: compiled.internal_row_entries.clone().into(),
            };
            UiDocument::with_resources(program, &template, Arc::new(resources))
                .map_err(io::Error::other)
        });
    if read_source.is_none()
        && !diagnostics
            .iter()
            .any(|d| d.severity == FretDiagnosticSeverity::Error)
        && let Ok(document) = result
    {
        return Ok((document, diagnostics));
    }
    Err(FretCompileDiagnosticsError {
        diagnostics,
        read_source: read_source.or_else(|| result.err()),
    })
}

fn preview_resources(
    compiled: &CompileOutput,
    files: &PackageFiles,
    atlases: &BTreeMap<String, String>,
    read: &impl Fn(&str) -> io::Result<Option<Vec<u8>>>,
) -> Result<UiResources, ImportError> {
    for (path, bytes) in files {
        if is_document(path.as_str()) && !path.as_str().starts_with("@fret_ui/") {
            visit_materials(path, bytes, |name, error| {
                Err(error(&format!(
                    "'{name}' requires a runtime UI shader and cannot be previewed"
                )))
            })?;
        }
    }
    let load = |name: &str| {
        read(name)
            .map_err(|e| ImportError::adapter(format!("{name}: {e}")))?
            .ok_or_else(|| ImportError::adapter(format!("missing preview resource '{name}'")))
    };
    let image = |name: &str| {
        ImageAsset::from_png(&load(name)?, ImageColorSpace::Srgb)
            .map(Arc::new)
            .map_err(|e| ImportError::adapter(format!("{name}: {e}")))
    };
    let mut resources = UiResources::default();
    let mut pages = BTreeMap::new();
    for path in project_resources(compiled, atlases) {
        match referenced_kind(path)? {
            Some(NpakEntryKind::Image) => {
                resources.images.insert(path.to_owned(), image(path)?);
            }
            Some(NpakEntryKind::FretAtlas) => {
                if resources.atlases.contains_key(path) {
                    continue;
                }
                let atlas = build_atlas(path, &load(path)?, |name| {
                    if let Some(id) = pages.get(name) {
                        return Ok(*id);
                    }
                    // Transient product keys tie atlas pages to this mount only.
                    let uuid = nara_core::identity::try_uuid_v7().map_err(ImportError::adapter)?;
                    let id = AssetProductRef::primary(
                        nara_core::AssetId::try_from_uuid(uuid).map_err(ImportError::adapter)?,
                    );
                    resources.pages.insert(id, image(name)?);
                    pages.insert(name.to_owned(), id);
                    Ok(id)
                })?;
                for page in atlas.pages() {
                    if resources.pages[&page.image].extent() != page.size {
                        return Err(ImportError::adapter(format!(
                            "atlas page size mismatch in '{path}'"
                        )));
                    }
                }
                resources.atlases.insert(path.to_owned(), atlas);
            }
            Some(NpakEntryKind::Font) => {
                resources.fonts.insert(
                    path.to_owned(),
                    crate::FontFace::from_bytes(load(path)?, 0).map_err(ImportError::adapter)?,
                );
            }
            _ => {
                return Err(ImportError::adapter(format!(
                    "unsupported preview resource '{path}'"
                )));
            }
        }
    }
    Ok(resources)
}
