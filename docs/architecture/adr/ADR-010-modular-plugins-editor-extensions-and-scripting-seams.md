# ADR-010 Modular plugins, editor extensions, and optional scripting seams

**Accepted on 2026-12-03**

Nara grows its runtime, authoring pipeline, editor tools, and optional scripting ecosystem
through explicit Rust extension seams rather than a monolithic engine core or an unstable
native dynamic library ABI.

## Compile-time plugin architecture

- Compile-time Rust crates are the primary extension mechanism. Runtime plugins implement
  traits such as `Plugin`, `Schema`, and `PostProcessPass` and register passes with
  `RenderPassRegistry`; authoring and desktop tool crates register `AssetImporter`
  adapters and `EditorRegistry` descriptors as needed for their host environment.
- Extensions separate runtime crates from authoring importers and editor adapters so
  shipping desktop and WebGPU (`wasm32-unknown-unknown`) builds link only the plugins they
  use and exclude authoring, editor, and development-channel code.
- Third-party importers participate in UUID `.meta` sidecars, hot reload, NPAK cooking, and
  ADR-005's trackable-input `NIC1` caching rules (importers with untracked inputs opt out
  of persistent caching). Importers that support remediation or remapping expose versioned
  `.meta` policies, structured warnings, and source-slot material overrides.

## Runtime schema capabilities and action bus

- Exporting a `Schema` describes authoring metadata only and never grants scripting or
  development-channel read, write, or invocation permission.
- Games explicitly opt in and register capability-scoped runtime reads, writes, and named
  typed actions keyed by stable `ComponentTypeId` and canonical `FieldPath`. Rust `TypeId`
  remains process-local, and Bevy `ComponentId` remains world-scoped.
- Dynamic field writes and side-effecting actions validate types and constraints, preserve
  ECS change detection, and commit at declared schedule boundaries before acknowledgment.
- Live runtime entities crossing script or development-channel boundaries use
  world- or session-scoped `(SceneInstanceId, EntityUuid)` addresses paired with session
  and revision checks. Mutating requests re-verify session, instance, and expected version
  and reject stale writes; saves and source documents never persist `SceneInstanceId`.

### Live batch protocol v1

Games grant component access with `RegisterRuntimeAccess` and register handlers with
`RegisterRuntimeAction`. An allowlisted component read returns a map keyed by canonical field
paths. Each grant selects exactly the named path and its value. An `insert` grant authorizes
initial construction of an absent component, including `read_only` fields filled from schema
defaults or provided by the caller. `write_field` requires a write grant and rejects subsequent
edits to `read_only` fields.

The host opens a `nara_scene::bridge::RuntimeBridgeSession` and calls `execute_runtime_batch` at
an exclusive world boundary. Results acknowledge operations in request order. Each operation can
commit independently. An expected scene revision is checked before the batch and again before
each operation. Omitting the revision selects the current scene revision, with live target lookup
on each use. Entity pages sort by instance ID then entity UUID. Component filters require read
grants. Deferred action calls are acknowledged when the host drains `RuntimeActionQueue`.

`list_entities` seeks into the ordered instance and entity indexes. Pass a page's `next_cursor`
as `after` to resume strictly after that address, even if it despawned. The result carries live
addresses and `has_more`, which inspects at most one additional match. Without a revision guard,
newly activated scenes can appear in later pages. Component edits and direct despawns can also
change matches.

`read_transforms2d`, `write_transforms2d`, `read_transforms3d`, and `write_transforms3d` use an
ordered list of live targets and one `values` array of packed local `f32` rows. The 2D stride is
`[tx, ty, rotation, sx, sy]` and leaves `z` depth intact. The 3D stride is
`[tx, ty, tz, qx, qy, qz, qw, sx, sy, sz]`. Reads and writes require separate grants for the
built-in Rust component covering translation, rotation, and scale. A near-zero 3D orientation
reads as the identity quaternion. Writes
validate the stride, finite values, and every target before mutation. They normalize 3D quaternions
after checking for finite length greater than `1e-6`. Repeated targets apply in request order.
Unchanged values preserve ECS change detection.

`nara_scene/serde` enables JSON bytes and `nara_scene/postcard` enables Postcard bytes. Both limit
requests to 1 MiB and responses to 4 MiB. The decoders accept up to 4,096 operations per batch,
64 required component IDs per entity query, 256 unique argument keys per action, and 4,096
targets per packed transform operation. Entity queries deduplicate component IDs before scanning.
The session's bulk transform cap also applies during decoding. It defaults to the wire ceiling
of 4,096 targets. Session operation and page limits apply during execution. The bridge charges
each result to the batch response budget and stops executing further operations when it runs out.
Previously committed operations stay applied if execution or response encoding exceeds the budget.

JSON uses externally tagged snake_case operations, snake_case component value kinds, and tagged
component values with `type` and `value` fields. JSON guest codecs preserve 64-bit integer precision.
Postcard encodes record fields and enum discriminants in declaration order, including
`ComponentValueKind`. Dynamic component values use the `ComponentValue` variant order and 16-byte
UUID payloads for references. Live addresses use a numeric instance ID and UUID text. Page limits
are unsigned 32-bit integers. Packed values are flat number arrays in JSON and length-prefixed
sequences of little-endian `f32` in Postcard. The host owns transport and guest bindings.

## Optional scripting languages as plugins

- Scripting languages attach strictly as opt-in plugin crates layered over the explicit
  runtime schema capabilities, typed action descriptors, message queues, and asset
  hot-reload hooks.
- Engine core crates never embed a mandatory scripting VM. Games that do not enable a
  scripting plugin pull no VM dependency and register no scripting systems.
- Cross-platform scripting backends verify one declared capability set across desktop and
  `wasm32-unknown-unknown` targets; native-only embedded runtimes declare their supported
  platform scope explicitly.
- Scripting plugins own guest state containers, candidate compilation, sandboxing budgets,
  and last-good hot-reload fallback while serializing authored script references and
  parameters through standard `Schema` components and `.scene.ron`/`.nscn` pipelines.

## Editor tool extensions and optional live Play channels

- Editor extensibility lives in UI-framework-independent `nara_editor_core` via
  declarative `Schema` field hints and descriptor registries for custom inspectors,
  world-space gizmos, asset-drop handlers, and actions. UI shells bind visual widgets over
  these descriptors and route authored document mutations through `EditorSession` so
  validation, Undo history, and confirmed prefab-apply paths stay unified.
- Games that opt into live tooling expose a session-scoped, local-only development
  channel with bounded requests, explicit acknowledgments, and separated read-only live
  inspection and permissioned, schedule-bounded live mutations. Local transport alone does
  not grant write authorization, and live mutations affect only the running game world.
  Native Play uses the [framed channel](ADR-006-project-workflow-and-supervised-play.md#native-development-channel-v1)
  and reserves `nara.bridge` for batch requests and responses.
