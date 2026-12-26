#[cfg(feature = "delivery")]
use super::ExportTarget;
use super::{Command, Global, InspectTarget, StarterTemplate, parse_with};
#[cfg(feature = "delivery")]
use nara_cook::{cargo::LockfilePolicy, delivery::ExportOptions};

fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Command, String> {
    parse_with(args, &mut Global::default()).map_err(|e| match e {
        super::ParseError::Usage(s) => s,
        super::ParseError::Trust(t) => t.into(),
    })
}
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
    assert!(parse(["run", "."].map(Into::into)).is_err());
    assert!(parse(["run", ".", "--trusted"].map(Into::into)).is_ok());
    assert!(parse(["run", ".", "--", "--trusted"].map(Into::into)).is_err());
    assert!(parse(["run", "--source"].map(Into::into)).is_err());
    assert!(matches!(
        parse(["run","--source", "--trusted"].map(Into::into)).unwrap(),
        Command::Run { project, options, .. } if project == std::path::Path::new(".") && matches!(options.assets, super::AssetMode::Source)
    ));
    assert!(matches!(
        parse(["inspect", "schema", "."].map(Into::into)).unwrap(),
        Command::Schema { refresh: false, .. }
    ));
    assert!(matches!(
        parse(["inspect", "schema", ".", "refresh", "--trusted"].map(Into::into)).unwrap(),
        Command::Schema { refresh: true, .. }
    ));
}

#[test]
fn inspect_parses_each_selector_and_global_flags() {
    let mut g = Global::default();
    assert!(
        matches!(parse_with(["--json","inspect","scene","game folder","main.scene.ron"].map(Into::into),&mut g).unwrap(),Command::Inspect{project,target:InspectTarget::Scene(path)} if project.as_os_str()=="game folder"&&path=="main.scene.ron")
    );
    assert!(g.machine());
    assert!(
        matches!(parse(["inspect","asset",".","--json","assets/model.glb"].map(Into::into)).unwrap(),Command::Inspect{target:InspectTarget::Asset(path),..} if path=="assets/model.glb")
    );
    for args in [
        &["inspect", "asset"][..],
        &["inspect", "space", "--digest", "--query", "{}"],
        &["check", "--json", "--json"],
        &["check", "--dry-run"],
        &["check", "--assets", "--schemas"],
        &["run", "--source", "--cooked", "--trusted"],
        &["inspect", "schema", "refresh"],
        &["verify", "--suite", "static"],
        &["check", "--fix-sidecars"],
    ] {
        assert!(
            parse(args.iter().copied().map(Into::into)).is_err(),
            "{args:?}"
        );
    }
}

#[cfg(feature = "delivery")]
#[test]
fn cooking_can_use_the_cache_and_export_requires_build_trust() {
    assert!(matches!(
        parse(["build", "cook", "."].map(Into::into)).unwrap(),
        Command::Cook { trusted: false, .. }
    ));
    assert!(matches!(
        parse(["build", "cook", ".", "--json", "--trusted"].map(Into::into)).unwrap(),
        Command::Cook { trusted: true, .. }
    ));
    assert!(parse(["build", "export", ".", "--out", "dist"].map(Into::into)).is_err());
    assert!(matches!(
        parse(["build","export", ".", "--trusted", "--out", "dist", "--json"].map(Into::into)).unwrap(),
        Command::Export { output, options: ExportOptions { target: None, preset: None, force: false, lockfile: LockfilePolicy::Locked }, .. }
            if output.as_deref() == Some(std::path::Path::new("dist"))
    ));
    assert!(matches!(
        parse(["build", "export", ".", "--trusted"].map(Into::into)).unwrap(),
        Command::Export {
            output: None,
            options: ExportOptions {
                target: None,
                preset: None,
                force: false,
                lockfile: LockfilePolicy::Locked
            },
            ..
        }
    ));
    assert!(matches!(
        parse(
            [
                "build",
                "export",
                "--trusted",
                "--out",
                "dist",
                "--unlocked"
            ]
            .map(Into::into)
        )
        .unwrap(),
        Command::Export {
            options: ExportOptions {
                lockfile: LockfilePolicy::Unlocked,
                ..
            },
            ..
        }
    ));
    assert!(
        parse(["build", "export", ".", "--trusted", "--out", "--json"].map(Into::into)).is_err()
    );
}

#[cfg(feature = "delivery")]
#[test]
fn export_accepts_only_host_or_web_as_an_explicit_target() {
    let parse_target = |target| {
        parse(
            [
                "build",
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
    assert!(
        parse(["build", "export", ".", "--target", "web", "--out", "dist"].map(Into::into))
            .is_err()
    );
    assert!(
        parse(
            [
                "build",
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
            "run",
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
    let Command::Run {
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
            "build",
            "ui",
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
        ["build", "ui", "ui.fret", "--check=true"],
        ["build", "ui", "ui.fret", "--out="],
        ["build", "ui", "ui.fret", "--out=ui.fret"],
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
        parse(["help", "build", "ui"].map(Into::into)).unwrap(),
        Command::SubcommandHelp(help) if help.contains("nara build ui")
    ));
    assert!(parse(["help", "ui", "unknown"].map(Into::into)).is_err());
    for arguments in [
        ["help", "verify", "replay"].as_slice(),
        &["help", "verify", "replay", "run"],
        &["verify", "replay", "--help"],
        &["verify", "replay", "run", "--help"],
        &["verify", "replay", "compare", "-h"],
    ] {
        assert!(matches!(
            parse(arguments.iter().copied().map(Into::into)).unwrap(),
            Command::SubcommandHelp(help) if help.contains("nara verify replay run")
        ));
    }
}

#[test]
fn project_flags_are_interleaved_without_consuming_game_arguments() {
    let parse_args = |args: &[&str]| parse(args.iter().map(|arg| (*arg).into()));
    assert!(matches!(
        parse_args(&["inspect", "scene", "game dir", "level", "--json"]).unwrap(),
        Command::Inspect { project, target: InspectTarget::Scene(scene) }
            if project.as_os_str() == "game dir" && scene == "level"
    ));
    assert!(matches!(
        parse_args(&["mcp", "serve", "--trusted", "--project=game dir", "--editor-ipc"]).unwrap(),
        Command::Mcp { project, .. } if project.as_os_str() == "game dir"
    ));
    assert!(matches!(
        parse_args(&["run", "--trusted", "--bin=game", "--project", "game dir", "--", "--project=guest", "--help"]).unwrap(),
        Command::Run { project, game_args, .. }
            if project.as_os_str() == "game dir" && game_args == ["--project=guest", "--help"]
    ));
    assert!(parse_args(&["check", "game dir", "--project=other"]).is_err());
    assert!(parse_args(&["run", "--project=game dir", "--", "--trusted"]).is_err());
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
    let Command::Export { options, .. } = parse(
        [
            "build",
            "export",
            "--trusted",
            "--out=dist",
            "--preset=site",
        ]
        .map(Into::into),
    )
    .unwrap() else {
        panic!("expected export")
    };
    assert_eq!(options.preset.as_deref(), Some("site"));
    assert_eq!(options.target, None);
    let Command::Inspect {
        target: InspectTarget::ExportProfile(options),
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

    assert_eq!(options.target, Some(ExportTarget::Web));
    assert_eq!(options.preset.as_deref(), Some("site"));
    for args in [
        vec!["inspect", "export-profile", "--preset"],
        vec!["inspect", "export-profile", "--preset=a", "--preset=b"],
        vec![
            "build",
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

#[cfg(feature = "delivery")]
#[test]
fn ui_preview_has_independent_dimensions_and_exclusive_modes() {
    let preview = |extra: &[&str]| {
        parse(
            ["capture", "--ui-preview", "ui/hud.fret"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(Into::into),
        )
    };
    let Command::UiPreview { project, options } = preview(&[
        "game", "--out", "hud.png", "--width", "8192", "--scale", "0.5",
    ])
    .unwrap() else {
        panic!()
    };
    assert_eq!(project.unwrap(), std::path::Path::new("game"));
    assert_eq!(
        (options.width, options.height, options.scale),
        (Some(8192), None, Some(0.5))
    );
    assert!(preview(&[]).is_err());
    for extra in [
        &["--offline"][..],
        &["--session", "1"],
        &["--cook"],
        &["--scale", "NaN"],
        &["--width", "0"],
        &["--height", "8193"],
    ] {
        assert!(
            preview(&[&["--out", "hud.png"][..], extra].concat()).is_err(),
            "{extra:?}"
        );
    }
}

#[test]
fn clean_parses_scopes_dry_run_and_rejects_duplicates() {
    let Command::Clean { project, options } = parse(["clean"].map(Into::into)).unwrap() else {
        panic!("expected clean");
    };
    assert_eq!(project, std::path::Path::new("."));
    assert_eq!(options, super::CleanOptions::default());

    let Command::Clean { project, options } = parse(
        [
            "clean",
            "my-game",
            "--cache",
            "--cook",
            "--rebuild",
            "--run",
            "--trash",
            "--local",
            "--all",
            "--shared-cache",
            "--gpu-cache",
            "--dry-run",
        ]
        .map(Into::into),
    )
    .unwrap() else {
        panic!("expected clean");
    };
    assert_eq!(project, std::path::Path::new("my-game"));
    assert!(
        options.cache
            && options.cook
            && options.rebuild
            && options.run
            && options.trash
            && options.local
            && options.all
            && options.shared_cache
            && options.gpu_cache
            && options.dry_run
    );
    assert!(parse(["clean", "--cache", "--cache"].map(Into::into)).is_err());
    assert!(parse(["clean", "--unknown"].map(Into::into)).is_err());
    assert!(matches!(
        parse(["help", "clean"].map(Into::into)).unwrap(),
        Command::SubcommandHelp(help) if help.contains("nara clean")
    ));
}
