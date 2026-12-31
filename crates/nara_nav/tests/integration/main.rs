#[cfg(all(feature = "2d", feature = "3d"))]
mod crossings;
#[cfg(feature = "3d")]
mod crowd;
#[cfg(feature = "2d")]
mod grid2d;
#[cfg(feature = "2d")]
mod grid_capabilities;
#[cfg(all(feature = "2d", feature = "3d"))]
mod live_surface;
#[cfg(feature = "2d")]
mod partition_2d_nav_boundary;
#[cfg(all(feature = "scene-runtime", feature = "2d", feature = "3d"))]
mod partition_nav_bridge;
#[cfg(all(feature = "2d", feature = "3d"))]
mod repath;
#[cfg(feature = "3d")]
mod runtime_navigation;
#[cfg(feature = "2d")]
mod runtime_navigation_2d;
#[cfg(feature = "2d")]
mod soak;
#[cfg(feature = "3d")]
mod tiled_navigation;
#[cfg(feature = "3d")]
mod world_origin;
#[cfg(feature = "2d")]
mod world_origin_2d;
