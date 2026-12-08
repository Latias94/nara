#![cfg(all(feature = "authoring", feature = "cooked"))]

#[test]
fn authored_recursion_accepts_32_graph_levels_and_rejects_33() {
    use nara_scene::animation::graph::{AnimationGraphError, AnimationGraphSource};

    const MAX_DEPTH: usize = 32;

    let asset = nara_core::AssetId::try_from_uuid(uuid::Uuid::from_u128(1)).unwrap();
    let mut node = format!(r#"Clip((clip: Asset("{asset}")))"#);
    let wrap = |node: &str| format!(r#"Blend1D((parameter: "x", samples: [(0.0, {node})]))"#);
    for _ in 1..MAX_DEPTH {
        node = wrap(&node);
    }
    let source = |node| {
        format!(r#"AnimationGraph(parameters: [(name: "x", default: Float(0.0))], root: {node})"#)
    };
    assert!(AnimationGraphSource::from_ron(&source(&node)).is_ok());
    assert!(matches!(
        AnimationGraphSource::from_ron(&source(&wrap(&node))),
        Err(AnimationGraphError::InvalidGraph(_))
    ));
}
