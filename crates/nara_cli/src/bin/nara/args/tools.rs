use super::*;
fn number<T: std::str::FromStr>(a: &mut Arguments, flag: &str) -> Result<T, String> {
    text_arg(a, flag)?
        .parse()
        .map_err(|_| format!("invalid value for {flag}"))
}
pub(super) fn find(mut a: Arguments) -> Result<Command, String> {
    let mut query = FindQuery::default();
    while let Some(arg) = a.next_option()? {
        match arg.to_str() {
            Some("--limit") if query.limit.is_none() => {
                query.limit = Some(number(&mut a, "--limit")?)
            }
            Some(text) if is_positional(&arg) && query.query.is_none() => {
                if query.topic.is_none()
                    && let Some(topic) = FindTopic::ALL.into_iter().find(|v| v.as_str() == text)
                {
                    query.topic = Some(topic)
                } else {
                    query.query = Some(text.into())
                }
            }
            _ => return Err(unknown_option(&arg)),
        }
    }
    Ok(Command::Find(query))
}
pub(super) fn asset(mut a: Arguments) -> Result<Command, String> {
    let action = text_arg(&mut a, "asset action")?;
    match action.as_str() {
        "probe" | "plan" => {
            let mut ram = None;
            let mut path = None;
            while let Some(opt) = a.next_option()? {
                match opt.to_str() {
                    Some("--max-ram-mb") if ram.is_none() => {
                        let mb: u64 = number(&mut a, "--max-ram-mb")?;
                        if !(1..=512).contains(&mb) {
                            return Err("--max-ram-mb must be in 1..=512".into());
                        }
                        ram = Some(mb * 1024 * 1024)
                    }
                    Some(s) if is_positional(&opt) && path.is_none() => path = Some(s.to_string()),
                    _ => return Err(unknown_option(&opt)),
                }
            }
            Ok(Command::Probe {
                project: a.project(),
                path: path.ok_or("missing asset path")?,
                plan: action == "plan",
                ram,
            })
        }
        "shader-scaffold" => {
            let role = text_arg(&mut a, "shader role")?;
            a.end()?;
            if !matches!(role.as_str(), "2d" | "3d" | "post" | "ui") {
                return Err("expected 2d, 3d, post or ui".into());
            }
            Ok(Command::Scaffold(role))
        }
        "mv" | "cp" | "apply" | "sprite-slice" | "sprite-atlas" => {
            let mut paths = vec![];
            let mut dry_run = false;
            while let Some(arg) = a.next_option()? {
                if arg == "--dry-run" && !dry_run {
                    dry_run = true
                } else if is_positional(&arg) && paths.len() < 2 {
                    paths.push(arg.into())
                } else {
                    return Err(unknown_option(&arg));
                }
            }
            if paths.is_empty() || matches!(action.as_str(), "mv" | "cp") && paths.len() != 2 {
                return Err("expected source and, for mv/cp, destination".into());
            }
            Ok(Command::Transaction {
                action,
                paths,
                dry_run,
            })
        }
        _ => Err(format!("unknown asset action '{action}'")),
    }
}
pub(super) fn session(mut a: Arguments) -> Result<Command, String> {
    let action = text_arg(&mut a, "session action")?;
    match action.as_str() {
        "start" => return parse_run(a, true),
        "pause" | "resume" | "step" | "status" | "observe" | "patch" | "sync" | "events"
        | "rebuild" | "cancel" | "stop" => {}
        _ => return Err(format!("unknown session action '{action}'")),
    }
    let mut opts = SessionOptions {
        action,
        ..Default::default()
    };
    while let Some(opt) = a.next_project_option()? {
        match (opts.action.as_str(), opt.to_str()) {
            ("events", Some("--since")) if opts.since.is_none() => {
                opts.since = Some(number(&mut a, "--since")?)
            }
            ("events", Some("--limit")) if opts.limit.is_none() => {
                opts.limit = Some(number(&mut a, "--limit")?)
            }
            ("events", Some("--channel")) if opts.channel.is_none() => {
                opts.channel = Some(
                    EventChannel::parse(&text_arg(&mut a, "--channel")?)
                        .ok_or("unknown event channel")?,
                )
            }
            ("step", Some("--ticks")) if opts.ticks.is_none() => {
                opts.ticks = Some(number(&mut a, "--ticks")?)
            }
            ("patch", Some("--patch")) | ("cancel", Some("--op")) if opts.payload.is_none() => {
                opts.payload = Some(text_arg(&mut a, "payload")?)
            }
            _ => return Err(unknown_option(&opt)),
        }
    }
    if opts
        .ticks
        .is_some_and(|n| !(1..=nara_project::workflow::MAX_STEP_FIXED_TICKS).contains(&n))
    {
        return Err("--ticks is outside the fixed-step range".into());
    }
    Ok(Command::Session {
        project: a.project(),
        options: opts,
    })
}
