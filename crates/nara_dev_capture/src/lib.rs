//! Non-polluting multi-camera AOV/SoM capture, contact sheets, and `"why invisible?"` diagnostics.
//!
//! Strictly excluded from all shipping profiles and root `nara` facade dependencies (ADR-011 §1 & §4).

#![forbid(unsafe_code)]

pub use nara_dev_protocol::capture::{
    BlackScreenClassification, CaptureAovKind, CaptureDomain, ContactSheetManifest,
    ContactSheetTile, DiagnosticCameraSpec, DiagnosticProjection, LiveEntityAddress,
    SomCoverageStats, SomDrawKind, SomEntityKey, SomHitSummary, WhyInvisibleReason,
    WhyInvisibleReport,
};
