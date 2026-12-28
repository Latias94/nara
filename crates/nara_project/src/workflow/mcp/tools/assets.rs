use std::{
    io::{self, Read, Write},
    path::Path,
};

use nara_asset::{
    AssetSourcePath, FRET_SHADER_IMPORTER, POST_PROCESS_SHADER_IMPORTER, SHADER_2D_IMPORTER,
    SHADER_3D_IMPORTER, SHADER_LIB_IMPORTER, image::inspect_png_dimensions,
};
use nara_cook::{
    import_2d::import_aseprite_json,
    source::{Inspection, InspectionMode, inspection_catalog},
    sprite_atlas::{
        MAX_OUTPUT_BYTES, MAX_SPRITES, SpriteAtlasInput, SpriteAtlasPackConfig, SpriteDecodeBudget,
        pack_sprite_atlas,
    },
};
use nara_core::fs::SafeDir;
use serde::Deserialize;
use serde_json::json;

use super::{ToolControl, ToolOutput};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AtlasOptions {
    inputs: Vec<String>,
    out: String,
}

pub(super) fn sprite_atlas(
    project: &Path,
    options: AtlasOptions,
    control: &ToolControl<'_>,
) -> ToolOutput {
    const { assert!(MAX_SPRITES >= 32) };
    if !(1..=32).contains(&options.inputs.len()) {
        return ToolOutput::invalid("Specify 1 to 32 sprite inputs");
    }
    // Check the whole batch before decoding any pixels. Reopen each source so the
    // encoded inputs do not have to coexist with the decoded atlas in memory.
    let mut preflight = SpriteDecodeBudget::default();
    for path in &options.inputs {
        if control.stop() {
            return ToolOutput::unsupported("Atlas packing was interrupted.");
        }
        let bytes = match read(project, path, 16 * 1024 * 1024) {
            Ok(bytes) => bytes,
            Err(error) => return asset_error(error),
        };
        let extent = match inspect_png_dimensions(&bytes) {
            Ok(extent) => extent,
            Err(error) => return asset_error(error),
        };
        if let Err(error) = preflight.reserve(extent) {
            return asset_error(format!(
                "Cumulative RGBA8 input exceeds the {MAX_OUTPUT_BYTES}-byte atlas budget at {path}: {error}"
            ));
        }
    }
    // Budget::decode checks the remaining bytes again before allocation if a file changed.
    let mut budget = SpriteDecodeBudget::default();
    let mut inputs = Vec::with_capacity(options.inputs.len());
    for path in options.inputs {
        if control.stop() {
            return ToolOutput::unsupported("Atlas packing was interrupted.");
        }
        let bytes = match read(project, &path, 16 * 1024 * 1024) {
            Ok(bytes) => bytes,
            Err(error) => return asset_error(error),
        };
        let image = match budget.decode(&bytes) {
            Ok(image) => image,
            Err(error) => return asset_error(error),
        };
        let size = image.extent();
        inputs.push(SpriteAtlasInput::new(
            path,
            size.width,
            size.height,
            image.pixels().to_vec(),
        ));
    }
    let config = SpriteAtlasPackConfig {
        max_pages: 1,
        ..SpriteAtlasPackConfig::default()
    };
    let atlas = match pack_sprite_atlas(&inputs, config) {
        Ok(atlas) => atlas,
        Err(error) => return asset_error(error),
    };
    let page = &atlas.pages[0];
    let result = (|| -> io::Result<()> {
        let bytes = page.to_png().map_err(io::Error::other)?;
        let (directory, name) = parent(project, &options.out)?;
        let mut staged = directory.stage_file(true)?;
        staged.file().write_all(&bytes)?;
        staged.file().sync_all()?;
        if control.stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        staged.publish(&name, false)
    })();
    match result {
        Ok(()) => {
            let sprites = atlas.entries.iter().map(|(name, sprite)| json!({ "name":name, "rect":sprite.pixel_rect, "source_size":sprite.original_size })).collect::<Vec<_>>();
            ToolOutput::report(
                &json!({"out":options.out, "size":[page.width, page.height], "sprites":sprites}),
                &[],
            )
        }
        Err(error) => asset_error(error),
    }
}

pub(super) fn sprite_slice(project: &Path, path: &str) -> ToolOutput {
    let bytes = match read(project, path, 32 * 1024 * 1024) {
        Ok(bytes) => bytes,
        Err(error) => return asset_error(error),
    };
    match import_aseprite_json(&bytes) {
        Ok(sheet) => {
            let slices = sheet.slices.iter().map(|slice| json!({"name":slice.name, "frame":slice.frame, "rect":slice.bounds,"pivot":slice.pivot})).collect::<Vec<_>>();
            ToolOutput::report(
                &json!({"path":path,"sheet_size":sheet.sheet_size,"slices":slices}),
                &[],
            )
        }
        Err(error) => asset_error(error),
    }
}

pub(super) fn shader_check(project: &Path, target: &str, control: &ToolControl<'_>) -> ToolOutput {
    let index = match Inspection::open_metadata_only(project) {
        Ok(index) => index,
        Err(error) => return ToolOutput::from_diagnostics(error.diagnostics()),
    };
    let asset = match index.resolve(target) {
        Ok(asset) => asset,
        Err(error) => return ToolOutput::from_diagnostics(error.diagnostics()),
    };
    if !matches!(
        asset.meta().importer(),
        SHADER_2D_IMPORTER
            | SHADER_3D_IMPORTER
            | nara_asset::SHADER_GRAPH_IMPORTER
            | nara_asset::VFX_GRAPH_IMPORTER
            | POST_PROCESS_SHADER_IMPORTER
            | FRET_SHADER_IMPORTER
    ) {
        return if asset.meta().importer() == SHADER_LIB_IMPORTER {
            ToolOutput::unsupported("Check a shader entry point that imports this library.")
        } else {
            ToolOutput::invalid("The target is not a shader entry point")
        };
    }
    let mut diagnostics = Vec::new();
    let catalog = match inspection_catalog(project, &mut diagnostics) {
        Ok(catalog) => catalog,
        Err(error) => return ToolOutput::from_diagnostics(error.diagnostics()),
    };
    match index.inspect_dependencies(
        None,
        &[asset],
        Some(&catalog),
        InspectionMode::Validate,
        &mut || control.stop(),
    ) {
        Ok(report) => diagnostics.extend(report.diagnostics),
        Err(error) => diagnostics
            .extend_from_slice(crate::workflow::inspect::InspectError::from(error).diagnostics()),
    }
    ToolOutput::report(
        &json!({"asset_id":asset.id(), "path":asset.path()}),
        &diagnostics,
    )
}

fn parent(project: &Path, path: &str) -> io::Result<(SafeDir, String)> {
    let path = AssetSourcePath::new(path).map_err(io::Error::other)?;
    let mut root = SafeDir::open_root(project)?;
    let (directory, name) = path
        .as_str()
        .rsplit_once('/')
        .unwrap_or(("", path.as_str()));
    for part in directory.split_terminator('/') {
        root = root.open_dir(part)?;
    }
    Ok((root, name.to_owned()))
}

fn read(project: &Path, path: &str, cap: usize) -> io::Result<Vec<u8>> {
    let (directory, name) = parent(project, path)?;
    let mut bytes = Vec::new();
    directory
        .open_file(&name)?
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

fn asset_error(error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput::error("nara.mcp.asset", error.to_string())
}
