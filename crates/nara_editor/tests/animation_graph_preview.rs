use nara_core::vfs::VfsPath;
use nara_editor::{
    app::EditorApp,
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
    panels::get_str,
    viewport::create_shared_gpu,
};
use nara_project::workflow::ProjectTrust;
use std::{fs, path::PathBuf, time::Duration};

fn project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let assets = tmp.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        tmp.path().join("nara.toml"),
        "[project]\nname = 'Pilot'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(assets.join("pilot.anim.ron.meta"),r#"AssetMeta(id:"919617ea-c89c-4f83-9cce-b084de435a83",importer:"nara.property-animation",settings:())"#).unwrap();
    fs::write(assets.join("pilot.anim.ron"),r#"PropertyAnimationClip(duration_ns:1000000000,mode:Loop,tracks:[(component:"nara.Transform3d",path:"translation",keyframes:[(time_ns:0,value:Vec3((0.0,0.0,0.0))),(time_ns:1000000000,value:Vec3((1.0,0.0,0.0)))])])"#).unwrap();
    fs::write(assets.join("pilot.animgraph.ron.meta"),r#"AssetMeta(id:"919617ea-c89c-4f83-9cce-b084de435a84",importer:"nara.animation-graph",settings:())"#).unwrap();
    fs::write(assets.join("pilot.animgraph.ron"),r#"AnimationGraph(parameters:[(name:"speed",default:Float(0.75)),(name:"jump",default:Trigger),(name:"moving",default:Bool(true))],root:StateMachine((initial:0,states:[(name:"Idle",node:C_),(name:"Run",node:Blend1D((parameter:"speed",samples:[(0.0,C_),(1.0,C_)])))],transitions:[(from:State(0),to:1,conditions:[Bool(parameter:"moving",value:true)],crossfade_ns:200000000)])))"#.replace("C_",r#"Clip((clip:Asset("919617ea-c89c-4f83-9cce-b084de435a83")))"#)).unwrap();
    tmp
}
#[test]
#[ignore = "requires a native WGPU adapter for offscreen rendering"]
fn animation_graph_preview_docked_parameters_and_motion() {
    with_workbench_stack(|| {
        let tmp = project();
        let mut text = editor_text_cache(false);
        let (config, instance) = create_shared_gpu().unwrap();
        let mut gpu = fret_host::SharedGpuContext::from_shared(&config)
            .unwrap()
            .unwrap();
        let (mut app, mut panes) = EditorApp::build(
            compile_editor_blueprint().unwrap(),
            &mut text,
            instance,
            config.errors.clone(),
            Some(tmp.path()),
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        app.open_animation_graph(
            &mut panes.animation.store,
            VfsPath::new("pilot.animgraph.ron").unwrap(),
        )
        .unwrap();
        let dir = std::env::var_os("NARA_EDITOR_CAPTURE_DIR")
            .map_or_else(|| tmp.path().to_owned(), PathBuf::from);
        app.capture_animation_graph_png(
            &mut panes,
            &mut gpu,
            &mut text,
            Duration::from_millis(100),
            &dir.join("graph.png"),
        )
        .unwrap();
        let store = &panes.animation.store;
        assert_eq!(
            get_str(store, "nara.timeline.clip"),
            Some("Idle 50% · Run 50%  Fade 50%")
        );
        assert!(
            get_str(store, "nara.timeline.summary")
                .unwrap()
                .contains("Applied (0.010")
        );
    })
    .unwrap();
}
