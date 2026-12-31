use super::*;
use nara_capture_args::{DiffArgs, FrameArgs, SceneSettings};
use nara_project::workflow::shot::{
    ArchiveSelection, AuxiliaryMode, AuxiliaryShot, ShotOptions, UiPreviewShotOptions,
};
#[derive(Subcommand, Debug)]
pub(super) enum CaptureCommand {
    Scene {
        #[arg(short = 'o', long)]
        out: PathBuf,
        #[arg(long, conflicts_with = "archive")]
        cook: bool,
        #[command(flatten)]
        input: Input,
        #[command(flatten)]
        settings: SceneSettings,
        #[command(flatten)]
        helper: Helper,
    },
    Ui {
        file: PathBuf,
        #[arg(short = 'o', long)]
        out: PathBuf,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        scale: Option<f32>,
        #[arg(long)]
        max_nodes: Option<usize>,
        #[arg(long,value_parser=["auto","vulkan","dx12","gl","metal"])]
        backend: Option<String>,
        /// Focused defaults to 64 nodes. Summary omits the node list.
        #[arg(long,value_parser=["summary","focused","full"],default_value="full")]
        detail: String,
        #[command(flatten)]
        helper: Helper,
    },
    Diff {
        #[command(flatten)]
        diff: DiffArgs,
        #[command(flatten)]
        helper: Helper,
    },
    Budget {
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        profile_out: Option<PathBuf>,
        #[command(flatten)]
        settings: FrameArgs,
        #[command(flatten)]
        helper: Helper,
    },
}
#[derive(Args, Debug)]
pub(super) struct Input {
    #[arg(long)]
    scene: Option<String>,
    #[arg(long)]
    pub(super) archive: Option<PathBuf>,
}
#[derive(Args, Debug)]
pub(super) struct Helper {
    #[arg(long)]
    helper: Option<PathBuf>,
    #[arg(long,value_parser=parse_duration,default_value="120s")]
    timeout: Duration,
}
impl Helper {
    fn auxiliary(self, mode: AuxiliaryMode) -> Command {
        Command::Auxiliary(AuxiliaryShot {
            mode,
            helper: self.helper.map(absolute),
            timeout: self.timeout,
        })
    }
}
pub(super) fn capture_command(a: CaptureCommand, g: &Global) -> Result<Command, ParseError> {
    let project = project(g);
    Ok(match a {
        CaptureCommand::Scene {
            out,
            cook,
            input,
            settings,
            helper,
        } => {
            let archive = match input.archive {
                Some(path) => ArchiveSelection::Explicit(project.join(path)),
                None if cook => ArchiveSelection::Cook(if g.trusted {
                    ProjectTrust::Trusted
                } else {
                    ProjectTrust::Untrusted
                }),
                None => ArchiveSelection::Existing,
            };
            Command::Capture {
                project,
                options: ShotOptions {
                    archive,
                    settings: settings.settings(&out).map_err(ParseError::Usage)?,
                    out: absolute(out),
                    scene: input.scene,
                    helper: helper.helper.map(absolute),
                    timeout: helper.timeout,
                },
            }
        }
        CaptureCommand::Ui {
            file,
            out,
            width,
            height,
            scale,
            max_nodes,
            backend,
            detail,
            helper,
        } => {
            let options = UiPreviewShotOptions {
                fret_file: file,
                out: absolute(out),
                width,
                height,
                scale,
                max_nodes,
                backend,
                detail: Some(detail),
                helper: helper.helper.map(absolute),
                timeout_secs: None,
                timeout_ms: Some(helper.timeout.as_millis() as u64),
            };
            options
                .validate()
                .map_err(|e| ParseError::Usage(e.into()))?;
            Command::UiPreview {
                project: Some(project),
                options,
            }
        }
        CaptureCommand::Diff { diff, helper } => helper.auxiliary(AuxiliaryMode::Diff {
            tolerance: diff.tolerance().map_err(ParseError::Usage)?,
            actual: absolute(diff.actual),
            golden: absolute(diff.golden),
            out: diff.out.map(absolute),
        }),
        CaptureCommand::Budget {
            input,
            profile_out,
            settings,
            helper,
        } => helper.auxiliary(AuxiliaryMode::Budget {
            settings: Box::new(settings.settings(true).map_err(ParseError::Usage)?),
            project: input.archive.is_none().then(|| project.clone()),
            archive: input
                .archive
                .map(|path| project.join(path))
                .unwrap_or_else(|| nara_cook::delivery::project_archive(&project)),
            scene: input.scene,
            profile_out: profile_out.map(absolute),
        }),
    })
}
