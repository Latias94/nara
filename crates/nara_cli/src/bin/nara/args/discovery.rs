use super::{Cli, Command, CommandFactory, ParseError};
use serde_json::{Value, json};

pub(super) fn help(path: &[String]) -> Result<Command, ParseError> {
    let mut root = Cli::command();
    root.build();
    let mut current = &root;
    for name in path {
        current = current
            .find_subcommand(name)
            .filter(|c| !c.is_hide_set())
            .ok_or_else(|| ParseError::Usage(format!("unknown help topic {name}")))?;
    }
    Ok(Command::Help(
        schema(current, &path.join(" "), true),
        current.clone().render_long_help().to_string(),
    ))
}

pub(super) fn path_base(path: &str, id: &str) -> Option<&'static str> {
    match id {
        "project" | "engine_path" | "out" | "trace_out" | "profile_out" | "helper" | "log"
        | "expected" | "actual" | "golden" | "input" | "budget_file" | "budget_report"
        | "compare" | "wasm" | "replay" => Some("cwd"),
        "editor_ipc_dir" => Some("absolute"),
        "destination" if path == "new" => Some("cwd"),
        "archive" => Some("project"),
        "asset" | "source_dir" | "scene" | "destination" | "file" | "path" | "settings"
        | "query"
            if !matches!(path, "find" | "help") =>
        {
            Some("project")
        }
        "source" if path.starts_with("asset ") => Some("project"),
        _ => None,
    }
}
fn mapping(path: &str) -> Option<&'static str> {
    Some(match path {
        "find" | "explain" => "nara_find",
        "check" | "verify" | "verify static" | "verify gameplay" | "verify perf" | "verify all"
        | "verify budget" | "replay compare" => "nara_verify",
        "inspect project"
        | "inspect scene"
        | "inspect asset"
        | "inspect schema"
        | "inspect space"
        | "inspect prefab-provenance" => "nara_inspect",
        "asset probe"
        | "asset plan"
        | "asset apply"
        | "asset shader-check"
        | "asset sprite-slice"
        | "asset sprite-atlas"
        | "asset schema-refresh"
        | "asset bake-lighting"
        | "build" => "nara_asset",
        "session run" | "session step" => "nara_run",
        "session observe" => "nara_observe",
        "session patch" => "nara_patch",
        "session events" => "nara_events",
        "session checkpoint" | "replay run" => "nara_checkpoint",
        "session sync" => "nara_sync",
        "capture scene" | "capture ui" => "nara_capture",
        _ if path.starts_with("session ") => "nara_session",
        _ => return None,
    })
}
fn schema(cmd: &clap::Command, path: &str, include_globals: bool) -> Value {
    let arguments = cmd
        .get_arguments()
        .filter(|arg| !arg.is_hide_set() && (include_globals || !arg.is_global_set()))
        .map(|arg| argument_schema(cmd, path, arg))
        .collect::<Vec<_>>();
    let groups = cmd
        .get_groups()
        .filter(|g| g.is_required_set())
        .map(|group| {
            json!({
                "members": group.get_args().map(|id| id.as_str()).collect::<Vec<_>>(),
                "multiple": group.clone().is_multiple(),
            })
        })
        .collect::<Vec<_>>();
    let children = cmd
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| schema(c, format!("{path} {}", c.get_name()).trim(), false))
        .collect::<Vec<_>>();
    let trusted = matches!(
        path,
        "run"
            | "session start"
            | "export"
            | "asset schema-refresh"
            | "inspect prefab-provenance"
            | "replay run"
            | "verify gameplay"
            | "verify all"
    );
    let delivery = matches!(
        path,
        "build"
            | "export"
            | "inspect export-profile"
            | "asset bake-lighting"
            | "asset shader-check"
            | "asset sprite-slice"
            | "asset sprite-atlas"
            | "capture"
    ) || path.starts_with("capture ");
    let mut result = json!({
        "name": cmd.get_name(),
        "path": path,
        "about": cmd.get_about().map(ToString::to_string),
        "arguments": arguments,
        "required_groups": groups,
        "subcommands": children,
        "requires_trust": trusted,
        "requires_delivery": delivery,
        "mcp": mapping(path),
    });
    match path {
        "mcp serve" => result["trust_when"] = json!("--editor-ipc"),
        "verify" => result["trust_when"] = json!("with --suite gameplay, all, or budget"),
        "verify budget" => result["trust_when"] = json!("without --budget-report"),
        "verify perf" => result["trust_when"] = json!("running a capture or budget helper"),
        _ => (),
    }
    result
}

fn argument_schema(cmd: &clap::Command, path: &str, arg: &clap::Arg) -> Value {
    let id = arg.get_id().as_str();
    // clap exposes conflicts and groups, but has no public getter for requires.
    let requires = match (path, id) {
        ("check", "dry_run") => vec!["fix"],
        ("asset sprite-slice", "cols") => vec!["rows"],
        ("asset sprite-slice", "rows") => vec!["cols"],
        ("asset sprite-slice", "cell_width") => vec!["cell_height"],
        ("asset sprite-slice", "cell_height") => vec!["cell_width"],
        _ => vec![],
    };
    let mut value = json!({
        "id": id,
        "requires": requires,
        "required": arg.is_required_set(),
        "takes_value": arg.get_action().takes_values(),
        "repeatable": matches!(arg.get_action(), clap::ArgAction::Append | clap::ArgAction::Count),
        "long": arg.get_long(),
        "short": arg.get_short(),
        "positional": arg.get_index(),
        "last": arg.is_last_set(),
        "global": arg.is_global_set(),
        "path_base": path_base(path, id),
        "env": arg.get_env().map(|v| v.to_string_lossy()),
        "values": arg.get_possible_values().iter().map(|v| v.get_name()).collect::<Vec<_>>(),
        "defaults": arg.get_default_values().iter().map(|v| v.to_string_lossy()).collect::<Vec<_>>(),
        "conflicts": cmd.get_arg_conflicts_with(arg).iter().map(|a| a.get_id().as_str()).collect::<Vec<_>>(),
    });
    match (path, id) {
        ("session events", "channel") => {
            value["values"] = json!(super::EventChannel::ALL.map(|channel| channel.as_str()))
        }
        (_, "timeout") => value["constraint"] = json!("duration"),
        (_, "target_height") => value["constraint"] = json!("positive_f32"),
        ("check", "fix") => value["requires_values"] = json!({"scope":["all","assets"]}),
        ("verify budget", "helper") => value["conflicts"] = json!(["budget_report"]),
        _ => (),
    }
    if id == "format" {
        value["defaults"] = json!(["human"]);
    }
    value
        .as_object_mut()
        .unwrap()
        .retain(|_, v| !v.is_null() && v != false && !v.as_array().is_some_and(Vec::is_empty));
    value
}

#[test]
#[cfg(feature = "delivery")]
fn documented_schema_matches_clap() {
    let Command::Help(schema, _) = help(&[]).ok().unwrap() else {
        unreachable!()
    };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("command-schema.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap(),
        schema
    );
}
