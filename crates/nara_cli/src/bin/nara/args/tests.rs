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
        Command::Export { output, options: ExportOptions { target: ExportTarget::Host, force: false, lockfile: LockfilePolicy::Locked }, json: true, .. }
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
                target: ExportTarget::Host,
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        parse_target("web").unwrap(),
        Command::Export {
            options: ExportOptions {
                target: ExportTarget::Web,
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
