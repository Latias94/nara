#[cfg(feature = "authoring")]
mod authoring;
#[cfg(feature = "authoring")]
mod camera;
#[cfg(feature = "authoring")]
mod compact_float_defaults;
#[cfg(feature = "cook")]
mod cooked;
#[cfg(feature = "authoring")]
mod dynamic_map;
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
mod hot_reload_impact;
#[cfg(feature = "cook")]
mod migration;
#[cfg(feature = "runtime")]
mod partition_2d_large_map;
#[cfg(feature = "runtime")]
mod partition_activation;
mod pool;
#[cfg(feature = "authoring")]
mod prefab;
#[cfg(feature = "runtime")]
mod runtime_bridge;
#[cfg(all(feature = "runtime", feature = "cook"))]
mod runtime_prefab;
#[cfg(all(feature = "runtime", feature = "cook"))]
mod runtime_scene;
#[cfg(feature = "cook")]
mod scene_3d;
#[cfg(all(feature = "runtime", feature = "cook"))]
mod scene_transition;
mod source_boundaries;
mod spatial;
#[cfg(feature = "authoring")]
mod spatial_snapshot;
mod spline_sampling;
#[cfg(feature = "cook")]
mod spline_schemas;
#[cfg(all(feature = "runtime", feature = "cook"))]
mod streaming_budget_and_migration;
mod world_origin;
#[cfg(all(feature = "runtime", feature = "cook"))]
mod world_partition;
