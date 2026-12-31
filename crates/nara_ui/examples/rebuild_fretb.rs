//! Rebuild checked-in Fret images with the workspace-locked compiler.
//! `cargo run --locked -p nara_ui --features fret-authoring --example rebuild_fretb -- --check`
//! Pass `--write` to update the files after editing their sources.

use std::{
    collections::BTreeSet,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use fret_compiler::{CompileOptions, MemoryPackageFs, Severity, compile_package};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> Result<()> {
    let write = match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [mode] if mode == "--write" => true,
        [mode] if mode == "--check" => false,
        _ => return Err("usage: rebuild_fretb <--write|--check>".into()),
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let paths = bundle_paths(&root)?;
    let images = paths
        .iter()
        .map(|path| compile(&root, path).map(|bytes| (path, bytes)))
        .collect::<Result<Vec<_>>>()?;
    let mut drift = 0;
    for (path, bytes) in images {
        let destination = root.join(path);
        if fs::read(&destination).is_ok_and(|current| current == bytes) {
            continue;
        }
        drift += 1;
        if write {
            fs::write(destination, bytes)?;
            println!("Updated {}", path.display());
        } else {
            eprintln!("Drift in {}", path.display());
        }
    }
    if !write && drift > 0 {
        return Err(format!(
            "{drift} of {} bundles need rebuilding with --write",
            paths.len()
        )
        .into());
    }
    println!("Verified {} Fret images ({drift} updated)", paths.len());
    Ok(())
}

fn bundle_paths(root: &Path) -> Result<BTreeSet<PathBuf>> {
    // Discover built-in and fixture outputs before their first build.
    let files = Command::new("git")
        .current_dir(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            "*.fretb",
            "crates/nara_ui/src/*.fret",
            "crates/nara_ui/tests/fixtures/*.fret",
            "crates/nara_video_render/tests/fixtures/*.fret",
        ])
        .output()?;
    if !files.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&files.stderr)
        )
        .into());
    }
    let paths: BTreeSet<_> = std::str::from_utf8(&files.stdout)?
        .split_terminator('\0')
        .map(|path| Path::new(path).with_extension("fretb"))
        .collect();
    if paths.is_empty() {
        return Err("no Fret images found in the Git worktree".into());
    }
    Ok(paths)
}

fn compile(root: &Path, output: &Path) -> Result<Vec<u8>> {
    const MANIFEST: &str = "[package]\nname = 'blueprint'\nversion = '0.0.0'\nrole = 'app'\nentry = 'src/blueprint.fret'\n";
    let source = output.with_extension("fret");
    let text = fs::read_to_string(root.join(&source))?.replace("\r\n", "\n");
    let mut package = MemoryPackageFs::new();
    package.insert_text("fret.toml", MANIFEST);
    package.insert_text("src/blueprint.fret", text);
    if output == Path::new("examples/game_ui/menu.fretb") {
        package.insert_bytes(
            "audio/pickup.wav",
            fs::read(root.join("examples/assets/pickup.wav"))?,
        );
    }
    if output.starts_with("crates/nara_ui/tests/fixtures")
        || output.starts_with("crates/nara_video_render/tests/fixtures")
    {
        // The GPU tests inject the texture and atlas pages. Supply the fixture's source
        // extent at compile time so Fret can validate the binary resource references.
        package.insert_bytes(
            "color.png",
            fs::read(root.join("crates/nara_cook/tests/fixtures/baozi_extended/pixel.png"))?,
        );
        package.insert_asset_image_extent("panel.atlas.json/icon", (16, 16));
    }
    let compiled = compile_package(&package, "", None, &CompileOptions::default());
    if let Some(error) = compiled
        .diagnostics
        .iter()
        .find(|diag| diag.severity == Severity::Error)
    {
        return Err(format!("{}: {error}", source.display()).into());
    }
    compiled
        .fretb
        .ok_or_else(|| format!("{}: no Fret image emitted", source.display()).into())
}

#[test]
fn video_fixture_is_discovered_and_current() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = Path::new("crates/nara_video_render/tests/fixtures/warm_sprite.fretb");
    assert!(bundle_paths(&root)?.contains(path));
    assert_eq!(compile(&root, path)?, fs::read(root.join(path))?);
    Ok(())
}

#[test]
fn stock_world_hud_image_is_current() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = Path::new("crates/nara_ui/src/world_hud.fretb");
    assert!(bundle_paths(&root)?.contains(path));
    assert_eq!(compile(&root, path)?, fs::read(root.join(path))?);
    Ok(())
}
