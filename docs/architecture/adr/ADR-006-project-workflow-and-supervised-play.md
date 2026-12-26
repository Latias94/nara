# ADR-006: Headless Project Workflow, Supervised Play, Delivery, and Dev Channel

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

External Rust projects need one workflow for the CLI and editor. Teams need to inspect authored
data without granting execution permission, see a draft scene in Play, and ship a reproducible
build outside the project directory.

## Decision Outcome

### Headless workflow and project trust

`nara_manifest` owns `nara.toml`, project paths, and bitmask labels. `nara_cook` owns Schema
discovery, source preview, Cook, and Export. `nara_bake_lighting` owns CPU lightmap and irradiance
probe baking. `nara_project` coordinates project creation, inspection, supervised Play, and
verification. `nara_cli` provides the `nara` binary. The CLI and editor share the headless
workflow APIs, and game code owns runtime configuration.

Building or executing project Rust or Cargo code requires `--trusted` on the CLI or explicit
project trust in the editor. Ordinary reads can use the last compatible `ComponentSchemaCatalog`
in `.nara/derived/schema/authoring.json`. A trusted refresh builds and runs the project-owned `nara_schema`
exporter and publishes only bounded UTF-8 JSON after successful exit. Failure or cancellation
keeps the previous catalog, and unknown components stay intact. See [inspection](ADR-008-agent-tooling-and-verification-contract.md).

Release Schema discovery runs `nara_schema` on the host with the selected delivery profile and
the schema binary's required features. Release cache keys include host and delivery platforms,
package, binary, and normalized features. Cook passes `ExportTarget::platform()` to the importer
cache so host and WebGPU products use distinct target keys where required.

### Supervised Play and delivery

- Build incrementally and stream structured Cargo messages and child `stdout` and `stderr` to
  the Console. On Windows, a kill-on-close Job Object contains the game and its child processes.
  Stop and restart terminate the job and wait for its processes to exit. On Unix, Stop and restart
  terminate active members of the original Play process group and reap its leader. Descendants
  that leave that process group are outside Play supervision. Dev builds can watch assets.
- Ordinary projects use normal arguments and saved data. `editor.play = "snapshot"` selects
  `--editor-play PATH` and the `editor-play` Cargo feature when declared. The child owns the live
  ECS world. The editor retains the source document and Undo history. Both starters use
  `nara_cook/source-preview` with their dimension's feature for source-backed Snapshot Play.
  `RuntimeAssetSource::with_product_overrides`
  overlays cooked snapshot products by exact key on the watched project source, with an optional
  archive fallback for absent products. Live edits affect the running world.
- List stable entry-scene IDs in `[delivery]`. Cook publishes `.nara/derived/cook/game.npak` and
  the segmented build at `.nara/derived/cook/assets.manifest` plus `.nara/derived/cook/packs/`
  (see [ADR-012](ADR-012-workspace-layout-and-caches.md)). A project lock serializes publication and a
  recovery record lets the next Cook repair a process abort between the two replacements. Unix
  syncs pack files and their directory before manifest replacement and syncs its parent afterward
  for crash durability. The two filenames have independent atomic replacements.
- Host Export stages a native executable and `game.npak` in a new directory. Web Export stages a
  static WebGPU site with `assets.manifest` (`NMAN` v1) and content-addressed `packs/*.npak`. Both
  disable Cargo defaults and add selected and required features, using `delivery.web_features` for
  web when set. Qualify the packaged game from a clean directory.
- Desktop Export copies only project-relative files and directories whitelisted in
  `delivery.extra_files`. Web Export stages `delivery.web_static_dir`, reserves `assets.manifest`
  for the engine, and imports the configured `delivery.web_boot_module` from the static directory.
  `boot.js` awaits `beforeInit` before importing and starting
  the game. `game.js` and `game_bg.wasm` expose `nara_segmented_start`, which requests the boot
  pack containing the initial scene closure, declared boot fonts and UI, and their exact
  dependencies. Other packs stream by HTTP GET when requested by the game. `boot.js` calls
  `afterInit` after successful startup. `index.html` sets `viewport-fit=cover`.

### Native Development Channel v1

- Opt in via the game's `nara_window/supervised-play` feature, which enables `nara_dev_protocol`.
  The supervisor binds IPv4 loopback at `127.0.0.1:0` and sets `NARA_DEV_CHANNEL_ADDR`.
  The game runs standalone when the address is absent. Stdin carries one 256-bit token as
  64 hex digits followed by LF or CRLF, then the supervisor closes the pipe.
- Both peers verify `NDC1` and one 128-bit half of the token before exchanging frames. The game
  sends the first half. The host replies with the second. Both endpoints reject non-loopback
  addresses (`crates/nara_dev_protocol/src/dev_channel.rs`). The host keeps up to eight pending peers
  with 500 ms authentication deadlines and closes the listener on the first successful handshake.
- Each frame starts with a little-endian `u32` body length, then a `u64` sequence, `u16` topic
  length, `u16` flags, topic, and up to 4 MiB of payload. Topics use 1 to 128 ASCII bytes in
  `[a-z0-9._-]`, with a non-dot first and last byte. `MAX_DEV_FRAME_BYTES` caps the v1 body at
  4 MiB + 140 B (4 MiB + 144 B on the wire including the 4-byte length prefix). Flag bit 0 selects
  binary (0) or JSON (1). Bits 1 and 2 encode Event (0), Request (1), or Ack (2). Higher bits are
  zero.
- Events and requests use increasing nonzero sender sequences. Acks echo the request's topic and
  sequence. Independent queues hold control (8), telemetry (1), and data (4) frames per direction.
  The receive pump prioritizes control. Writes preserve wire order. Saturated telemetry and data
  receive queues drop excess frames. A full outbound queue returns `WouldBlock`.
- `TOPIC_CONTROL` (`nara.control`) announces Ready and acknowledges Pause, Resume, Step, and
  Shutdown at the runtime boundary. Step advances one fixed tick while paused. `TOPIC_TELEMETRY`
  (`nara.telemetry`) reports frame timing and ticks periodically and on steps. Both use compact
  binary payloads. `SupervisedPlayHooks` can dispatch `TOPIC_BRIDGE` (`nara.bridge`) and
  `<plugin.topic>` frames. Runtime grants govern the [live bridge v1](ADR-009-modular-plugins-and-runtime-seams.md#runtime-batch-v1-and-live-bridge-v1).
- The game exits on disconnect. Process containment enforces Stop if graceful retirement fails.
  Child `stdout` and `stderr` remain independent console streams. Keep `NDC1` strictly 1:1 between
  a supervised Play child and its owning supervisor. External tooling such as `nara mcp serve`
  interacts with an active editor over the user-private `nara_dev_protocol` Editor Control IPC
  transport (`nara_dev_protocol::editor_ipc`).

## Consequences & Trade-offs

- The CLI and editor share build, Cook, and trust semantics. External Play separates the running
  world from authoring state and adds a supervised process and local transport to development.
- Release-profile caches distinguish schema and product inputs. Matching output requires checking
  the packaged game on its delivery target.

## Considered Options

- **Headless workflow with supervised Play and a framed local channel**. Accepted for predictable
  process lifetime, independent console output, and bounded control and inspection traffic.
- **Execute project code inside the editor**. Rejected because project trust governs a separate
  process and its lifecycle. The editor can inspect data before the user grants trust.
- **Multiplex control over game `stdout`**. Rejected because logs and acknowledgments can collide.
  The retired 7-byte stdin and four-string stdout protocol yielded to dedicated framed topics.
