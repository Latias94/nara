//! Validated commands shared by argument parsing and workflow dispatch.
use nara_cook::process::ProjectTrust;
use nara_project::workflow::{
    asset::{SpriteOptions, TransactionOptions},
    catalog::FindQuery,
    clean::CleanOptions,
    mcp::McpOptions,
    replay::{ReplayRunOptions, ReplayVerification},
    session::{RunOptions, SessionOptions},
    verify::VerifyOptions,
};
use std::{ffi::OsString, path::PathBuf};

#[derive(Debug, Default)]
pub(in crate::cli) struct CheckOptions {
    pub scope: Option<String>,
    pub fix: bool,
    pub dry_run: bool,
    pub max: Option<usize>,
    pub scene: Option<String>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(in crate::cli) struct ReplayFlags {
    pub mode: Option<nara_dev_protocol::rebuild::ReplayExecutionMode>,
    pub drive: Option<nara_dev_protocol::rebuild::ReplayDriveMode>,
    pub continue_ticks: Option<u32>,
}

#[derive(Debug)]
pub(in crate::cli) enum Command {
    Help(serde_json::Value, String),
    #[cfg(feature = "delivery")]
    ShaderCheck(PathBuf),
    Completions(clap_complete::Shell),
    Find(FindQuery),
    Explain(String),
    Codegen {
        project: PathBuf,
        check: bool,
        editor_ipc: Option<PathBuf>,
    },
    Session {
        project: PathBuf,
        options: SessionOptions,
    },
    Probe {
        project: PathBuf,
        path: String,
        ram: Option<u64>,
        plan: bool,
        target_height: Option<f32>,
    },
    Sprite {
        project: PathBuf,
        action: String,
        options: SpriteOptions,
    },
    Scaffold(String),
    Transaction {
        project: PathBuf,
        action: String,
        options: TransactionOptions,
    },
    UiCompile {
        input: PathBuf,
        output: PathBuf,
        check: bool,
    },
    New {
        destination: PathBuf,
        package: String,
        checkout: PathBuf,
        template: nara_project::workflow::StarterTemplate,
    },
    Check {
        project: PathBuf,
        options: CheckOptions,
    },
    Clean {
        project: PathBuf,
        options: CleanOptions,
    },
    Inspect {
        project: PathBuf,
        target: InspectTarget,
    },
    Schema {
        project: PathBuf,
        refresh: bool,
    },
    Run {
        project: PathBuf,
        options: RunOptions,
        game_args: Vec<OsString>,
    },
    ReplayCompare {
        expected: PathBuf,
        actual: PathBuf,
        verification: ReplayVerification,
    },
    Replay {
        project: PathBuf,
        log: PathBuf,
        options: ReplayRunOptions,
        flags: ReplayFlags,
        trust: ProjectTrust,
    },
    Verify {
        project: PathBuf,
        options: Box<VerifyOptions>,
    },
    Mcp {
        project: PathBuf,
        options: McpOptions,
    },
    #[cfg(feature = "delivery")]
    UiPreview {
        project: Option<PathBuf>,
        options: nara_project::workflow::shot::UiPreviewShotOptions,
    },
    #[cfg(feature = "delivery")]
    Auxiliary(nara_project::workflow::shot::AuxiliaryShot),
    #[cfg(feature = "delivery")]
    Capture {
        project: PathBuf,
        options: nara_project::workflow::shot::ShotOptions,
    },
    #[cfg(feature = "delivery")]
    BakeLighting {
        project: PathBuf,
        options: nara_bake_lighting::BakeLightingOptions,
    },
    #[cfg(feature = "delivery")]
    Cook {
        preset: Option<String>,
        project: PathBuf,
        trusted: bool,
    },
    #[cfg(feature = "delivery")]
    Export {
        project: PathBuf,
        output: Option<PathBuf>,
        options: nara_project::workflow::ExportOptions,
    },
}

#[derive(Debug)]
pub(in crate::cli) enum InspectTarget {
    Project,
    Prefab(Option<String>, Option<nara_core::EntityUuid>),
    Scene(String),
    Asset(String),
    SchemaExample(String),
    SpatialDigest(Option<String>),
    SpatialQuery {
        scene: Option<String>,
        spec: String,
    },
    #[cfg(feature = "delivery")]
    ExportProfile(nara_project::workflow::ExportOptions),
}

impl Command {
    pub(in crate::cli) fn has_receipt(&self) -> bool {
        match self {
            Self::Check { options, .. } => options.fix,
            Self::Run { options, .. } => options.supervised,
            Self::Clean { .. }
            | Self::Session { .. }
            | Self::Codegen { .. }
            | Self::Sprite { .. }
            | Self::Transaction { .. }
            | Self::Schema { refresh: true, .. }
            | Self::UiCompile { .. }
            | Self::New { .. } => true,
            #[cfg(feature = "delivery")]
            Self::BakeLighting { .. } | Self::Export { .. } | Self::Cook { .. } => true,
            _ => false,
        }
    }
}
