# Bevy ECS Derive Extraction

`src/upstream/bundle.rs` and `src/upstream/system_param.rs` are bounded extractions
of `crates/bevy_ecs/macros/src/lib.rs` from the **published**
`bevy_ecs_macros` **0.20.0** crate. Its `.cargo_vcs_info.json` identifies commit
`b3bdd75becaffe9a16677cf5bae5bd6d198f052b`.

Published crate archive SHA-256:
`3dde5305169503c9101404bf8cf17e8351f56fccf5152b8e5d7d7c32dcf1c486`.

Upstream source:
<https://github.com/bevyengine/bevy/blob/b3bdd75becaffe9a16677cf5bae5bd6d198f052b/crates/bevy_ecs/macros/src/lib.rs>

`src/upstream/event.rs` extracts the Event and EntityEvent macros from
[the published `bevy_ecs_macros` 0.20.1 source](https://github.com/bevyengine/bevy/blob/a0577b5c6a7b208719dd761c5c6a7a539e472a97/crates/bevy_ecs/macros/src/event.rs).
These extractions retain the upstream MIT OR Apache-2.0 license. Both unmodified
license texts accompany them in this directory.

The changes are deliberately limited:

- Accept a `syn::Path` to the facade's public Bevy ECS re-export instead
  of discovering Bevy through `BevyManifest`.
- Move proc-macro entry points to Nara's existing derive crate and return Bundle
  and event parse errors through `syn::Result`.
- Include lifetime and const generic parameters in Bundle's precise RPIT capture
  list, alongside type parameters. The published source includes only types,
  which fails for an otherwise valid const-generic Bundle.

Generated storage, pointer movement, field ordering, validation, access
registration, deferred application, read-only delegation and SystemParamBuilder
behavior remain upstream-owned semantics. Do not rewrite generated token strings
or introduce a second ECS implementation.

The derive entry points resolve the direct `nara_ecs` or `nara` dependency by
package identity, including renamed dependencies, and append
`::bevy_ecs` to the resolved ECS facade. Generated code uses the same public
`nara_ecs::bevy_ecs` or `nara::ecs::bevy_ecs` re-export as direct consumers.

Keep these sources synchronized with `bevy_ecs`, `bevy_ecs_macro_logic` and
`bevy_macro_utils`. Any dependency upgrade must review the exact new released
source, compare the extractions and execute the renamed-root and renamed-ECS
derive fixtures, including const generics and deferred commands. A development
checkout of Bevy is not an interchangeable patch baseline.

At this pinned release, `bevy_ecs_macro_logic` provides path-parameterized
Component/Resource expansion and `bevy_macro_utils` provides label expansion.
Bundle, SystemParam, Event and EntityEvent use bounded extractions until the
upstream crates offer equivalent expansion helpers.
