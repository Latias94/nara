use super::{Command, Launch, ParseError, RunArgs, absolute, parse_duration, run_options};
use clap::{Args, Subcommand};
use nara_project::workflow::{events::EventChannel, session::SessionOptions};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Args, Debug)]
pub(super) struct StartArgs {
    #[arg(long, value_enum)]
    mode: Option<Launch>,
    #[arg(long)]
    source: bool,
    #[arg(long)]
    bin: Option<String>,
    #[arg(short = 'F', long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    release: bool,
    #[arg(last = true)]
    game_args: Vec<OsString>,
}

#[derive(Subcommand, Debug)]
pub(super) enum SessionCommand {
    Start(StartArgs),
    Status,
    Pause,
    Resume,
    Rebuild(SessionRebuild),
    Stop,
    Step {
        #[arg(long)]
        ticks: Option<u32>,
    },
    Observe {
        #[arg(long)]
        view: String,
        #[arg(long)]
        filter: Option<String>,
    },
    Run(SessionOp),
    Patch(SessionPatch),
    Sync(SessionSync),
    Checkpoint(SessionCheckpoint),
    Events(SessionEvents),
}

#[derive(Args, Debug)]
pub(super) struct SessionRebuild {
    #[arg(long,value_parser=["regression","reconstruction"])]
    mode: Option<String>,
    #[arg(long,value_parser=["batch","per-tick","host-frame"])]
    drive: Option<String>,
    #[arg(long)]
    bin: Option<String>,
    #[arg(long)]
    replay: Option<PathBuf>,
    #[arg(long)]
    target_tick: Option<u64>,
    #[arg(long)]
    release: bool,
}

#[derive(Args, Debug)]
pub(super) struct SessionOp {
    #[arg(long)]
    op: String,
    #[arg(long)]
    ticks: Option<u32>,
    #[arg(long)]
    payload: Option<String>,
}

#[derive(Args, Debug)]
pub(super) struct SessionPatch {
    #[arg(long)]
    op: String,
    #[arg(long)]
    payload: String,
}

#[derive(Args, Debug)]
pub(super) struct SessionSync {
    #[arg(long,value_parser=["observed","applied","presented"])]
    stage: String,
    #[arg(long)]
    path: Vec<String>,
    #[arg(long,value_parser=parse_duration)]
    timeout: Option<Duration>,
}

#[derive(Args, Debug)]
pub(super) struct SessionCheckpoint {
    #[arg(long)]
    op: String,
    #[arg(long)]
    checkpoint_id: Option<u64>,
}

#[derive(Args, Debug)]
pub(super) struct SessionEvents {
    #[arg(long)]
    since: Option<u64>,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    channel: Vec<String>,
}

pub(super) fn session_command(a: SessionCommand, p: &Path) -> Result<Command, ParseError> {
    let mut o = SessionOptions::default();
    let mut args = serde_json::json!({});
    match a {
        SessionCommand::Start(x) => {
            use std::io::IsTerminal;
            let mode = x.mode.unwrap_or_else(|| {
                if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                    Launch::Windowed
                } else {
                    Launch::Headless
                }
            });
            let (r, g) = run_options(
                RunArgs {
                    mode: Some(mode),
                    bin: x.bin,
                    features: x.features,
                    source: x.source,
                    cooked: false,
                    release: x.release,
                    game_args: x.game_args,
                },
                true,
            );
            return Ok(Command::Run {
                project: p.to_path_buf(),
                options: r,
                game_args: g,
            });
        }
        SessionCommand::Status => o.action = "status".into(),
        SessionCommand::Pause => o.action = "pause".into(),
        SessionCommand::Resume => o.action = "resume".into(),
        SessionCommand::Stop => o.action = "stop".into(),
        SessionCommand::Step { ticks } => {
            o.action = "step".into();
            o.ticks = ticks
        }
        SessionCommand::Observe { view, filter } => {
            o.action = "observe".into();
            args["view"] = view.into();
            if let Some(v) = filter {
                args["filter"] = serde_json::from_str(&v)
                    .map_err(|e| ParseError::Usage(format!("--filter: {e}")))?
            }
        }
        SessionCommand::Run(x) => {
            o.action = "run".into();
            args["op"] = x.op.into();
            if let Some(v) = x.ticks {
                args["ticks"] = v.into()
            }
            if let Some(payload) = x.payload {
                merge_payload(&mut args, &payload)?;
            }
            if args["op"] == "step_fixed" && args.get("ticks").is_none() {
                args["ticks"] = 1.into();
            }
        }
        SessionCommand::Patch(x) => {
            o.action = "patch".into();
            args["op"] = x.op.into();
            merge_payload(&mut args, &x.payload)?
        }
        SessionCommand::Sync(x) => {
            o.action = "sync".into();
            args["stage"] = x.stage.into();
            args["paths"] = serde_json::json!(x.path);
            if let Some(t) = x.timeout {
                args["timeout_ms"] = serde_json::json!(t.as_millis());
            }
        }
        SessionCommand::Checkpoint(x) => {
            o.action = "checkpoint".into();
            args["op"] = x.op.into();
            if let Some(v) = x.checkpoint_id {
                args["checkpoint_id"] = v.into()
            }
        }
        SessionCommand::Events(x) => {
            o.action = "events".into();
            o.since = x.since;
            o.limit = x.limit;
            o.channels = x
                .channel
                .iter()
                .map(|v| {
                    EventChannel::parse(v)
                        .ok_or_else(|| ParseError::Usage("invalid event channel".into()))
                })
                .collect::<Result<_, _>>()?
        }
        SessionCommand::Rebuild(x) => {
            o.action = "rebuild".into();
            if let Some(v) = x.mode {
                args["mode"] = v.into()
            }
            if let Some(v) = x.drive {
                args["drive"] = v.replace('-', "_").into()
            }
            if let Some(v) = x.bin {
                args["binary"] = v.into()
            }
            if let Some(v) = x.replay {
                args["replay"] = absolute(v).to_string_lossy().into_owned().into()
            }
            if let Some(v) = x.target_tick {
                args["target_tick"] = v.into()
            }
            args["release"] = x.release.into()
        }
    }
    if o.ticks
        .is_some_and(|n| !(1..=nara_project::workflow::MAX_STEP_FIXED_TICKS).contains(&n))
    {
        return Err(ParseError::Usage("invalid tick count".into()));
    }
    if matches!(
        o.action.as_str(),
        "run" | "patch" | "checkpoint" | "observe" | "sync"
    ) {
        nara_project::workflow::DevSession::validate_command(&o.action, args.clone())
            .map_err(|e| ParseError::Usage(e.to_string()))?;
    }
    o.arguments = args;
    Ok(Command::Session {
        project: p.to_path_buf(),
        options: o,
    })
}

fn merge_payload(a: &mut serde_json::Value, s: &str) -> Result<(), ParseError> {
    let v: serde_json::Value =
        serde_json::from_str(s).map_err(|e| ParseError::Usage(format!("--payload: {e}")))?;
    let serde_json::Value::Object(m) = v else {
        return Err(ParseError::Usage("--payload must be an object".into()));
    };
    for (k, v) in m {
        if a.get(&k).is_some() {
            return Err(ParseError::Usage(format!("conflicting payload field {k}")));
        }
        a[&k] = v
    }
    Ok(())
}
