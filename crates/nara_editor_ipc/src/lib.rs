//! Temporary re-export while `nara_editor_core` completes its in-flight branch merge;
//! all Editor Control transport logic now lives in `nara_dev_protocol::editor_ipc::transport`.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

pub use nara_dev_protocol::editor_ipc::transport::*;
