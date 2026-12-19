#[cfg(feature = "delivery")]
use super::ExportTarget;
use super::{Command, InspectTarget, StarterTemplate, parse};
#[cfg(feature = "delivery")]
use nara_cook::{cargo::LockfilePolicy, delivery::ExportOptions};

fn parse_starter(options: &[&str]) -> Result<Command, String> {
    parse(
        [
            "new",
            "demo",
            "--package",
            "demo",
            "--nara-checkout",
            "engine",
        ]
        .into_iter()
        .chain(options.iter().copied())
        .map(Into::into),
    )
}

#[test]
fn new_defaults_to_2d_and_selects_an_explicit_template() {
    for (options, expected) in [
        ([].as_slice(), StarterTemplate::TwoD),
        (["--template", "2d"].as_slice(), StarterTemplate::TwoD),
        (["--template", "3d"].as_slice(), StarterTemplate::ThreeD),
    ] {
        assert!(matches!(
            parse_starter(options).unwrap(),
            Command::New { template, .. } if template == expected
        ));
    }
}

#[test]
fn new_rejects_repeated_or_unknown_templates() {
    assert_eq!(
        parse_starter(&["--template", "2d", "--template", "3d"]).unwrap_err(),
        "unexpected or repeated argument \"--template\""
    );
    assert_eq!(
        parse_starter(&["--template", "4d"]).unwrap_err(),
        "unknown starter template \"4d\". Use 2d or 3d"
    );
    assert_eq!(
        parse_starter(&["--template"]).unwrap_err(),
        "missing or invalid value for --template"
    );
    assert_eq!(
        parse_starter(&["--template", "--package"]).unwrap_err(),
        "missing or invalid value for --template"
    );
}

#[test]
fn only_explicit_trust_enables_execution() {
    assert!(parse(["play", "."].map(Into::into)).is_err());
    assert!(parse(["play", ".", "--trusted"].map(Into::into)).is_ok());
    assert!(parse(["play", ".", "--", "--trusted"].map(Into::into)).is_err());
    assert!(parse(["dev"].map(Into::into)).is_err());
    assert!(matches!(
        parse(["dev", "--trusted"].map(Into::into)).unwrap(),
        Command::Play { project, options, .. } if project == std::path::Path::new(".") && options.source
    ));
    assert!(matches!(
        parse(["schema", "."].map(Into::into)).unwrap(),
        Command::Schema { refresh: false, .. }
    ));
    assert!(matches!(
        parse(["schema", ".", "--trusted"].map(Into::into)).unwrap(),
        Command::Schema { refresh: true, .. }
    ));
}

#[test]
fn inspect_parses_each_selector_and_the_json_flag() {
    assert!(matches!(
        parse(["inspect", "."].map(Into::into)).unwrap(),
        Command::Inspect {
            target: InspectTarget::Project,
            json: false,
            ..
        }
    ));
    assert!(matches!(
        parse(["inspect", "game folder", "--scene", "main.scene.ron", "--json"].map(Into::into)).unwrap(),
        Command::Inspect { project, target: InspectTarget::Scene(target), json: true }
            if project.to_str() == Some("game folder") && target == "main.scene.ron"
    ));
    assert!(matches!(
        parse(["inspect", ".", "--json", "--asset", "assets/model.glb"].map(Into::into)).unwrap(),
        Command::Inspect { target: InspectTarget::Asset(target), json: true, .. }
            if target == "assets/model.glb"
    ));
    for options in [
        &["--asset", "model", "--scene", "level"][..],
        &["--scene", "level", "--scene", "other"],
        &["--asset", "--json"],
        &["--json", "--json"],
        &["--trusted"],
    ] {
        assert!(
            parse(
                ["inspect", "."]
                    .into_iter()
                    .chain(options.iter().copied())
                    .map(Into::into)
            )
            .is_err()
        );
    }
}

#[test]
fn check_accepts_json_once_and_schema_keeps_its_options() {
    assert!(matches!(
        parse(["check", ".", "--json"].map(Into::into)).unwrap(),
        Command::Check { json: true, .. }
    ));
    assert!(parse(["check", ".", "--json", "--json"].map(Into::into)).is_err());
    assert!(matches!(
        parse(["schema", ".", "--json", "--trusted"].map(Into::into)).unwrap(),
        Command::Schema {
            json: true,
            refresh: true,
            ..
        }
    ));
    assert!(parse(["schema", ".", "--json", "--json"].map(Into::into)).is_err());
}

#[cfg(feature = "delivery")]
#[test]
fn cooking_can_use_the_cache_and_export_requires_build_trust() {
    assert!(matches!(
        parse(["cook", "."].map(Into::into)).unwrap(),
        Command::Cook {
            trusted: false,
            json: false,
            ..
        }
    ));
    assert!(matches!(
        parse(["cook", ".", "--json", "--trusted"].map(Into::into)).unwrap(),
        Command::Cook {
            trusted: true,
            json: true,
            ..
        }
    ));
    assert!(parse(["export", ".", "--out", "dist"].map(Into::into)).is_err());
    assert!(matches!(
        parse(["export", ".", "--trusted", "--out", "dist", "--json"].map(Into::into)).unwrap(),
        Command::Export { output, options: ExportOptions { target: None, preset: None, force: false, lockfile: LockfilePolicy::Locked }, json: true, .. }
            if output.to_str() == Some("dist")
    ));
    assert!(matches!(
        parse(["export", "--trusted", "--out", "dist", "--unlocked"].map(Into::into)).unwrap(),
        Command::Export {
            options: ExportOptions {
                lockfile: LockfilePolicy::Unlocked,
                ..
            },
            ..
        }
    ));
    assert!(parse(["export", ".", "--trusted", "--out", "--json"].map(Into::into)).is_err());
}

#[cfg(feature = "delivery")]
#[test]
fn export_accepts_only_host_or_web_as_an_explicit_target() {
    let parse_target = |target| {
        parse(
            [
                "export",
                ".",
                "--target",
                target,
                "--out",
                "dist",
                "--trusted",
            ]
            .map(Into::into),
        )
    };
    assert!(matches!(
        parse_target("host").unwrap(),
        Command::Export {
            options: ExportOptions {
                target: Some(ExportTarget::Host),
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        parse_target("web").unwrap(),
        Command::Export {
            options: ExportOptions {
                target: Some(ExportTarget::Web),
                ..
            },
            ..
        }
    ));
    assert!(parse_target("wasm32-unknown-unknown").is_err());
    assert!(parse(["export", ".", "--target", "web", "--out", "dist"].map(Into::into)).is_err());
    assert!(
        parse(
            [
                "export",
                ".",
                "--target",
                "web",
                "--target",
                "host",
                "--out",
                "dist",
                "--trusted"
            ]
            .map(Into::into),
        )
        .is_err()
    );
}

#[test]
fn play_keeps_game_arguments_separate_from_cargo_options() {
    let command = parse(
        [
            "play",
            "game folder",
            "--trusted",
            "--release",
            "--bin",
            "demo",
            "--features",
            "one,two",
            "--",
            "--release",
            "two words",
        ]
        .map(Into::into),
    )
    .unwrap();
    let Command::Play {
        project,
        options,
        game_args,
    } = command
    else {
        panic!("expected a Play command");
    };
    assert_eq!(project.to_str(), Some("game folder"));
    assert_eq!(options.binary.as_deref(), Some("demo"));
    assert_eq!(options.features, ["one", "two"]);
    assert!(options.release);
    assert_eq!(game_args, ["--release", "two words"]);
}

#[test]
fn ui_compile_accepts_inline_output_and_interleaved_flags() {
    let command = parse(
        [
            "ui",
            "compile",
            "--out=generated/ui.fretb",
            "my ui.fret",
            "--check",
        ]
        .map(Into::into),
    )
    .unwrap();
    assert!(matches!(
        command,
        Command::UiCompile { input, output, check: true }
            if input.as_os_str() == "my ui.fret" && output.as_os_str() == "generated/ui.fretb"
    ));
    for invalid in [
        ["ui", "compile", "ui.fret", "--check=true"],
        ["ui", "compile", "ui.fret", "--out="],
        ["ui", "compile", "ui.fret", "--out=ui.fret"],
    ] {
        assert!(parse(invalid.map(Into::into)).is_err(), "{invalid:?}");
    }
}

#[test]
fn help_accepts_a_command_or_nested_subcommand() {
    assert!(matches!(
        parse(["help", "inspect"].map(Into::into)).unwrap(),
        Command::SubcommandHelp(help) if help.contains("nara inspect")
    ));
    assert!(matches!(
        parse(["help", "ui", "compile"].map(Into::into)).unwrap(),
        Command::SubcommandHelp(help) if help.contains("nara ui compile")
    ));
    assert!(parse(["help", "ui", "unknown"].map(Into::into)).is_err());
    for arguments in [
        ["help", "replay"].as_slice(),
        &["help", "replay", "run"],
        &["replay", "--help"],
        &["replay", "run", "--help"],
        &["replay", "compare", "-h"],
    ] {
        assert!(matches!(
            parse(arguments.iter().copied().map(Into::into)).unwrap(),
            Command::SubcommandHelp(help) if help.contains("nara replay run")
        ));
    }
}

#[test]
fn project_flags_are_interleaved_without_consuming_game_arguments() {
    let parse_args = |args: &[&str]| parse(args.iter().map(|arg| (*arg).into()));
    assert!(matches!(
        parse_args(&["inspect", "--scene=level", "game dir", "--json"]).unwrap(),
        Command::Inspect { project, target: InspectTarget::Scene(scene), json: true }
            if project.as_os_str() == "game dir" && scene == "level"
    ));
    assert!(matches!(
        parse_args(&["mcp", "serve", "--trusted", "--project=game dir", "--editor-ipc"]).unwrap(),
        Command::Mcp { project, .. } if project.as_os_str() == "game dir"
    ));
    assert!(matches!(
        parse_args(&["play", "--trusted", "--bin=game", "--project", "game dir", "--", "--project=guest", "--help"]).unwrap(),
        Command::Play { project, game_args, .. }
            if project.as_os_str() == "game dir" && game_args == ["--project=guest", "--help"]
    ));
    assert!(parse_args(&["check", "game dir", "--project=other"]).is_err());
    assert!(parse_args(&["play", "--project=game dir", "--", "--trusted"]).is_err());
}

#[test]
fn inline_project_values_preserve_native_non_unicode_units() {
    use std::ffi::OsString;

    #[cfg(unix)]
    let (argument, expected) = {
        use std::os::unix::ffi::OsStringExt;

        let value = b"project=\xff";
        (
            OsString::from_vec([b"--project=".as_slice(), value].concat()),
            OsString::from_vec(value.to_vec()),
        )
    };
    #[cfg(windows)]
    let (argument, expected) = {
        use std::os::windows::ffi::OsStringExt;

        let value = "project="
            .encode_utf16()
            .chain([0xd800])
            .collect::<Vec<_>>();
        let token = "--project="
            .encode_utf16()
            .chain(value.iter().copied())
            .collect::<Vec<_>>();
        (OsString::from_wide(&token), OsString::from_wide(&value))
    };
    assert!(matches!(
        parse(["check".into(), argument]).unwrap(),
        Command::Check { project, .. } if project.as_os_str() == expected.as_os_str()
    ));
}

#[cfg(feature = "delivery")]
#[test]
fn export_and_inspect_parse_named_presets() {
    let Command::Export { options, .. } =
        parse(["export", "--trusted", "--out=dist", "--preset=site"].map(Into::into)).unwrap()
    else {
        panic!("expected export")
    };
    assert_eq!(options.preset.as_deref(), Some("site"));
    assert_eq!(options.target, None);
    let Command::Inspect {
        target: InspectTarget::ExportProfile(options),
        json,
        ..
    } = parse(
        [
            "inspect",
            "export-profile",
            "--preset",
            "site",
            "--target=web",
            "--json",
        ]
        .map(Into::into),
    )
    .unwrap()
    else {
        panic!("expected profile inspection")
    };
    assert!(json);
    assert_eq!(options.target, Some(ExportTarget::Web));
    assert_eq!(options.preset.as_deref(), Some("site"));
    for args in [
        vec!["inspect", "export-profile", "--preset"],
        vec!["inspect", "export-profile", "--preset=a", "--preset=b"],
        vec![
            "export",
            "--out=dist",
            "--trusted",
            "--preset=a",
            "--preset=b",
        ],
    ] {
        assert!(parse(args.into_iter().map(Into::into)).is_err());
    }
}
