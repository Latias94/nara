use super::*;
use args::AssetMode;
use nara_cook::process::SupervisedProcess;
use nara_project::workflow::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionSpec,
    replay::{ReplayRunOptions, read_recording},
    session::{build_game, supervise},
};
pub(super) fn run(
    project: &Path,
    options: &RunOptions,
    game_args: &[OsString],
    g: &Global,
) -> Outcome {
    let package = CargoPackage::read(project)?;
    let binary = options
        .binary
        .as_deref()
        .unwrap_or_else(|| package.default_binary());
    let mut features: Vec<_> = package
        .required_features(binary)
        .iter()
        .chain(&options.features)
        .map(String::as_str)
        .collect();
    if matches!(options.assets, AssetMode::Source) {
        if !package.has_feature("source") {
            return Err("nara run --source requires a project with a source Cargo feature".into());
        }
        features.extend(
            ["desktop", "source", "hot-reload"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    }
    let needs_dev_agent = options.supervised
        || matches!(
            options.mode,
            Some(DevLaunchMode::Headless | DevLaunchMode::Offscreen)
        );
    if matches!(options.assets, AssetMode::Cooked) {
        if options.supervised {
            return Err(
                "Supervised mode cannot be combined with --cooked (shipping cooked builds omit dev-agent)"
                    .into(),
            );
        }
        if features
            .iter()
            .any(|f| matches!(*f, "source" | "hot-reload"))
        {
            return Err("The selected binary requires source assets".into());
        }
        features.extend(
            ["desktop", "cooked"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    } else if needs_dev_agent {
        features.extend(package.supervised_features(binary));
    }
    features.sort_unstable();
    features.dedup();
    let request = BuildRequest {
        features: &features,
        release: options.release,
        no_default_features: !matches!(options.assets, AssetMode::Project),
        ..BuildRequest::new(project, package.name(), binary)
    };
    let interrupted = watch_interrupt()?;
    let stop = || interrupted.load(Ordering::Relaxed);
    let console = WorkflowConsole::start(g)?;
    let mut ds = vec![];
    let result = build_interruptible(&request, ProjectTrust::Trusted, stop, |event| {
        if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
            collect_build_diagnostics(diagnostic, &mut ds);
        }
        console.build(event)
    });
    let executable = match result {
        Ok(path) => path,
        Err(e) => {
            console.finish(&interrupted);
            ds.push(Diagnostic::from(&e));
            return Ok(Report::new(json!({})).with(ds));
        }
    };
    let launch = DevLaunchConfig::new(options.mode.unwrap_or(DevLaunchMode::Windowed));
    if stop() || !nara_cook::diagnostics::diagnostics_ok_with_policy(&ds, g.deny_warnings) {
        console.finish(&interrupted);
        if stop() {
            ds.push(Diagnostic::error(
                "nara.build.interrupted",
                "run",
                "Build interrupted",
            ));
        }
        return Ok(Report::new(json!({})).with(ds));
    }
    let root = std::path::absolute(project)?;
    let executable = root.join(executable);
    if options.supervised {
        console.finish(&interrupted);
        let spec = DevSessionSpec {
            executable,
            working_dir: root,
            args: game_args.to_vec(),
            launch,
            startup_timeout: Duration::from_secs(30),
            extra_env: vec![],
        };
        let mut r = supervise(project, spec, options, stop)?;
        r.diagnostics.extend(ds);
        return Ok(r.into());
    }
    let encoded = launch.encode_env()?;
    let mut child = if options.mode.is_some() {
        SupervisedProcess::spawn_with_stdin(
            &root,
            &executable,
            game_args,
            &[(
                nara_dev_protocol::dev_channel::DEV_LAUNCH_CONFIG_ENV,
                encoded.as_ref(),
            )],
            |_| Ok(()),
        )?
    } else {
        SupervisedProcess::spawn(&root, &executable, game_args)?
    };
    let status = wait_for_game(console, &interrupted, g.machine(), move |mut emit| {
        child.wait(stop, &mut emit)
    })?;
    let mut report =
        Report::new(json!({"binary":binary,"status":status.code(),"mode":launch.mode}))
            .text("")
            .with(ds);
    if !status.success() || stop() {
        report.failure = Some(if stop() || status.code().is_none() {
            FailureKind::Tool
        } else {
            FailureKind::Domain
        });
        report.diagnostics.push(Diagnostic::error(
            "nara.run.exit",
            "run",
            format!("game exited with {status}"),
        ));
    }
    Ok(report)
}

// The waiter owns the child. It releases the process tree before draining the console,
// even if the platform wait fails while the child is still running.
fn wait_for_game(
    console: WorkflowConsole,
    interrupted: &AtomicBool,
    machine: bool,
    wait: impl FnOnce(&mut dyn FnMut(OutputLine)) -> io::Result<std::process::ExitStatus>,
) -> io::Result<std::process::ExitStatus> {
    let result = wait(&mut |line| {
        if machine {
            console.stderr(line)
        } else {
            console.game(line)
        }
    });
    console.finish(interrupted);
    result
}

#[cfg(test)]
#[path = "../../../tests/support/session_wait.rs"]
mod tests;

fn invalid_log(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::FileTooLarge
            | io::ErrorKind::UnexpectedEof
    )
}
pub(super) fn resumable(
    project: &Path,
    log: &Path,
    options: ReplayRunOptions,
    flags: args::ReplayFlags,
    g: &Global,
) -> Outcome {
    if !g.trusted {
        return Ok(Report::error(
            FailureKind::Tool,
            "nara.replay.untrusted_project",
            "Replay execution requires --trusted",
        ));
    }
    let recording = match read_recording(log) {
        Err(e) if !invalid_log(&e) => {
            return Ok(Report::error(
                FailureKind::Tool,
                "nara.replay.log_read",
                e.to_string(),
            ));
        }
        Ok(log) => log,
        Err(e) => {
            return Ok(Report::error(
                FailureKind::Domain,
                "nara.replay.invalid_log",
                e.to_string(),
            ));
        }
    };
    let interrupted = watch_interrupt()?;
    let mut ds = vec![];
    let initial = RunOptions {
        binary: options.binary,
        release: options.release,
        features: options.features,
        ..Default::default()
    };
    let executable = match build_game(
        project,
        &initial,
        None,
        false,
        || interrupted.load(Ordering::Relaxed),
        &mut ds,
    ) {
        Ok(path) => path,
        Err(e) => {
            ds.push(Diagnostic::error("nara.replay.build_failed", "replay", e));
            return Ok(Report::new(json!({})).with(ds));
        }
    };
    let mut launch = DevLaunchConfig::new(DevLaunchMode::Headless);
    launch.initially_paused = true;
    let mut session = DevSession::spawn_supervised(
        DevSessionSpec {
            working_dir: std::path::absolute(project)?,
            executable,
            launch,
            args: options.arguments,
            extra_env: vec![],
            startup_timeout: Duration::from_secs(30),
        },
        "nara-replay",
        || interrupted.load(Ordering::Acquire),
    )?;
    let count = flags.continue_ticks.unwrap_or(1);
    let target = recording.last_tick();
    let mut stop = || interrupted.load(Ordering::Relaxed);
    let result = recording.drive(
        &mut session,
        target,
        flags.mode.unwrap_or_default(),
        flags.drive.unwrap_or_default(),
        &mut stop,
    );
    let mut data = match result {
        Ok(r) => json!(r),
        Err(e) => {
            let kind = if matches!(
                e,
                nara_project::dev_session::replay::ReplayDriveError::Session(_)
            ) {
                FailureKind::Tool
            } else {
                FailureKind::Domain
            };
            ds.push(Diagnostic::error(
                "nara.replay.failed",
                "replay",
                e.to_string(),
            ));
            return Ok(Report::new(json!({})).with(ds).failed(kind));
        }
    };
    if count > 1 {
        let epoch = session.observe_state_cancellable(stop)?.stamp.session_epoch;
        for i in 2..=count {
            data["final_state_digest"] = nara_project::dev_session::replay::continue_tick(
                &mut session,
                epoch,
                target + u64::from(i),
                false,
                &mut stop,
            )?
            .into();
        }
    }
    data["continue_ticks"] = count.into();
    data["final_tick"] = (target + u64::from(count)).into();
    session.stop()?;
    Ok(Report::new(data).with(ds))
}
