use super::*;

#[test]
fn schedules_forward_references_and_preserves_ready_pass_order() {
    let (setup, scene, post, present, independent) = (
        PassId("setup"),
        PassId("scene"),
        PassId("post"),
        PassId("present"),
        PassId("independent"),
    );
    let (color, output) = (ResourceId("color"), ResourceId("output"));
    let mut graph = RenderGraph::new();
    graph.add_pass(present, &[output], &[], &[post]);
    graph.add_pass(post, &[color], &[output], &[]);
    graph.add_pass(scene, &[], &[color], &[setup]);
    graph.add_pass(setup, &[], &[], &[]);
    graph.add_pass(independent, &[], &[], &[]);
    graph.transient(color, ());
    graph.import(output);

    let compiled = graph.compile().unwrap();
    assert_eq!(
        compiled.pass_order(),
        &[setup, scene, post, present, independent]
    );
    assert_eq!(compiled.slot(color), Some(0));
    assert_eq!(compiled.slot(output), None);
}

#[test]
fn schedules_two_targets_and_an_in_place_overlay_in_one_graph() {
    let offscreen = ResourceId("offscreen");
    let surface_scene = ResourceId("surface.scene");
    let surface_hud = ResourceId("surface.hud");
    let atlas = ResourceId("atlas");
    let draw_offscreen = PassId("draw_offscreen");
    let draw_surface = PassId("draw_surface");
    let capture_scene = PassId("capture_scene");
    let draw_hud = PassId("draw_hud");
    let mut graph = RenderGraph::<()>::new();
    for resource in [offscreen, surface_scene, surface_hud, atlas] {
        graph.import(resource);
    }
    graph.add_pass(draw_hud, &[surface_scene], &[surface_hud], &[capture_scene]);
    graph.add_pass(draw_surface, &[offscreen], &[surface_scene], &[]);
    graph.add_pass(draw_offscreen, &[atlas], &[offscreen], &[]);
    graph.add_pass(capture_scene, &[surface_scene], &[], &[]);

    let compiled = graph.compile().unwrap();
    assert_eq!(
        compiled.pass_order(),
        &[draw_offscreen, draw_surface, capture_scene, draw_hud]
    );
    assert!(compiled.slot_descriptors().is_empty());
}

#[test]
fn shares_slots_by_descriptor_after_last_use() {
    let first = ResourceId("first");
    let overlapping = ResourceId("overlapping");
    let last_pass_output = ResourceId("last_pass_output");
    let reused = ResourceId("reused");
    let different = ResourceId("different");
    let unused = ResourceId("unused");
    let write_first = PassId("write_first");
    let write_overlapping = PassId("write_overlapping");
    let last_read = PassId("last_read");
    let write_later = PassId("write_later");
    let mut graph = RenderGraph::new();
    graph.transient(reused, "rgba8");
    graph.transient(first, "rgba8");
    graph.transient(overlapping, "rgba8");
    graph.transient(last_pass_output, "rgba8");
    graph.transient(different, "rgba16");
    graph.transient(unused, "rgba8");
    graph.add_pass(write_later, &[], &[reused, different], &[last_read]);
    graph.add_pass(write_overlapping, &[first], &[overlapping], &[]);
    graph.add_pass(last_read, &[first, overlapping], &[last_pass_output], &[]);
    graph.add_pass(write_first, &[], &[first], &[]);

    let compiled = graph.compile().unwrap();
    assert_eq!(compiled.slot(first), Some(0));
    assert_eq!(compiled.slot(overlapping), Some(1));
    assert_eq!(compiled.slot(last_pass_output), Some(2));
    assert_eq!(compiled.slot(reused), Some(0));
    assert_eq!(compiled.slot(different), Some(3));
    assert_eq!(compiled.slot(unused), None);
    assert_eq!(
        compiled.slot_descriptors(),
        &["rgba8", "rgba8", "rgba8", "rgba16"]
    );
}

#[test]
fn rejects_undeclared_reads_and_writes() {
    let pass = PassId("pass");
    let missing = [ResourceId("missing")];
    for (reads, writes) in [(&missing[..], &[][..]), (&[][..], &missing[..])] {
        let mut graph = RenderGraph::<()>::new();
        graph.add_pass(pass, reads, writes, &[]);

        assert_eq!(
            graph.compile().unwrap_err(),
            GraphError::UndeclaredResource {
                pass,
                resource: missing[0],
            }
        );
    }
}

#[test]
fn rejects_an_undeclared_explicit_dependency() {
    let pass = PassId("pass");
    let after = PassId("missing");
    let mut graph = RenderGraph::<()>::new();
    graph.add_pass(pass, &[], &[], &[after]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::UndeclaredPass { pass, after }
    );
}

#[test]
fn rejects_a_transient_read_without_a_producer() {
    let pass = PassId("pass");
    let resource = ResourceId("transient");
    let mut graph = RenderGraph::new();
    graph.transient(resource, ());
    graph.add_pass(pass, &[resource], &[], &[]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::MissingProducer { pass, resource }
    );
}

#[test]
fn rejects_multiple_writers_of_an_imported_version() {
    let first = PassId("scene");
    let second = PassId("hud");
    let resource = ResourceId("surface");
    let mut graph = RenderGraph::<()>::new();
    graph.import(resource);
    graph.add_pass(first, &[], &[resource], &[]);
    graph.add_pass(second, &[], &[resource], &[first]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::MultipleProducers {
            resource,
            first,
            second,
        }
    );
}

#[test]
fn rejects_duplicate_declarations() {
    let pass = PassId("pass");
    let resource = ResourceId("resource");
    let mut graph = RenderGraph::<()>::new();
    graph.add_pass(pass, &[], &[], &[]);
    graph.add_pass(pass, &[], &[], &[]);
    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::DuplicatePass(pass)
    );

    let mut graph = RenderGraph::new();
    graph.import(resource);
    graph.transient(resource, ());
    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::DuplicateResource(resource)
    );
}

#[test]
fn reports_the_dependency_cycle_without_downstream_passes() {
    let scene = PassId("scene");
    let post = PassId("post");
    let downstream = PassId("downstream");
    let color = ResourceId("color");
    let mut graph = RenderGraph::new();
    graph.transient(color, ());
    graph.add_pass(downstream, &[], &[], &[post]);
    graph.add_pass(scene, &[], &[color], &[post]);
    graph.add_pass(post, &[color], &[], &[]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::Cycle {
            passes: vec![post, scene, post],
        }
    );
}
