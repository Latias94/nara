use super::*;

fn parse(args: &str) -> Command {
    let words = ["-p", "games/demo"]
        .into_iter()
        .chain(args.split_whitespace())
        .map(OsString::from);
    parse_with(words, &mut Global::default()).ok().unwrap()
}
#[test]
fn replay_compare_and_run_share_the_callers_log() {
    let Command::ReplayCompare {
        expected, actual, ..
    } = parse("replay compare expected.json actual.json")
    else {
        panic!()
    };
    let Command::Replay { project, log, .. } = parse("replay run --log expected.json --trusted")
    else {
        panic!()
    };
    let cwd = env::current_dir().unwrap();
    assert_eq!(project, cwd.join("games/demo"));
    assert_eq!(log, cwd.join("expected.json"));
    assert_eq!(expected, log);
    assert_eq!(actual, cwd.join("actual.json"));
}
#[test]
fn ui_compile_resolves_both_paths_in_the_callers_directory() {
    let Command::UiCompile { input, output, .. } = parse("ui compile hud.fret -o build/hud.fretb")
    else {
        panic!()
    };
    let cwd = env::current_dir().unwrap();
    assert_eq!(input, cwd.join("hud.fret"));
    assert_eq!(output, cwd.join("build/hud.fretb"));
}
#[cfg(feature = "delivery")]
#[test]
fn capture_inputs_and_explicit_outputs_follow_the_caller() {
    use nara_project::workflow::shot::{ArchiveSelection, AuxiliaryMode};
    let cwd = env::current_dir().unwrap();
    let Command::Auxiliary(shot) =
        parse("capture diff a.png b.png --out delta.png --helper bin/helper --timeout 500ms")
    else {
        panic!()
    };
    assert_eq!(shot.timeout, Duration::from_millis(500));
    assert_eq!(shot.helper.unwrap(), cwd.join("bin/helper"));
    let AuxiliaryMode::Diff {
        actual,
        golden,
        out,
        ..
    } = shot.mode
    else {
        panic!()
    };
    assert_eq!(actual, cwd.join("a.png"));
    assert_eq!(golden, cwd.join("b.png"));
    assert_eq!(out.unwrap(), cwd.join("delta.png"));
    let Command::Capture { project, options } =
        parse("capture scene --scene entry -o image.png --timeout 1m30s")
    else {
        panic!()
    };
    assert_eq!(options.timeout, Duration::from_secs(90));
    assert!(matches!(options.archive, ArchiveSelection::Existing));
    assert_eq!(project, cwd.join("games/demo"));
    assert_eq!(options.scene.as_deref(), Some("entry"));
    assert_eq!(options.out, cwd.join("image.png"));
    let Command::Export { output, .. } = parse("export --trusted -o web") else {
        panic!()
    };
    assert_eq!(output.unwrap(), cwd.join("web"));
    let Command::Auxiliary(budget) = parse("capture budget --profile-out metrics.json") else {
        panic!()
    };
    let AuxiliaryMode::Budget {
        archive,
        profile_out,
        ..
    } = budget.mode
    else {
        panic!()
    };
    assert_eq!(archive, nara_cook::delivery::project_archive(&project));
    assert_eq!(profile_out.unwrap(), cwd.join("metrics.json"));
}
#[test]
fn durations_have_a_unit_and_are_positive_and_bounded() {
    for invalid in ["0", "0ms", "5", "NaNs", "infs", "-1s", "1m!", "3601s"] {
        assert!(parse_duration(invalid).is_err(), "{invalid}");
    }
    for (valid, millis) in [
        ("500ms", 500),
        ("5s", 5000),
        ("2m", 120000),
        ("1m30s", 90000),
    ] {
        assert_eq!(
            parse_duration(valid).unwrap(),
            Duration::from_millis(millis)
        );
    }
}
