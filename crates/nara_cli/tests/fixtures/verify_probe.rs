use std::{env, fs, path::Path};

pub(super) fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--version"] {
        println!("nara-shot {}", env!("SHOT_TEST_VERSION"));
    } else if args.starts_with(&["budget".into(), "--json".into(), "--scene".into()]) {
        assert_eq!(args.len(), 4);
        let scene = args[3].to_str().unwrap();
        fs::write("live-budget-probe-ran", scene).unwrap();
        println!(r#"{{"schema_version":1,"scene_id":"{scene}","snapshots":[{{"entity_count":11,"cpu_frame_ms":5.5}}]}}"#);
    } else {
        let arg = |flag| Path::new(&args[args.iter().position(|value| value == flag).unwrap() + 1]);
        assert_eq!(fs::read(arg("--archive")).unwrap(), fs::read("expected-capture.npak").unwrap());
        fs::copy("capture-fixture.png", arg("--out")).unwrap();
        fs::write("perf-probe-ran", b"ok").unwrap();
        let report = fs::read_to_string("capture-report.json").unwrap();
        print!(
            "{}",
            report.replace(
                "\"__capture_out__\"",
                &format!("{:?}", arg("--out").to_string_lossy())
            )
        );
    }
}
