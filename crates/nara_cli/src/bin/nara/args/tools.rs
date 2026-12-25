use super::*;
fn number<T: std::str::FromStr>(a: &mut Arguments, flag: &str) -> Result<T, String> {
    text_arg(a, flag)?
        .parse()
        .map_err(|_| format!("invalid value for {flag}"))
}
pub(super) fn codegen(mut a: Arguments) -> Result<Command, String> {
    let mut check = false;
    let mut editor_ipc = None;
    while let Some(opt) = a.next_project_option()? {
        match opt.to_str() {
            Some("--check") if !check => check = true,
            Some("--editor-ipc") if editor_ipc.is_none() => {
                editor_ipc = Some(value_path(&mut a, "--editor-ipc")?)
            }
            _ => return Err(unknown_option(&opt)),
        }
    }
    Ok(Command::Codegen {
        project: a.project(),
        check,
        editor_ipc,
    })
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
            let mut target_height = None;
            let mut path = None;
            while let Some(opt) = a.next_option()? {
                match opt.to_str() {
                    Some("--target-height") if action == "plan" && target_height.is_none() => {
                        let h: f32 = number(&mut a, "--target-height")?;
                        if !h.is_finite() || h <= 0. {
                            return Err("--target-height must be finite and positive".into());
                        }
                        target_height = Some(h);
                    }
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
                target_height,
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
        "sprite-slice" | "sprite-atlas" => sprite(a, action),
        "recover" => {
            let mut o = TransactionOptions::default();
            while let Some(arg) = a.next_project_option()? {
                match arg.to_str() {
                    Some("--editor-ipc") if o.editor_ipc.is_none() => {
                        o.editor_ipc = Some(value_path(&mut a, "--editor-ipc")?)
                    }
                    _ => return Err(unknown_option(&arg)),
                }
            }
            Ok(Command::Transaction {
                project: a.project(),
                action,
                options: o,
            })
        }
        "mv" | "cp" | "apply" => {
            let mut o = TransactionOptions::default();
            while let Some(arg) = a.next_option()? {
                match arg.to_str() {
                    Some("--dry-run") if !o.dry_run => o.dry_run = true,
                    Some("--overwrite") if !o.overwrite => o.overwrite = true,
                    Some("--settings") if action == "apply" && o.settings.is_none() => {
                        o.settings = Some(text_arg(&mut a, "--settings")?)
                    }
                    Some("--target-height") if action == "apply" && o.target_height.is_none() => {
                        let h: f32 = number(&mut a, "--target-height")?;
                        if !h.is_finite() || h <= 0. {
                            return Err("--target-height must be finite and positive".into());
                        }
                        o.target_height = Some(h);
                    }
                    Some("--editor-ipc") if o.editor_ipc.is_none() => {
                        o.editor_ipc = Some(value_path(&mut a, "--editor-ipc")?)
                    }
                    _ if is_positional(&arg) && o.paths.len() < 2 => o.paths.push(arg.into()),
                    _ => return Err(unknown_option(&arg)),
                }
            }
            if (action == "apply" && o.paths.len() != 1)
                || (action != "apply" && o.paths.len() != 2)
            {
                return Err(if action == "apply" {
                    "expected a single asset path for apply".into()
                } else {
                    "expected source and destination for mv/cp".into()
                });
            }
            Ok(Command::Transaction {
                project: a.project(),
                action,
                options: o,
            })
        }
        _ => Err(format!("unknown asset action '{action}'")),
    }
}
fn sprite(mut a: Arguments, action: String) -> Result<Command, String> {
    let slice = action == "sprite-slice";
    let mut o = SpriteOptions::default();
    while let Some(arg) = a.next_option()? {
        let flag = arg.to_str().unwrap_or_default();
        let slot = match flag {
            "--cols" if slice => &mut o.cols,
            "--rows" if slice => &mut o.rows,
            "--cell-width" if slice => &mut o.cell_width,
            "--cell-height" if slice => &mut o.cell_height,
            "--padding" if !slice => &mut o.padding,
            "--extrude" if !slice => &mut o.extrude,
            "--max-size" if !slice => &mut o.max_size,
            "--allow-rotation" if !slice && !o.allow_rotation => {
                o.allow_rotation = true;
                continue;
            }
            "--alpha-islands" if slice && !o.alpha_islands => {
                o.alpha_islands = true;
                continue;
            }
            "--dry-run" if !o.dry_run => {
                o.dry_run = true;
                continue;
            }
            "--overwrite" if !o.overwrite => {
                o.overwrite = true;
                continue;
            }
            "--output" if o.output.is_none() => {
                o.output = Some(text_arg(&mut a, flag)?.into());
                continue;
            }
            _ if is_positional(&arg) => {
                o.paths.push(arg.into());
                continue;
            }
            _ => return Err(unknown_option(&arg)),
        };
        if slot.is_some() {
            return Err(unknown_option(&arg));
        }
        let n = number(&mut a, flag)?;
        if n == 0 && !matches!(flag, "--padding" | "--extrude") {
            return Err(format!("{flag} must be positive"));
        }
        *slot = Some(n);
    }
    if o.paths.is_empty() {
        return Err("missing sprite source".into());
    }
    Ok(Command::Sprite {
        project: a.project(),
        action,
        options: o,
    })
}
pub(super) fn session(mut a: Arguments) -> Result<Command, String> {
    let action = text_arg(&mut a, "session action")?;
    match action.as_str() {
        "start" => return parse_run(a, true),
        "pause" | "resume" | "step" | "status" | "observe" | "run" | "checkpoint" | "patch"
        | "sync" | "events" | "rebuild" | "cancel" | "stop" => {}
        _ => return Err(format!("unknown session action '{action}'")),
    }
    let mut opts = SessionOptions {
        action,
        ..Default::default()
    };
    use serde_json::{Value, json};
    let mut args = json!({});
    let mut payload = None;
    let mut paths = Vec::new();
    while let Some(opt) = a.next_project_option()? {
        match (opts.action.as_str(), opt.to_str()) {
            ("rebuild", Some("--mode")) if args.get("mode").is_none() => {
                args["mode"] = json!(replay::mode(&mut a)?)
            }
            ("rebuild", Some("--drive")) if args.get("drive").is_none() => {
                args["drive"] = json!(replay::drive(&mut a)?)
            }
            ("rebuild", Some("--binary")) if args.get("binary").is_none() => {
                args["binary"] = text_arg(&mut a, "--binary")?.into()
            }
            ("rebuild", Some("--replay")) if args.get("replay").is_none() => {
                args["replay"] = text_arg(&mut a, "--replay")?.into()
            }
            ("rebuild", Some("--target-tick")) if args.get("target_tick").is_none() => {
                args["target_tick"] = number::<u64>(&mut a, "--target-tick")?.into()
            }
            ("rebuild", Some("--release")) if args.get("release").is_none() => {
                args["release"] = true.into()
            }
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
            ("step" | "run", Some("--ticks")) if opts.ticks.is_none() => {
                opts.ticks = Some(number(&mut a, "--ticks")?)
            }
            ("observe", Some("--view")) if args.get("view").is_none() => {
                args["view"] = text_arg(&mut a, "--view")?.into()
            }
            ("observe", Some("--filter")) if args.get("filter").is_none() => {
                args["filter"] = serde_json::from_str(&text_arg(&mut a, "--filter")?)
                    .map_err(|e| format!("--filter: {e}"))?
            }
            ("run" | "patch" | "checkpoint" | "cancel", Some("--op"))
                if args.get("op").is_none() =>
            {
                args["op"] = text_arg(&mut a, "--op")?.into()
            }
            ("run" | "patch", Some("--payload")) if payload.is_none() => {
                payload = Some(
                    serde_json::from_str::<Value>(&text_arg(&mut a, "--payload")?)
                        .map_err(|e| format!("--payload: {e}"))?,
                )
            }
            ("sync", Some("--stage")) if args.get("stage").is_none() => {
                args["stage"] = text_arg(&mut a, "--stage")?.into()
            }
            ("sync", Some("--path")) => paths.push(text_arg(&mut a, "--path")?),
            ("sync", Some("--timeout-ms")) if args.get("timeout_ms").is_none() => {
                args["timeout_ms"] = number::<u64>(&mut a, "--timeout-ms")?.into()
            }
            ("checkpoint", Some("--checkpoint-id")) if args.get("checkpoint_id").is_none() => {
                args["checkpoint_id"] = number::<u64>(&mut a, "--checkpoint-id")?.into()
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
    if opts.action == "observe" && args.get("view").is_none() {
        return Err("missing --view".into());
    }
    if opts.action == "patch" && payload.is_none() {
        return Err("missing --payload".into());
    }
    if opts.action == "run"
        && let Some(ticks) = opts.ticks
    {
        args["ticks"] = json!(ticks);
    }
    if let Some(payload) = payload {
        let Value::Object(fields) = payload else {
            return Err("--payload must be an object".into());
        };
        for (key, value) in fields {
            if key == "op" || args.get(&key).is_some() {
                return Err(format!("conflicting --payload field {key}"));
            }
            args[key] = value;
        }
    }
    if opts.action == "run" && args["op"] == "step_fixed" && args.get("ticks").is_none() {
        args["ticks"] = json!(1);
    }
    if opts.action == "sync" {
        args["paths"] = json!(paths);
    }
    if matches!(
        opts.action.as_str(),
        "observe" | "run" | "patch" | "sync" | "checkpoint"
    ) {
        nara_project::workflow::DevSession::validate_command(&opts.action, args.clone())
            .map_err(|e| e.to_string())?;
    }
    opts.arguments = args;
    Ok(Command::Session {
        project: a.project(),
        options: opts,
    })
}
