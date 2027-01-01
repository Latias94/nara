use clap::{Args, Parser, Subcommand};
use nara_capture_args::{DiffArgs, FrameArgs, SceneSettings};
use nara_dev_capture::shot::{Options, UiPreviewRequest};
use nara_dev_protocol::visual_verification::CaptureSettings;
use std::{ffi::OsString, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Human,
    Short,
    Json,
    JsonLines,
}

impl OutputFormat {
    pub fn machine(self) -> bool {
        matches!(self, Self::Json | Self::JsonLines)
    }
}

#[derive(Parser, Debug)]
#[command(name = "nara-shot", version, disable_help_subcommand = true)]
struct Cli {
    #[arg(long, global = true, conflicts_with = "format")]
    json: bool,
    #[arg(long, global = true, value_enum)]
    format: Option<OutputFormat>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand, Debug)]
enum Action {
    Scene {
        #[arg(short = 'o', long)]
        out: PathBuf,
        #[arg(long)]
        archive: PathBuf,
        #[arg(long, value_parser = scene_selector)]
        scene: Option<String>,
        #[command(flatten)]
        settings: SceneSettings,
    },
    Ui(UiArgs),
    Diff(DiffArgs),
    Budget {
        #[arg(long)]
        archive: Option<PathBuf>,
        #[arg(long, value_parser = scene_selector)]
        scene: Option<String>,
        #[arg(long)]
        profile_out: Option<PathBuf>,
        #[command(flatten)]
        settings: FrameArgs,
    },
}
#[derive(Args, Debug)]
struct UiArgs {
    file: PathBuf,
    #[arg(short = 'o', long)]
    out: PathBuf,
    #[arg(short = 'p', long)]
    project: Option<PathBuf>,
    #[arg(long, default_value_t = 640)]
    width: u32,
    #[arg(long, default_value_t = 360)]
    height: u32,
    #[arg(long, default_value_t = 1.)]
    scale: f32,
    #[arg(long)]
    max_nodes: Option<usize>,
    #[arg(long)]
    backend: Option<String>,
    /// Focused limits inspection to 64 nodes by default. Full uses the renderer default.
    #[arg(long,value_parser=["summary","focused","full"],default_value="full")]
    detail: String,
}
#[derive(Debug)]
pub enum Command {
    Display(String),
    UiPreview(UiPreviewRequest),
    Diff(crate::diff_cli::Options),
    Capture(Box<Options>, PathBuf),
    Budget(Box<Options>, Option<PathBuf>),
}
fn scene_selector(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("--scene requires a non-empty scene ID or path".into());
    }
    Ok(value.to_owned())
}
pub fn parse(arguments: Vec<OsString>) -> Result<Command, String> {
    nara_capture_args::check_globals(&arguments)?;
    let cli =
        match Cli::try_parse_from(std::iter::once(OsString::from("nara-shot")).chain(arguments)) {
            Ok(c) => c,
            Err(e) if !e.use_stderr() => return Ok(Command::Display(e.to_string())),
            Err(e) => return Err(e.to_string()),
        };
    if cli.json && cli.format.is_some() {
        return Err("--json conflicts with --format".into());
    }
    Ok(match cli.command {
        Action::Scene {
            archive,
            scene,
            out,
            settings,
        } => Command::Capture(
            Box::new(Options {
                archive,
                scene,
                settings: settings.settings(&out)?,
            }),
            out,
        ),
        Action::Diff(d) => Command::Diff(crate::diff_cli::options(d)?),
        Action::Budget {
            archive,
            scene,
            profile_out,
            settings,
        } => Command::Budget(
            Box::new(Options {
                archive: archive
                    .unwrap_or_else(|| nara_core::ProjectWorkspaceLayout::COOK_ARCHIVE_REL.into()),
                scene,
                settings: settings.settings(true)?,
            }),
            profile_out,
        ),
        Action::Ui(a) => {
            nara_dev_protocol::ui_inspect::preview_extent(a.width, a.height, a.scale)?;
            if a.file.extension().is_none_or(|e| e != "fret")
                || a.out
                    .extension()
                    .is_none_or(|e| !e.eq_ignore_ascii_case("png"))
            {
                return Err("expected a .fret input and PNG output".into());
            }
            let mut options = nara_dev_capture::UiPreviewOptions {
                width: a.width,
                height: a.height,
                scale_factor: a.scale,
                ..Default::default()
            };
            if let Some(n) = a.max_nodes.or((a.detail == "focused").then_some(64)) {
                options.max_nodes = n;
            }
            if let Some(backend) = a.backend {
                let mut s = CaptureSettings::default();
                s.parse_option("--backend", &mut std::iter::once(backend.into()))?;
                options.backend = nara_dev_capture::shot::backends(s.backend);
            }
            Command::UiPreview(UiPreviewRequest {
                file: a.file,
                project: a.project,
                out: a.out,
                summary_only: a.detail == "summary",
                options,
            })
        }
    })
}
