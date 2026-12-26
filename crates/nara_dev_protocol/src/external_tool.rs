//! External importer protocol v1. One UTF-8 JSON document per pipe, terminated by EOF.
//! Product paths are portable, relative to the private output directory. A missing name
//! denotes the sole primary product. Other names are stable subproduct identities.
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

pub const EXTERNAL_IMPORTER_PROTOCOL_VERSION: u32 = 1;
pub const MAX_EXTERNAL_STREAM_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_EXTERNAL_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalToolSpec {
    pub tool_id: String,
    pub executable: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    pub extensions: Vec<String>,
    pub version: String,
    pub content_digest: Option<String>,
    pub timeout_ms: u64,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalImporterRequest {
    pub protocol_version: u32,
    pub tool_id: String,
    pub asset_id: String,
    pub source_path: PathBuf,
    pub meta_ron: Option<String>,
    pub output_dir: PathBuf,
    pub target_profile: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalToolStatus {
    Ok,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalDiagnosticLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalToolDiagnostic {
    pub level: ExternalDiagnosticLevel,
    pub code: String,
    pub message: String,
}

/// Preferred archive compression hint carried by the external importer wire protocol.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalProductCompression {
    #[default]
    Auto,
    None,
    Lz4,
    Zstd,
}

impl ExternalProductCompression {
    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalProducedProduct {
    pub path: PathBuf,
    pub name: Option<String>,
    /// Canonical built-in kind name (e.g. `raw`, `image`, `mesh`) or portable namespaced
    /// custom kind (`vendor.asset.v1`). Single-segment unknown names are rejected by the host.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub product_dependencies: Vec<nara_core::source::AssetProductRef>,
    #[serde(default, skip_serializing_if = "ExternalProductCompression::is_auto")]
    pub compression: ExternalProductCompression,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalImporterResponse {
    pub protocol_version: u32,
    pub status: ExternalToolStatus,
    pub products: Vec<ExternalProducedProduct>,
    pub dependencies: Vec<PathBuf>,
    pub diagnostics: Vec<ExternalToolDiagnostic>,
    /// The tool's build identity. The host requires an exact match with the
    /// configured `content_digest` when present, otherwise with `version`.
    /// The host computes the NIC1 cache key separately.
    pub tool_fingerprint: String,
}

fn require(valid: bool, field: &'static str) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, field))
    }
}
fn text(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}
fn path(p: &Path) -> bool {
    p.to_str().is_some_and(|s| text(s, 4096))
}
fn id(s: &str) -> bool {
    text(s, 128) && !s.chars().any(char::is_whitespace)
}
fn suffix(s: &str) -> bool {
    s.len() <= 128
        && s.split('.').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
}

fn hex_blake3(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl ExternalToolSpec {
    pub fn validate(&self) -> io::Result<()> {
        require(id(&self.tool_id), "invalid tool_id")?;
        require(path(&self.executable), "invalid executable")?;
        require(
            self.args.len() <= 128
                && self
                    .args
                    .iter()
                    .all(|s| s.len() <= 4096 && !s.chars().any(char::is_control)),
            "invalid arguments",
        )?;
        require(
            text(&self.version, 128) && self.content_digest.as_ref().is_none_or(|s| hex_blake3(s)),
            "invalid version or digest",
        )?;
        require(
            (100..=300_000).contains(&self.timeout_ms),
            "invalid timeout_ms",
        )?;
        require(
            [self.max_stdout_bytes, self.max_stderr_bytes]
                .into_iter()
                .all(|n| (1..=MAX_EXTERNAL_STREAM_BYTES).contains(&n)),
            "invalid stream cap",
        )?;
        require(
            (1..=64).contains(&self.extensions.len())
                && self
                    .extensions
                    .iter()
                    .all(|s| suffix(s.strip_prefix('.').unwrap_or(s))),
            "invalid extensions",
        )
    }
}

impl ExternalImporterRequest {
    pub fn validate(&self) -> io::Result<()> {
        require(
            self.protocol_version == EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            "unsupported protocol",
        )?;
        require(
            id(&self.tool_id) && id(&self.asset_id) && text(&self.target_profile, 256),
            "invalid request identity",
        )?;
        require(
            path(&self.source_path) && path(&self.output_dir),
            "invalid request path",
        )?;
        require(
            self.meta_ron
                .as_ref()
                .is_none_or(|s| s.len() <= 1024 * 1024),
            "oversized sidecar",
        )
    }
}

impl ExternalImporterResponse {
    pub fn validate(&self) -> io::Result<()> {
        require(
            self.protocol_version == EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            "unsupported protocol",
        )?;
        require(
            text(&self.tool_fingerprint, 256),
            "invalid tool fingerprint",
        )?;
        require(
            self.products.len() <= 1024
                && self.dependencies.len() <= 4096
                && self.diagnostics.len() <= 256,
            "too many response entries",
        )?;
        require(
            self.status != ExternalToolStatus::Ok
                || self.products.iter().filter(|p| p.name.is_none()).count() == 1,
            "expected one primary product",
        )?;
        for product in &self.products {
            require(
                path(&product.path)
                    && suffix(&product.kind)
                    && product.name.as_ref().is_none_or(|s| text(s, 256))
                    && product.product_dependencies.len() <= 256,
                "invalid product",
            )?;
            nara_core::vfs::VfsPath::new(product.path.to_str().unwrap_or_default())?;
        }
        require(
            self.dependencies.iter().all(|p| path(p)),
            "invalid dependency",
        )?;
        require(
            self.diagnostics
                .iter()
                .all(|d| id(&d.code) && text(&d.message, 8192)),
            "invalid diagnostic",
        )
    }
}

/// Read at most `limit + 1` bytes even if the writer never terminates its line.
pub fn read_frame(reader: impl io::Read, limit: usize) -> io::Result<Vec<u8>> {
    require(
        (1..=MAX_EXTERNAL_STREAM_BYTES).contains(&limit),
        "invalid frame cap",
    )?;
    nara_core::vfs::read_stream_bounded(reader, limit)
}

mod json {
    use super::*;
    macro_rules! codec {
        ($ty:ty) => {
            impl $ty {
                pub fn read_json(reader: impl io::Read, limit: usize) -> io::Result<Self> {
                    let frame = read_frame(reader, limit.min(MAX_EXTERNAL_FRAME_BYTES))?;
                    let value: Self = serde_json::from_slice(&frame)?;
                    value.validate()?;
                    Ok(value)
                }
                pub fn to_json(&self) -> io::Result<Vec<u8>> {
                    self.validate()?;
                    let frame = serde_json::to_vec(self)?;
                    require(
                        frame.len() <= MAX_EXTERNAL_FRAME_BYTES,
                        "oversized JSON frame",
                    )?;
                    Ok(frame)
                }
            }
        };
    }
    codec!(ExternalToolSpec);
    codec!(ExternalImporterRequest);
    codec!(ExternalImporterResponse);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tool() -> ExternalToolSpec {
        ExternalToolSpec {
            tool_id: "example.text".into(),
            executable: "tools/text".into(),
            args: vec![],
            extensions: vec![".txt".into()],
            version: "1".into(),
            content_digest: None,
            timeout_ms: 100,
            max_stdout_bytes: 1024,
            max_stderr_bytes: 1024,
        }
    }
    #[test]
    fn protocol_round_trip_and_version_guard() {
        let request = ExternalImporterRequest {
            protocol_version: 1,
            tool_id: tool().tool_id,
            asset_id: "4f99b200-2a5e-4872-8d3d-000000000001".into(),
            source_path: "input.txt".into(),
            meta_ron: Some("(\n)".into()),
            output_dir: "out".into(),
            target_profile: "host".into(),
        };
        let mut response = ExternalImporterResponse {
            protocol_version: 1,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "out.bin".into(),
                name: None,
                kind: "vendor.text".into(),
                product_dependencies: vec![],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "1".into(),
        };
        assert_eq!(
            ExternalToolSpec::read_json(tool().to_json().unwrap().as_slice(), 1024).unwrap(),
            tool()
        );
        assert_eq!(
            ExternalImporterRequest::read_json(request.to_json().unwrap().as_slice(), 1024)
                .unwrap(),
            request
        );
        assert_eq!(
            ExternalImporterResponse::read_json(response.to_json().unwrap().as_slice(), 1024)
                .unwrap(),
            response
        );
        for invalid in ["", " ", "v1\n", "v1\0", &"x".repeat(257)] {
            response.tool_fingerprint = invalid.into();
            assert_eq!(
                response.validate().unwrap_err().to_string(),
                "invalid tool fingerprint"
            );
        }
        response.tool_fingerprint = "1".into();
        response.products[0].path = "../escape.bin".into();
        assert!(response.validate().is_err());
        response.products[0].path = "safe".into();
        response.protocol_version = 2;
        assert!(response.validate().is_err());
    }
    #[test]
    fn rejects_invalid_specs() {
        let invalid: [fn(&mut ExternalToolSpec); 8] = [
            |s| s.tool_id.clear(),
            |s| s.timeout_ms = 99,
            |s| s.timeout_ms = 300001,
            |s| s.max_stderr_bytes = 0,
            |s| s.max_stdout_bytes = MAX_EXTERNAL_STREAM_BYTES + 1,
            |s| s.args.push("bad\n".into()),
            |s| s.extensions = vec!["a..b".into()],
            |s| s.extensions = vec!["../bad".into()],
        ];
        for change in invalid {
            let mut spec = tool();
            change(&mut spec);
            assert!(spec.validate().is_err());
        }
    }
    #[test]
    fn bounded_stream_does_not_wait_for_eof() {
        assert_eq!(
            read_frame(io::repeat(0), 1024).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(read_frame(&b"abc"[..], 3).unwrap(), b"abc");
        assert!(ExternalToolSpec::read_json(tool().to_json().unwrap().as_slice(), 8).is_err());
    }
}
