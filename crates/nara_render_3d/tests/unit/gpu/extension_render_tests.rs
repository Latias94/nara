#![allow(dead_code, unused_imports)]

use super::readback as common;
include!("../../common/extensions.rs");

#[path = "extension_render_tests/private_audit.rs"]
mod private_audit;
#[path = "extension_render_tests/private_scale.rs"]
mod private_scale;
#[path = "extension_render_tests/pso.rs"]
mod pso;
#[path = "extension_render_tests/scene_color_graph.rs"]
mod scene_color_graph;

#[cfg(feature = "interaction")]
#[path = "extension_render_tests/lod_presentation.rs"]
mod lod_presentation;
