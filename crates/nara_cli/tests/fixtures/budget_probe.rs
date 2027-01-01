use std::{env, fs, process::ExitCode};

pub(super) fn main() -> ExitCode {
    let arguments: Vec<_> = env::args().skip(1).collect();
    let (strict, scene) = match arguments.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["budget", "--json", "--strict", "--scene", scene] => (true, *scene),
        ["budget", "--json", "--scene", scene] => (false, *scene),
        _ => panic!("unexpected budget probe arguments: {arguments:?}"),
    };
    assert!(fs::exists("nara.toml").unwrap());
    fs::write("budget-probe-ran", scene).unwrap();
    eprintln!("Budget probe measured {scene}");
    if let Ok(report) = fs::read_to_string("budget-probe-evidence.json") {
        println!("{report}");
        return ExitCode::SUCCESS;
    }
    if strict {
        println!(r#"{{"schema_version":1,"exit_code":1,"ok":false,"failure_kind":"domain","scene_id":"{scene}","skipped_component_count":2,"skipped_dependency_count":1,"diagnostics":[{{"severity":"error","code":"nara.shot.skipped_component","stage":"shot","message":"Skipped fixture component rows"}}],"snapshots":[{{"entity_count":11,"cpu_frame_ms":5.5,"gpu_created_buffers":0,"gpu_created_textures":1,"vram_bytes":1048576,"resident_asset_count":3}}]}}"#);
        return ExitCode::FAILURE;
    }
    println!(r#"{{"schema_version":1,"ok":true,"exit_code":0,"scene_id":"{scene}","snapshots":[{{"entity_count":11,"cpu_frame_ms":5.5,"gpu_created_buffers":0,"gpu_created_textures":1,"vram_bytes":1048576,"resident_asset_count":3}}]}}"#);
    if scene == "0193f300-657f-7000-8000-000000000102" {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
