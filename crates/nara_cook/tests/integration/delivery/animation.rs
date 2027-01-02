use super::*;

#[test]
fn cook_packs_animation_graph_clip_dependencies_and_enforces_their_kind() {
    use nara_animation::graph::CookedAnimationGraph;

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("assets");
    let graph: AssetId = ENTRY.parse().unwrap();
    let clip: AssetId = UNUSED.parse().unwrap();
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{graph}']\n",
        ),
    )
    .unwrap();
    let write = |file: &str, importer: &str, id, source: &str| {
        fs::write(assets.join(file), source).unwrap();
        fs::write(
            assets.join(format!("{file}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#,),
        )
        .unwrap();
    };
    write(
        "run.animgraph.ron",
        "nara.animation-graph",
        graph,
        &format!(r#"AnimationGraph(root: Clip((clip: Asset("{clip}"))))"#,),
    );
    write(
        "run.anim.ron",
        "nara.property-animation",
        clip,
        "PropertyAnimationClip(duration_ns: 20, tracks: [])",
    );
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let archive = NpakArchive::open(cook().unwrap().archive).unwrap();
    let bytes = archive
        .read_kind(graph, NpakEntryKind::AnimationGraph)
        .unwrap();
    assert_eq!(NpakEntryKind::AnimationGraph.to_wire(), 21);
    assert_eq!(
        CookedAnimationGraph::from_cooked(&bytes)
            .unwrap()
            .clip_dependencies(),
        &[AssetProductRef::primary(clip)]
    );
    assert!(
        archive
            .read_kind(clip, NpakEntryKind::PropertyAnimation)
            .is_ok()
    );

    fs::remove_file(assets.join("run.anim.ron")).unwrap();
    fs::remove_file(assets.join("run.anim.ron.meta")).unwrap();
    write("run.bin", "nara.raw", clip, "not a clip");
    assert!(matches!(cook(), Err(DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::PropertyAnimation, actual: NpakEntryKind::Raw,
    }) if owner == AssetProductRef::primary(graph) && reference == AssetProductRef::primary(clip)));
}
