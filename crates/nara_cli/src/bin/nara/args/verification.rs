use super::*;
use nara_dev_protocol::rebuild::{ReplayDriveMode, ReplayExecutionMode};
use nara_project::workflow::{
    replay::ReplayTolerancePolicy,
    verify::{BudgetOptions, PerfBudgets},
};

#[derive(Subcommand, Debug)]
pub(super) enum VerifyCommand {
    Static {
        #[arg(long)]
        scene: Option<String>,
    },
    Gameplay {
        #[command(flatten)]
        game: Game,
        #[command(flatten)]
        common: Common,
    },
    Perf {
        #[command(flatten)]
        perf: PerfArgs,
        #[command(flatten)]
        common: Common,
    },
    Budget(Runtime),
    All {
        #[command(flatten)]
        game: Game,
        #[command(flatten)]
        perf: PerfArgs,
        #[command(flatten)]
        common: Common,
    },
}
#[derive(Args, Debug, Default)]
pub(super) struct Game {
    #[arg(long)]
    log: Option<PathBuf>,
    #[arg(long)]
    bin: Option<String>,
    #[arg(short = 'F', long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    release: bool,
}
#[derive(Args, Debug, Default)]
pub(super) struct Common {
    #[arg(long)]
    budget: bool,
    #[command(flatten)]
    runtime: Runtime,
}
#[derive(Args, Debug, Default)]
pub(super) struct Runtime {
    #[arg(long)]
    scene: Option<String>,
    #[arg(long)]
    helper: Option<PathBuf>,
    /// JSON, TOML or RON limits, including optional health thresholds from [verify.budget.health].
    #[arg(long)]
    budget_file: Option<PathBuf>,
    #[arg(long)]
    budget_report: Option<PathBuf>,
    #[arg(long)]
    strict: bool,
    #[arg(long)]
    trace_out: Option<PathBuf>,
    #[arg(long,value_parser=nonnegative)]
    max_vram_mb: Option<f64>,
    #[arg(long)]
    max_steady_gpu_allocs: Option<u64>,
    #[arg(long,value_parser=nonnegative)]
    max_frame_p95_ms: Option<f64>,
    #[arg(long)]
    max_resident_assets: Option<u64>,
    #[arg(long)]
    max_entities: Option<u64>,
}
fn nonnegative(s: &str) -> Result<f64, String> {
    s.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.)
        .ok_or_else(|| "expected a finite nonnegative value".into())
}
#[derive(Args, Debug, Default)]
pub(super) struct PerfArgs {
    #[arg(long)]
    max_assets: Option<u64>,
    #[arg(long)]
    max_source_bytes: Option<u64>,
    #[arg(long)]
    max_archive_bytes: Option<u64>,
    #[arg(long)]
    max_cooked_products: Option<u64>,
    #[arg(long)]
    max_draw_calls: Option<u64>,
    #[arg(long)]
    max_frame_ns: Option<u64>,
    #[arg(long)]
    baseline_draw_calls: Option<u32>,
}
#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum VerifySuiteArg {
    Static,
    Gameplay,
    Perf,
    All,
    Budget,
}

impl From<VerifySuiteArg> for VerifySuite {
    fn from(value: VerifySuiteArg) -> Self {
        match value {
            VerifySuiteArg::Static => Self::Static,
            VerifySuiteArg::Gameplay => Self::Gameplay,
            VerifySuiteArg::Perf => Self::Perf,
            VerifySuiteArg::All => Self::All,
            VerifySuiteArg::Budget => Self::Budget,
        }
    }
}

pub(super) fn verify_command(
    command: Option<VerifyCommand>,
    suite: Option<VerifySuiteArg>,
    p: &Path,
    trusted: bool,
) -> Result<Command, ParseError> {
    let suite = suite.map(VerifySuite::from);
    if command.is_some() && suite.is_some() {
        return Err(ParseError::Usage(
            "--suite conflicts with a verify subcommand".into(),
        ));
    }
    let (suite, game, perf, common) = match command {
        Some(VerifyCommand::Static { scene }) => (
            VerifySuite::Static,
            Game::default(),
            PerfArgs::default(),
            Common {
                runtime: Runtime {
                    scene,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        Some(VerifyCommand::Gameplay { game, common }) => {
            (VerifySuite::Gameplay, game, PerfArgs::default(), common)
        }
        Some(VerifyCommand::Perf { perf, common }) => {
            (VerifySuite::Perf, Game::default(), perf, common)
        }
        Some(VerifyCommand::All { game, perf, common }) => (VerifySuite::All, game, perf, common),
        Some(VerifyCommand::Budget(runtime)) => (
            VerifySuite::Budget,
            Game::default(),
            PerfArgs::default(),
            Common {
                budget: true,
                runtime,
            },
        ),
        None => {
            let suite =
                suite.ok_or_else(|| ParseError::Usage("missing verification suite".into()))?;
            (
                suite,
                Game::default(),
                PerfArgs::default(),
                Common {
                    budget: suite == VerifySuite::Budget,
                    ..Default::default()
                },
            )
        }
    };
    let x = common.runtime;
    if suite == VerifySuite::Budget && x.budget_report.is_some() && x.helper.is_some() {
        return Err(ParseError::Usage(
            "--budget-report conflicts with --helper".into(),
        ));
    }
    let mut budget = BudgetOptions {
        report_file: x.budget_report.map(absolute),
        strict: x.strict,
        trace_out: x.trace_out.map(absolute),
        ..Default::default()
    };
    budget.limits.max_vram_mb = x.max_vram_mb;
    budget.limits.max_frame_p95_ms = x.max_frame_p95_ms;
    budget.limits.max_resident_assets = x.max_resident_assets;
    budget.limits.max_steady_gpu_allocs = x.max_steady_gpu_allocs;
    let runtime = common.budget
        || (suite == VerifySuite::All
            && (x.budget_file.is_some() || budget != BudgetOptions::default()));
    if !runtime
        && (budget != BudgetOptions::default()
            || (suite == VerifySuite::Gameplay
                && (x.budget_file.is_some() || x.max_entities.is_some())))
    {
        return Err(ParseError::Usage(
            "runtime budget options require --budget".into(),
        ));
    }
    budget.limits.max_entities = x.max_entities;
    let options = VerifyOptions {
        suite,
        scene: x.scene,
        trust: if trusted {
            ProjectTrust::Trusted
        } else {
            ProjectTrust::Untrusted
        },
        helper: x.helper.map(absolute),
        budget_file: x.budget_file.map(absolute),
        budget: runtime.then_some(budget),
        budgets: PerfBudgets {
            max_entities: if matches!(suite, VerifySuite::Perf | VerifySuite::All) {
                x.max_entities
            } else {
                None
            },
            max_assets: perf.max_assets,
            max_source_bytes: perf.max_source_bytes,
            max_archive_bytes: perf.max_archive_bytes,
            max_cooked_products: perf.max_cooked_products,
            max_draw_calls: perf.max_draw_calls,
            max_frame_ns: perf.max_frame_ns,
            baseline_draw_calls: perf.baseline_draw_calls,
            health: None,
        },
        replay_log: game.log.map(absolute),
        replay: ReplayRunOptions {
            binary: game.bin,
            features: game.features,
            release: game.release,
            ..Default::default()
        },
    };
    options.validate().map_err(ParseError::Usage)?;
    Ok(Command::Verify {
        project: p.to_owned(),
        options: Box::new(options),
    })
}

#[derive(Subcommand, Debug)]
pub(super) enum ReplayCommand {
    Compare {
        expected: PathBuf,
        actual: PathBuf,
        #[command(flatten)]
        rules: Rules,
    },
    Run(Run),
}
#[derive(Args, Debug)]
pub(super) struct Rules {
    #[arg(long,value_parser=["bit-exact","tolerance"],default_value="bit-exact")]
    tier: String,
    #[arg(long)]
    tolerance: Vec<String>,
    #[arg(long)]
    default_tolerance: Option<f64>,
    #[arg(long)]
    event_tick_window: Option<u32>,
}
impl Rules {
    fn verification(self) -> Result<ReplayVerification, String> {
        if self.tier == "bit-exact" {
            if self.default_tolerance.is_some()
                || self.event_tick_window.is_some()
                || !self.tolerance.is_empty()
            {
                return Err("tolerance options require --tier tolerance".into());
            }
            return Ok(ReplayVerification::BitExact);
        }
        let mut policy = ReplayTolerancePolicy::default();
        for spec in self.tolerance {
            let (quantity, value) = spec.split_once('=').ok_or("expected name[unit]=eps")?;
            let (name, unit) = match quantity.split_once('[') {
                Some((name, unit)) => (
                    name,
                    Some(unit.strip_suffix(']').ok_or("missing ]")?.to_owned()),
                ),
                None => (quantity, None),
            };
            policy
                .add_quantity(
                    name.into(),
                    unit,
                    value.parse().map_err(|_| "expected numeric tolerance")?,
                )
                .map_err(|e| e.to_string())?;
        }
        if let Some(e) = self.default_tolerance {
            policy.set_default(e).map_err(|e| e.to_string())?;
        }
        if let Some(w) = self.event_tick_window {
            policy.set_event_tick_window(w).map_err(|e| e.to_string())?;
        }
        Ok(ReplayVerification::CrossIsaTolerance(policy))
    }
}
#[derive(Args, Debug)]
pub(super) struct Run {
    #[arg(long)]
    log: PathBuf,
    #[command(flatten)]
    rules: Rules,
    #[arg(long,conflicts_with_all=["bin","features","release","game_args","mode","drive","continue_ticks"])]
    wasm: Option<PathBuf>,
    #[arg(long)]
    bin: Option<String>,
    #[arg(short = 'F', long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    release: bool,
    #[arg(long,value_parser=["regression","reconstruction"])]
    mode: Option<String>,
    #[arg(long,value_parser=["batch","per-tick","host-frame"])]
    drive: Option<String>,
    #[arg(long)]
    continue_ticks: Option<u32>,
    #[arg(last = true)]
    game_args: Vec<OsString>,
}
pub(super) fn replay_command(
    a: ReplayCommand,
    p: &Path,
    trusted: bool,
) -> Result<Command, ParseError> {
    match a {
        ReplayCommand::Compare {
            expected,
            actual,
            rules,
        } => Ok(Command::ReplayCompare {
            expected: absolute(expected),
            actual: absolute(actual),
            verification: rules.verification().map_err(ParseError::Usage)?,
        }),
        ReplayCommand::Run(x) => {
            if x.continue_ticks
                .is_some_and(|n| !(1..=nara_project::workflow::MAX_STEP_FIXED_TICKS).contains(&n))
            {
                return Err(ParseError::Usage(
                    "--continue-ticks outside fixed step range".into(),
                ));
            }
            let verification = x.rules.verification().map_err(ParseError::Usage)?;
            if (x.mode.is_some() || x.drive.is_some() || x.continue_ticks.is_some())
                && !matches!(verification, ReplayVerification::BitExact)
            {
                return Err(ParseError::Usage(
                    "resumable replay requires bit-exact verification".into(),
                ));
            }
            let flags = ReplayFlags {
                mode: x.mode.map(|s| {
                    if s == "regression" {
                        ReplayExecutionMode::Regression
                    } else {
                        ReplayExecutionMode::Reconstruction
                    }
                }),
                drive: x.drive.map(|s| match s.as_str() {
                    "batch" => ReplayDriveMode::Batch,
                    "per-tick" => ReplayDriveMode::PerTick,
                    _ => ReplayDriveMode::HostFrame,
                }),
                continue_ticks: x.continue_ticks,
            };
            Ok(Command::Replay {
                project: p.to_owned(),
                log: absolute(x.log),
                flags,
                trust: if trusted {
                    ProjectTrust::Trusted
                } else {
                    ProjectTrust::Untrusted
                },
                options: ReplayRunOptions {
                    binary: x.bin,
                    features: x.features,
                    release: x.release,
                    arguments: x.game_args,
                    verification,
                    wasm: x.wasm.map(absolute),
                },
            })
        }
    }
}
