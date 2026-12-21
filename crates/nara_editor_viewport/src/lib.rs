//! Headless viewport cameras, picking, and editing gestures.

#![forbid(unsafe_code)]

pub mod viewport;
pub mod viewport3d;
pub mod viewport_common;

/// Logical view ID for headless consumers. A renderer can supply its own exact ID type instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderViewId(pub u64);
