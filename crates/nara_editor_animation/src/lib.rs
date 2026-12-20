//! Headless authoring for property timelines, animation graphs, and sprite flipbooks.

pub mod animation_graph_preview;
pub mod animation_timeline;
#[cfg(any(unix, windows))]
mod asset_baseline;
#[cfg(any(unix, windows))]
pub mod document_lock;
#[cfg(any(unix, windows))]
pub use document_lock::DocumentLock;
#[cfg(feature = "flipbook")]
pub mod flipbook;
