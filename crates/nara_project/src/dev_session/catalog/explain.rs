use super::ExplainEntry;

const ENGINE: &str = "docs/architecture/overview.md";
const GAME: &str = "docs/guides/first-2d-game.md";
const TOOLS: &str = "docs/architecture/adr/ADR-011-ai-native-runtime-cli-and-creation.md";
const FRET: &str = "docs/architecture/baozi-and-fret-integration.md";

// Store one copy of each remedy for both discovery and exact lookup.
struct Guide(
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);
const GUIDES: &[Guide] = &[
    Guide(
        "nara.assets.ambiguous_importer",
        "Ambiguous file type",
        "The suffix has multiple possible policies.",
        "Choose an importer in an explicit .meta sidecar.",
        "strings.csv.meta",
        GAME,
    ),
    Guide(
        "nara.assets.case_collision",
        "Paths differ only by case",
        "Two paths fold to the same asset name.",
        "Rename one asset and move its sidecar with it.",
        "Hero.png and hero.png",
        GAME,
    ),
    Guide(
        "nara.assets.duplicate_asset_id",
        "Duplicate asset UUID",
        "Two sidecars claim one identity.",
        "Keep the original ID and assign a fresh UUID to the copy. Update references to the copy.",
        "hero.png.meta and hero-copy.png.meta",
        GAME,
    ),
    Guide(
        "nara.assets.rename_detected",
        "Asset rename detected",
        "A file at a new path matches the cached bytes of a missing asset.",
        "Check references to the previous path. Use nara asset mv to move assets with their sidecars.",
        "nara asset mv --help",
        TOOLS,
    ),
    Guide(
        "nara.asset.committed_cleanup_failed",
        "Asset transaction cleanup failed",
        "The asset changes were committed, but transaction cleanup failed.",
        "Run nara asset recover to finish cleanup. Do not repeat the committed write.",
        "nara asset recover --help",
        TOOLS,
    ),
    Guide(
        "nara.asset.rollback_failed",
        "Asset transaction rollback failed",
        "Rollback failed and the final state of the affected files is unknown.",
        "Run nara asset recover and inspect the affected files before retrying the write.",
        "nara asset recover --help",
        TOOLS,
    ),
    Guide(
        "nara.assets.invalid_sidecar",
        "Invalid metadata",
        "The asset sidecar failed to parse or validate.",
        "Check the AssetMeta fields and importer settings at the reported span.",
        "hero.png.meta",
        GAME,
    ),
    Guide(
        "nara.assets.missing_sidecar",
        "Missing metadata",
        "A discovered asset lacks its identity file.",
        "Restore the original sidecar for moved assets. Create one for a new asset.",
        "hero.png needs hero.png.meta",
        GAME,
    ),
    Guide(
        "nara.assets.orphan_sidecar",
        "Orphan metadata",
        "The sidecar has no matching source file.",
        "Restore the source or move its sidecar to the new source path.",
        "old.wav.meta after renaming old.wav",
        GAME,
    ),
    Guide(
        "nara.manifest.parse",
        "Malformed manifest",
        "nara.toml failed to deserialize.",
        "Check TOML syntax and field types at the reported line.",
        "[project]",
        GAME,
    ),
    Guide(
        "nara.manifest.read",
        "Manifest unavailable",
        "The requested manifest could not be read.",
        "Select the directory containing a readable nara.toml.",
        "nara check --project .",
        GAME,
    ),
    Guide(
        "nara.manifest.unknown_delivery_asset",
        "Unresolved delivery root",
        "A delivery path or ID does not resolve in the asset index.",
        "Match the delivery root to a source path or current sidecar UUID.",
        "[delivery] assets entry for main.scene.ron",
        GAME,
    ),
    Guide(
        "nara.manifest.wrong_scene_kind",
        "Invalid scene reference",
        "A scene slot resolves to another product kind.",
        "Point it to a scene asset.",
        "main.scene.ron",
        GAME,
    ),
    Guide(
        "nara.scene.parse",
        "Scene syntax error",
        "The scene reader rejected the source.",
        "Correct the marked RON expression and rerun check.",
        "main.scene.ron",
        ENGINE,
    ),
    Guide(
        "nara.scene.invalid_utf8",
        "Invalid scene encoding",
        "Text scene bytes are not valid UTF-8.",
        "Save the scene as UTF-8 and inspect the diff.",
        "level.scene.ron",
        ENGINE,
    ),
    Guide(
        "nara.scene.missing_prefab",
        "Missing prefab",
        "An instance points to an unresolved prefab identity.",
        "Restore the prefab sidecar or replace the reference.",
        "enemy.prefab.ron.meta",
        ENGINE,
    ),
    Guide(
        "nara.scene.prefab_cycle",
        "Recursive prefab",
        "Prefab expansion reaches an ancestor again.",
        "Remove the back-reference in the reported chain.",
        "A includes B which includes A",
        ENGINE,
    ),
    Guide(
        "nara.ui.fret.*",
        "Fret compiler diagnostic",
        "The embedded Fret compiler reported a source diagnostic.",
        "Follow its file and span. Check @fret(1), imports, exported components and extern types. Run nara check --scope ui again.",
        "nara explain nara.ui.fret.E101",
        FRET,
    ),
    Guide(
        "nara.delivery.missing_product",
        "Missing cooked product",
        "A requested product was absent from delivery.",
        "Check the producing importer and delivery dependencies, then recook.",
        "nara build",
        ENGINE,
    ),
    Guide(
        "nara.delivery.wrong_product_kind",
        "Unexpected cooked type",
        "A dependency produced a different kind than requested.",
        "Match the asset ID and importer to the expected kind.",
        "Use .ui.wesl for a FretShader",
        ENGINE,
    ),
    Guide(
        "nara.delivery.missing_lockfile",
        "Locked export needs Cargo.lock",
        "The project has no Cargo lockfile for reproducible export.",
        "Generate and review the project lockfile before export.",
        "cargo generate-lockfile",
        GAME,
    ),
    Guide(
        "nara.delivery.missing_web_target",
        "Missing browser target",
        "The selected toolchain lacks the WebAssembly target.",
        "Install the browser target for that toolchain.",
        "rustup target add wasm32-unknown-unknown",
        ENGINE,
    ),
    Guide(
        "nara.probe.resource_limit",
        "Probe budget exhausted",
        "The worker hit a source, closure or process limit.",
        "Inspect partial facts and reduce the input or its dependencies.",
        "Split a large model into smaller sources",
        TOOLS,
    ),
    Guide(
        "nara.probe.path_outside_root",
        "Probe path escapes the root",
        "The resolved file is outside the allowed directory.",
        "Select a file under the asset root and check symlink destinations.",
        "models/hero.glb",
        TOOLS,
    ),
    Guide(
        "nara.probe.invalid_glb",
        "Invalid GLB header or chunks",
        "The binary container failed preflight.",
        "Check declared lengths and re-export the complete GLB.",
        "hero.glb",
        TOOLS,
    ),
    Guide(
        "nara.probe.invalid_image_header",
        "Invalid image header",
        "The image header is incomplete or inconsistent.",
        "Check the actual encoding and re-export a valid image.",
        "tile.png",
        TOOLS,
    ),
    Guide(
        "nara.mcp.invalid_arguments",
        "Invalid tool arguments",
        "The request does not match the selected tool schema.",
        "Read tools/list and correct argument names and types.",
        "nara_find",
        TOOLS,
    ),
    Guide(
        "nara.mcp.trust_required",
        "Operation requires trust",
        "The tool would execute project code.",
        "Review the project before opting into trusted execution or choose read-only inspection.",
        "nara_inspect",
        TOOLS,
    ),
    Guide(
        "nara.mcp.timeout",
        "Tool timed out",
        "The operation exceeded its deadline.",
        "Inspect progress and narrow the request before retrying.",
        "nara_events",
        TOOLS,
    ),
    Guide(
        "nara.cli.invalid_arguments",
        "Invalid command line",
        "A verb, option or value failed parsing.",
        "Check the verb's help and supply required values.",
        "nara check --help",
        TOOLS,
    ),
    Guide(
        "nara.cli.io",
        "CLI I/O error",
        "An input or output operation failed.",
        "Check the reported path, permissions and free space.",
        "nara check --project .",
        TOOLS,
    ),
    Guide(
        "nara.cli.trust_required",
        "Project execution requires trust",
        "The command builds or executes project code.",
        "Review the project before supplying --trusted.",
        "nara build --trusted",
        TOOLS,
    ),
    Guide(
        "nara.run.exit",
        "Game exited with failure status",
        "The launched game executable terminated with a non-zero exit code.",
        "Inspect stderr output and session events, then fix the runtime error.",
        "nara session events",
        TOOLS,
    ),
    Guide(
        "nara.session.disconnected",
        "No active supervisor",
        "No foreground session supervisor is attached to this project.",
        "Start a supervised session with nara session start --trusted in another terminal.",
        "nara session start --trusted",
        TOOLS,
    ),
    Guide(
        "nara.session.timeout",
        "Supervisor request timed out",
        "The active session supervisor did not reply before the deadline.",
        "Check nara session status and nara session events, then retry or stop the session.",
        "nara session status",
        TOOLS,
    ),
    Guide(
        "nara.asset.transaction_failed",
        "Asset transaction failed",
        "An I/O or transaction error interrupted the asset operation.",
        "Check the reported path and permissions, then run nara check before retrying.",
        "nara check",
        TOOLS,
    ),
    Guide(
        "nara.codegen.failed",
        "Project code generation failed",
        "The generator could not read the project inventory or publish generated sources.",
        "Resolve the reported project or file error, then run nara codegen again.",
        "nara codegen --check",
        TOOLS,
    ),
    Guide(
        "nara.ui.compile",
        "Fret UI compilation failed",
        "The standalone Fret UI source failed to compile to .fretb.",
        "Inspect the reported source span and run nara check --scope ui.",
        "nara ui compile assets/hud.fret --out assets/hud.fretb",
        FRET,
    ),
    Guide(
        "nara.import.dependency_io",
        "Dependency I/O failure during import",
        "An importer could not read a referenced companion or dependency file.",
        "Verify file permissions, path validity, and disk availability for the referenced dependency.",
        "nara check",
        ENGINE,
    ),
    Guide(
        "nara.verify.no_scenes",
        "No scenes to verify",
        "Scene selection was empty.",
        "Check the scene selector and delivery roots.",
        "main.scene.ron",
        TOOLS,
    ),
    Guide(
        "nara.verify.budget_exceeded",
        "Verification budget exceeded",
        "A measured metric exceeded the configured limit.",
        "Compare the violating scene and metric with a baseline, then reduce its cost.",
        "nara verify budget",
        TOOLS,
    ),
    Guide(
        "nara.build.compiler_error",
        "Rust compilation failed",
        "Cargo reported a compiler error.",
        "Fix the first primary Rust span and rebuild the same target.",
        "cargo check --locked",
        ENGINE,
    ),
    Guide(
        "nara.build.missing_executable",
        "Missing game executable",
        "The build produced no matching executable.",
        "Check binary target name and enabled features.",
        "cargo metadata --no-deps --format-version 1",
        ENGINE,
    ),
    Guide(
        "nara.build.untrusted_project",
        "Build blocked by trust policy",
        "Cargo may execute project scripts.",
        "Review build scripts and dependencies before opting into --trusted.",
        "nara check",
        TOOLS,
    ),
];

impl Guide {
    fn entry(&self, code: &str) -> ExplainEntry {
        ExplainEntry {
            code: code.into(),
            title: self.1.into(),
            cause: self.2.into(),
            fix: self.3.into(),
            example: self.4.into(),
            doc_ref: self.5.into(),
        }
    }
}

/// Prefer exact diagnostics, then preserve the compiler's code in a family remedy.
pub fn explain_code(code: &str) -> Option<ExplainEntry> {
    GUIDES
        .iter()
        .find(|g| g.0 == code)
        .or_else(|| {
            GUIDES.iter().find(|g| {
                g.0.strip_suffix('*')
                    .and_then(|p| code.strip_prefix(p))
                    .is_some_and(|id| !id.is_empty() && !id.contains(char::is_whitespace))
            })
        })
        .map(|g| g.entry(code))
}

/// All canonical codes, including the wildcard for compiler-owned Fret diagnostics.
pub fn all_explain_codes() -> Vec<ExplainEntry> {
    GUIDES.iter().map(|g| g.entry(g.0)).collect()
}

#[test]
fn asset_diagnostics_have_exact_remedies() {
    for (code, remedy) in [
        ("nara.assets.rename_detected", "nara asset mv"),
        ("nara.asset.committed_cleanup_failed", "nara asset recover"),
        ("nara.asset.rollback_failed", "nara asset recover"),
        ("nara.assets.duplicate_asset_id", "UUID"),
    ] {
        assert!(explain_code(code).unwrap().fix.contains(remedy));
    }
}
