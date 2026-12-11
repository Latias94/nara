use std::{env, fs, process::ExitCode};

fn main() -> ExitCode {
    let arguments: Vec<_> = env::args().skip(1).collect();
    let [budget, json, scene_flag, scene] = arguments.as_slice() else {
        panic!("unexpected budget probe arguments: {arguments:?}");
    };
    assert_eq!(
        (budget.as_str(), json.as_str(), scene_flag.as_str()),
        ("--budget", "--json", "--scene")
    );
    assert!(fs::exists("nara.toml").unwrap());
    fs::write("budget-probe-ran", scene).unwrap();
    eprintln!("Budget probe measured {scene}");
    println!(
        "{}",
        r#"{"entity_count":11,"cpu_frame_ms":5.5,"gpu_created_buffers":0,"gpu_created_textures":1,"vram_bytes":1048576,"resident_asset_count":3}"#
    );
    if scene == "0193f300-657f-7000-8000-000000000102" {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
