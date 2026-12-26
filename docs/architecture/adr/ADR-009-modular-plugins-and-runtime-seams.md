# ADR-009: Modular Plugins, Runtime Schema Capabilities, and Scripting Seams

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Rust games need extensions for runtime services, authoring, and tooling. Live Play inspection and
optional guest languages need explicit permissions and stable data addresses. The same game
contracts must be usable on hosts with different execution and transport capabilities.

## Decision Outcome

### Compile-time plugins and editor descriptors

- Tier 1 extensions are compile-time Rust crates. Register runtime services with `Plugin` and
  `PluginGroup`, data with `Schema`, and graphics through `PostProcessPass` and `RenderPassRegistry`.
  Link only the selected runtime plugins in desktop and WebGPU games. Authoring importers, editor
  adapters, and the development transport have their own feature boundaries.
- Keep lossless `[plugins]` namespaces in `nara.toml` (`ProjectManifest.plugins`) and the
  `plugins` map in `.nara/local/editor-state.ron` (`Settings.plugins`). Core tables retain `deny_unknown_fields`.
  Plugins use namespaced `NpakEntryKind::Custom(u64)`, `ComponentSchema::attributes`, field
  attributes, and heterogeneous `DynamicMap` through [the data contract](ADR-004-schema-scene-prefab-and-cook.md).
- Register `AssetImporter` adapters for UUID sidecars, hot reload, Cook, and verified `NIC1`
  reuse. Importers with untracked inputs skip persistent caching. Extensions expose versioned
  `.meta` remediation or remap policies, structured warnings, and source-slot overrides when
  supported. See [the import contract](ADR-005-asset-identity-and-hot-reload.md).
- `nara_editor_core::EditorRegistry` combines Schema metadata with UI-independent descriptors.
  `EditorMenuExtension`, `EditorValidationCommand`, `EditorAssetAction` and `EditorPanelDescriptor`
  share a unique dotted ID namespace and iterate in ID order. A bundle registers atomically.
  The shell projects menu items into the workbench and command palette and routes structured
  `EditorExtensionCommand` notifications to the host. Hosts supply validation, asset handlers and
  panel widgets. Route authored mutations through `EditorSession` for validation and Undo.

### Runtime grants and actions

- Export Schema for authoring metadata. Grant live access independently through
  `RegisterRuntimeAccess` and `RuntimeCapabilities`, using stable `ComponentTypeId`, canonical
  `FieldPath`, and `FieldScope::AllowList`. Rust `TypeId` is process-local and Bevy `ComponentId`
  is world-scoped. An allowlisted component read returns a map of exactly the granted paths
  and their values. The game grants reads, writes, insert, and removal explicitly.
- Insert grants permit initial construction of absent components, including `read_only` fields
  populated from defaults or the caller. `write_field` requires a write grant and rejects writes
  to `read_only` fields. Writes validate declared types and constraints and preserve change
  detection.
- `RegisterRuntimeAction` installs named typed handlers in `RuntimeActionRegistry`. The
  `RuntimeActionQueue` admits up to 256 deferred calls, drains them in FIFO order at the
  host's schedule boundary, and returns acknowledgments after execution.
- `LiveEntityAddress { instance, entity }` pairs a `SceneInstanceId` with an `EntityUuid`.
  Scope the address to its world or session. Recheck the session, scene revision, and live
  target before mutation. Persist stable UUIDs in saves and source documents.

### Runtime batch v1 and live bridge v1

- Open a world-scoped `nara_scene::bridge::RuntimeBridgeSession` and call `execute_runtime_batch`
  at an exclusive world boundary. Results acknowledge operations in request order, with independent
  commits. Check the expected `SceneManager::revision()` at entry and again for each operation.
  Omit it to select the current revision and resolve each live target at use time. Scene revision
  guards track scene topology and do not freeze direct component edits or despawns.
- `list_entities` orders results by `(instance_id, entity_uuid)`. Pass `next_cursor` as `after`
  to seek strictly beyond that address, even if it despawned. Unfiltered keyset pages seek in
  `O(log N + limit)` for live entries. Read-granted component filters can scan additional
  candidates, and `has_more` looks for at most one more match. Dedupe component IDs before
  scanning. Pages without a revision guard can see scenes activated after a prior page.
- Both protocols address local `nara.Transform` rows in request order (default cap 4,096 targets).
  Bulk writes pack one flat `values` array of `f32` values. `read_transforms` and `write_transforms`
  use ten floats per TRS row `[tx, ty, tz, qx, qy, qz, qw, sx, sy, sz]` and require whole-field
  grants for `translation`, `rotation` and `scale` in the requested direction.
- `read_transforms_xy` and `write_transforms_xy` use two floats per row `[tx, ty]`. Each requires
  explicit grants for both `translation.x` and `translation.y`. Live XY writes advance those axis
  versions and the parent translation version. Z, rotation, scale and sibling versions stay intact.
- TRS reads map an exact zero quaternion to identity. Writes reject zero quaternions and
  non-finite inputs. Normalize finite nonzero quaternions after scaling by their largest absolute
  component to avoid overflow and underflow. Validate all rows and targets before mutation.
  Repeated targets apply in request order and unchanged values preserve ECS change detection.
- `nara_scene/serde` enables `execute_runtime_batch_json`. `nara_scene/postcard` enables
  `execute_runtime_batch_postcard`. Both cap requests at 1 MiB and responses at 4 MiB. Decoders
  accept up to 4,096 operations per batch, 64 required component IDs per query, 256 unique
  argument keys per action, and 4,096 targets per transform operation. The session can lower the
  bulk limit at decode time. Default execution limits are 256 operations and 256 results per page.
- Charge results to a cumulative response memory budget and stop execution when it runs out.
  Earlier commits remain applied if execution or response encoding hits its cap.
- `InvokeAction` accepts an optional u64 `operation_id`. Reserve confirmation space before invocation.
  A keyed success returns `ActionReceipt` with the ID, logical result size and optional value.
  An unkeyed success returns `Value` when it fits. Either can return a committed receipt with
  `result_truncated` and no value. Never repeat side effects to retrieve a truncated value.
  The session remembers 256 keyed commits with a separate 8 MiB value budget. Matching retries
  replay the receipt. Changed arguments or action return `OperationConflict` and a pending ID
  returns `OperationInProgress`. Deduplication ends on eviction or session replacement.
- JSON uses externally tagged snake_case operations, snake_case kinds, and `type` and `value`
  for tagged component values. Guest codecs preserve 64-bit integer precision. Postcard uses
  declaration order for fields and explicit `u16` discriminants for derived `SchemaValue`/`Schema`
  enums (built-in protocol enums such as `ComponentValueKind` keep declaration order). Dynamic
  values use `ComponentValue` variant order and 16-byte UUID payloads for references. Live addresses
  use a numeric instance ID and UUID text. Page limits are `u32`. Packed values are flat arrays
  in JSON and length-prefixed sequences of little-endian `f32` in Postcard.

### Hosts and optional languages

- The value-only bridge has the same semantics for desktop, browser C#-WASM, mobile, and console
  hosts. It requires no pointers, JIT, threads, or filesystem. Hosts supply transport, guest
  bindings, and platform qualification. Browser hosts can use `delivery.web_static_dir` and
  `delivery.web_boot_module`. Native Play reserves `TOPIC_BRIDGE` (`nara.bridge`) on
  [the framed dev channel](ADR-006-project-workflow-and-supervised-play.md#native-development-channel-v1)
  and provides an opt-in, dev-only `LiveBridgePlugin` wired through `SupervisedPlayHooks` at the
  runner's exclusive world boundary (excluded from shipping profiles). Reliable live writes
  pre-reserve bounded receipt/dedup capacity, execute a sequential commit prefix checked against
  expected values and `(session_epoch, control_gen, fixed_tick, sample_phase)` fences, and expose
  idempotent status lookup for `UnknownOutcome` within the session dedup window (never blind
  replay). Supervisors retain Play-start baselines and provenance for 3-way diffing and explicit
  one-click `Capture Live Value` into Authoring Undo. The transport identifies a session, while
  registered capabilities govern access to its running world.
- The core stays VM-free. Optional scripting crates or external hosts own guest state, candidate
  compilation, sandbox budgets, and last-good hot reload. They use declared capabilities,
  actions, message queues, and asset watch hooks. Author script references and parameters through
  Schema in `.scene.ron` and `.nscn`. Cross-platform plugins qualify the same grants on native
  and `wasm32-unknown-unknown`. Native-only guests declare their supported platforms.

## Consequences & Trade-offs

- Games choose their host and authority over live state. Guest adapters must implement versioned
  codecs and handle partial batch results, stale addresses, and explicit errors.
- Compile-time plugins rebuild with the game. Optional hosts carry their own language and
  platform costs while editor extensions reuse the normal authoring path.

## Considered Options

- **Compile-time plugins with explicit runtime grants and data-only batches**. Accepted for
  typed ownership, bounded live operations, and transport portability.
- **Native Rust `dylib` unloading or `-C prefer-dynamic`**. Rejected because Rust's native ABI
  has no stable plugin contract and live ECS values, callbacks, and GPU work can outlive a library.
  Rebuild Rust extensions and restart supervised Play.
- **A VM in core**. Rejected because every game would inherit a language runtime, sandbox, and
  platform constraints. Optional plugin crates and external hosts supply language policy.
- **Implicit access from authoring Schema**. Rejected because metadata can expose fields the game
  did not grant and provides no schedule boundary for mutation. Use explicit grants and actions.
