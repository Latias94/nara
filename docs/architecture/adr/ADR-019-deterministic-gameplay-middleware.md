# ADR-019: Deterministic Gameplay Middleware

- Status: Accepted
- Date: 2026-12-28
- Related decisions: ADR-001, ADR-004, ADR-005, ADR-009, ADR-015, ADR-016, ADR-017

## Context and Problem Statement

Night Relay needs buffered input, timed attacks and interaction prompts. Relay Vault needs the
same rules for physics contacts from continuous sweeps. Both need stable results across fixed
steps, replays, saves and rollback, including when ECS entities have different allocation orders.

## Decision Drivers

- Keep stock desktop, headless and browser graphs lean.
- Let games own physics, input mapping, presentation and delivery of confirmed effects.
- Give simulation, asset tooling and runtime integration independent implementation surfaces.

## Decision Outcome

Use an opt-in `nara_gameplay` crate. Games depend on it directly. The root `gameplay` feature
selects runtime dependencies only. Cook, project and CLI have independent opt-ins. Desktop
RON input produces canonical cooked data. The runtime uses the portable asset reader.

### Shared contracts

- Use authored UUIDs or spawner UUID, serial and generation. Add actor incarnation to distinguish
  respawns. Deduplicate hits by attack source, activation, group, pulse and target incarnation.
  Local activations and external sweeps use independent serials and retirement watermarks.
  A sweep that confirms a timeline hit carries that timeline's local attack ID.
- Store values as signed i64 with 16 fractional bits. Widen before arithmetic and truncate
  products toward zero. Spatial units are 1/1024 with magnitude at most 2^30. Circle, sphere
  and axis-aligned box contact includes touching. Games can project swept contacts directly.
- Rank interaction targets by eligibility, priority, distance to geometric center, exact signed
  facing and stable identity. Box midpoints truncate toward zero. Coincident ranks highest.
- The simulation tick drives actor clocks. Freeze pauses local windows and leaves hurtboxes
  targetable. The action cursor is the next unprocessed tick. Duration is exclusive. Within a
  tick process exits, entries, point events and window samples in that order.
- Apply global and seat resets before input edges. A replay-stop reset survives until a live
  fixed step commits. Start v1 recordings from a post-clear checkpoint. Only grounding restores
  spent coyote time.
- Plan validation, clocks, input, expiry, periodic effects, commands, transitions, timeline,
  sampling, resolution and bounded reactions before commit and observation. Sample both sides
  of a trade before applying damage. Reject stale plans and invalid ranges atomically.
- Choose eligible combo routes per actor and token by descending priority, ascending target ID
  and authored edge order. Exit open windows in ordinal order on cancellation.
- Only actors and external sources can grant or revoke tags by command. Derive sparse ancestor
  counts from explicit grants. Detach the entire expiry set before recomputing or reacting.
  A stronger member of a target-wide exclusive group displaces the incumbent without running
  its expiry chain. Equal strength keeps the incumbent.
- Charge each attribute touched by a transaction once. Publish observable value changes in
  attribute ID order after admission. Bind hold progress to the interaction template and target.

### Content and host ownership

- Reserve built-in tag 38 and `.gameplay.ron` for `nara.gameplay`. Require cooking. NGLY v1
  has a little-endian magic/version/flags/reserved header and canonical catalog identity,
  tags, attributes, effects, abilities and interactables. Flags and reserved bytes are zero.
  Reject trailing bytes and external product dependencies. Hash canonical bytes with BLAKE3.
- Limit source and cooked sizes to 4 and 16 MiB. Bound cumulative records to 65,536, IDs to
  128 bytes, tags to 65,535 with depth 16 and queries to 256 nodes. Allow 8,192 mutations per
  tick, reaction depth 8, 32 inputs per seat and 4,096 interaction candidates. Limit X-axis
  overlap candidates to 262,144 per sample. Reserve at most half the mutation budget for
  coincident periodic cursor updates and stacked deltas.
- Apply the cumulative state record limit at commit and at every persistence boundary.
  Verify live attribute and tag projections against the catalog before capture. Reconstruct
  omitted projections only while decoding. Reject inconsistent effect grants and clock phases.
- Replace the entire speculative branch on checkpoint restore, including pending settled
  effects. Bind portable state (`nara.gameplay.state.v1`) and saves to catalog content.
  Save reload starts a new presentation timeline. Publish bounded read-only status.

## Considered Options

- Pure data plus optional app adapters keeps simulation usable in Cook and headless tests.
- Game-local rule sets preserve flexibility but duplicate replay and identity contracts.
- A mandatory facade plugin increases shipping cost for games that supply their own rules.

## Consequences and Validation

The host supplies ordered inputs and confirms irreversible effects. The foundation reserves
API and wire boundaries and rejects unfinished operations. Simulation, codec and runtime each
own their implementation modules. Structural CI checks manifest isolation, unsafe-code policy,
stock and opt-in graphs, Cook isolation, asset and source contracts, and locked identities.
Capsule collision, tactical grids and narrative sequencing remain separate decisions.
