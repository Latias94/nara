# ADR-006 Project workflow and supervised Play

**Accepted on 2026-11-24**

Put `nara.toml`, project creation, Cargo build orchestration, Schema discovery, supervised Play,
Cook, and Export in headless `nara_project`. The `nara` CLI and desktop editor use the same project
workflow. Leave project orchestration outside the shipping game graph.

- The project manifest describes a code-first game and its asset directory. The game owns its
  runtime configuration. The CLI checks the manifest and builds the selected Cargo binary.
- Run a small project-owned Schema export entry point on demand. Load its `ComponentSchemaCatalog` from
  `.nara/schema_cache.json` and keep the last successful catalog available after a build failure.
  Replace the cache only after a successful exporter exits with a bounded UTF-8 JSON catalog.
  Cancelling a refresh stops the build or exporter and preserves the last cache before publication.
  Preserve unknown components when the cached catalog cannot describe them.
- Build the project incrementally before Play. Parse Cargo's structured diagnostics and stream
  the game's `stdout` and `stderr` into the editor Console. Leave the project's Rust code in the
  external game process. `nara_project` owns Cargo metadata and compiler-message decoding.
- Supervise the process tree with a kill-on-close Job Object on Windows and a managed process group
  on Unix. Stop and restart must terminate and reap the previous game process. Use development
  asset watching for live data changes. `nara_project` owns the native product process adapter.
- Ordinary projects launch with their normal arguments and saved data. Projects that set
  `editor.play = "snapshot"` in `nara.toml` receive a temporary authoring snapshot through
  `--editor-play PATH`. The game owns its executable world. Editing history and the original scene
  stay in the editor.
- List the stable IDs of the entry scenes under `[delivery]` in `nara.toml`. Cook uses that list to
  write `.nara/game.npak`. Export publishes a native executable or a WebGPU bundle alongside
  `game.npak` in a new directory. Web export uses `[delivery].web_features` when set. Each build
  adds the required features and disables Cargo defaults. The host runs `nara_schema` with the
  selected delivery features and the schema binary's required features. Release Schema cache
  keys include the host and delivery platforms, and model and other import bundles use the
  delivery platform in their import cache keys. Verify the packaged game from a clean directory
  before claiming standalone delivery.

## Native development channel v1

The supervisor binds an ephemeral IPv4 loopback port and gives the game its address via
`NARA_DEV_CHANNEL_ADDR`. The child's stdin carries a single 64-digit hex token followed by LF or
CRLF. The supervisor closes the pipe after writing the line. The game accepts only loopback
addresses and sends `NDC1` plus the first 16 token bytes. The host replies with `NDC1` plus the
remaining 16 bytes. Both sides verify their received proof before processing frames. Pending peers
have separate deadlines and share a bounded pool. The host closes the listener after the first
successful handshake. Without the address, the game runs standalone.

Each frame has a little-endian `u32` body length, followed by a `u64` sequence, a `u16` topic
length, `u16` flags, the topic, and up to 4 MiB of payload. Topics have 1–128 ASCII
bytes in `[a-z0-9._-]` and cannot begin or end with `.`. Flag bit 0 selects binary (0) or JSON (1).
Bits 1–2 select Event (0), Request (1), or Ack (2). Remaining bits are zero. Each sender assigns
increasing nonzero sequences to events and requests. An acknowledgment echoes its request's
sequence on the same topic. Control, telemetry, and data have independent bounded queues in each
direction. The receive pump prioritizes control. Writes preserve wire sequence order, so a frame
already queued or in flight can finish first. A saturated telemetry or data receive lane drops
excess frames. The outbound sender reports backpressure through `WouldBlock`.

The game announces Ready on `nara.control` and acknowledges Pause, Resume, Step, and Shutdown
at the runtime boundary. Step advances one fixed tick while paused. `nara.telemetry` reports
frame timing and fixed ticks periodically and on steps. Both topics use compact binary payloads.
Games may dispatch `nara.bridge` and plugin topics through `SupervisedPlayHooks`. The game retires
on disconnect, and process containment enforces Stop even if the game fails to retire. The console
streams game `stdout` and `stderr` independently. Development builds opt in with `supervised-play`.
The editor selects a snapshot game's `editor-play` Cargo feature when the package declares it.
