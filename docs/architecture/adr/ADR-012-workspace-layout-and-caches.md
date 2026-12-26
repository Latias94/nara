# ADR-012: Three-Tier Workspace Layout, Shared DDC, and Persistent GPU Pipeline Cache

- **Status**: Accepted
- **Date**: 2026-12-26

## Context & Decision Drivers

Pre-`v0.1.0` projects stored caches, cooked artifacts, schema snapshots, editor layouts, crash
journals, and transient session files flat under `.nara/`, alongside a root `.nara.ron` settings
file and `.nara-save-*.lock` files inside `assets/`. That flat layout mixed disposable build
outputs with user-local recovery state, polluted authored asset trees with lockfiles, and left
cross-project import caching and Vulkan GPU pipeline caching unwired.

## Decision Outcome

### Single Source of Truth (`nara_core`)

- `nara_core::workspace::ProjectWorkspaceLayout` owns every project-relative hidden path under
  `.nara/`, component slices for symlink-rejecting `SafeDir` traversal, and
  `ProjectWorkspaceLayout::is_cook_state_dir` for runtime archive lock detection. Keeping this
  SSOT in `nara_core` adds zero crate edges and zero DAG depth.
- `nara_core::paths` owns OS-level per-user storage locations (saves via `user_data_dir()`,
  L2 Shared DDC via `shared_ddc_dir()`, desktop GPU pipeline caches via `pipeline_cache_dir()`,
  and Editor Control IPC parent discovery via `editor_ipc_dir()`). `nara_save` delegates to
  `nara_core::paths::user_data_dir()`.

### Three-Tier `.nara/` Lifecycle Split

All hidden project state is partitioned into three strict lifecycle tiers (gitignored via
`/.nara/` in starter templates and `**/.nara/` in the engine workspace):

| Tier | Subtree | Lifecycle & Cleanup Policy |
| --- | --- | --- |
| **Derived** | `.nara/derived/{import-cache,cook,schema,tools,rebuild}/` | 100% deterministic and disposable. Default target of `nara clean` while respecting active lockfiles and rebuild `.active` leases. |
| **Local** | `.nara/local/{editor-layout.json,editor-state.ron,autosave,trash,save-journal,tx}/` | User-local editor state, recovery autosaves, trash, and crash WALs (`save-journal/pending.ron`, `tx/tx.lock`). Preserved by default `nara clean`; WAL directories are protected even under `--local` when pending recovery entries exist. |
| **Run** | `.nara/run/{locks,session,mcp-play-*}/` | Transient runtime lockfiles (`doc-<hash32>.lock`, `bake-lighting.lock`, `tools.lock`), supervisor session IPC (`events.jsonl`, `session.lock`, `client.lock`, `{state,request,reply}.json`), and temporary MCP play staging. |

- **Team config vs user-local separation**: Root `.nara.ron` is retired with zero fallback shim.
  Team-shared configuration lives solely in `nara.toml`; local editor session state lives in
  `.nara/local/editor-state.ron`.
- **Clean `assets/` tree**: Document advisory locks move out of `assets/` into
  `.nara/run/locks/doc-<hash32>.lock`, hashing the full canonical target path (case-normalized on
  Windows/macOS) so identically named files in sibling folders never collide.
- **Default export target**: `nara build export` defaults to gitignored `dist/<target-or-preset>/`
  when `--out` is omitted. Both 2D and 3D starters emit mirrored `src/` + `assets/` trees,
  `.gitignore` (`/target/`, `/.nara/`, `/dist/`), and `.gitattributes` (LF text normalization plus
  a commented Git LFS template).

### Two-Tier L1/L2 Shared DDC (`NIC1 v1`)

- Project-local L1 lives at `.nara/derived/import-cache/`. Optional OS-level L2 lives at
  `$NARA_SHARED_CACHE_DIR` or `<user_cache_dir>/nara/ddc/nic1`, controlled by
  `$NARA_SHARED_CACHE_MODE` (`read-write` default, `read-only`, `off`) and
  `$NARA_SHARED_CACHE_MAX_BYTES` (4 GiB default).
- Every L2 hit runs the full `NIC1 v1` BLAKE3 envelope verification and `DependencyManifest`
  revalidation against the current project's `SourceDirectory`, then promotes best-effort to L1.
  `RenameEvidence` remains strictly L1-only. L2 write failures never fail an import; `--force`
  bypasses both tiers.
- Library APIs (`nara_cook::delivery::cook_project`) remain L1-only by default so tests stay
  isolated and deterministic; host entry points (`nara_cli`, MCP, editor workflows) opt into
  `SharedDdcConfig::from_env()` explicitly.

### Desktop `PersistentPipelineCache` (`NPLC v1`)

- `nara_render_core::gpu::PersistentPipelineCache` (`NPLC v1`) is managed through
  `PipelineCacheConfig` on `GpuContext` and wired across `nara_render_host`
  (`DesktopPresentationDriver`, `OffscreenRunner`), all 2D/3D/post-process/VFX/world/GI render
  passes, `nara_editor_gizmo`, `nara_editor_viewport_wgpu`, and `nara_editor`.
- Cache files live at `<pipeline_cache_dir>/<sanitized-app-key>-<fingerprint16>.nplc`
  (`$NARA_PIPELINE_CACHE_DIR` or `<user_cache_dir>/nara/pipelines`), disabled when
  `$NARA_PIPELINE_CACHE=0` or on non-Vulkan / Wasm targets, and flushed best-effort atomically on
  renderer retirement or drop.

## Consequences & Trade-offs

- Developers and CI can wipe `.nara/derived/` with `nara clean` without risking editor layouts,
  unsaved crash recovery, or live locks, while retaining warm cross-project import and GPU caches.
- Explicit host-boundary injection for L2 DDC avoids ambient cache pollution across test suites.

## Considered Options

- **Keep flat `.nara/` with legacy fallback shims**. Rejected under the pre-`v0.1.0` clean-slate
  policy; dual-path lookup code would complicate security checks and `nara clean` safety guarantees.
- **Store project-level cache metadata in `nara_manifest`**. Rejected because runtime shipping
  profiles exclude `nara_manifest`, while `nara_scene/src/cooked/boot.rs` already depends on
  `nara_core`.
