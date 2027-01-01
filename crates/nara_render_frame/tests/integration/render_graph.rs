use nara_render_frame::graph::*;

fn pass_order<D, N>(compiled: &CompiledRenderGraph<D, N>) -> Vec<PassId> {
    compiled.passes().iter().map(|pass| pass.id).collect()
}

#[test]
fn schedules_forward_references_and_preserves_ready_pass_order() {
    let (setup, scene, post, present, independent) = (
        PassId("setup"),
        PassId("scene"),
        PassId("post"),
        PassId("present"),
        PassId("independent"),
    );
    let mut graph = RenderGraph::<()>::new();
    let color = graph.transient("color", ());
    let output = graph.import("output");
    graph.add_pass(present, (), &[output], &[], &[]);
    graph.add_pass(post, (), &[color], &[output], &[]);
    let setup_index = graph.add_pass(setup, (), &[], &[], &[]);
    graph.add_pass(scene, (), &[], &[color], &[setup_index]);
    graph.add_pass(independent, (), &[], &[], &[]);

    let compiled = graph.compile().unwrap();
    assert_eq!(
        pass_order(&compiled),
        [setup, scene, post, present, independent]
    );
    assert_eq!(compiled.slot(color), Some(0));
    assert_eq!(compiled.slot(output), None);
}

#[test]
fn schedules_a_previous_version_reader_before_the_in_place_overlay() {
    let draw_offscreen = PassId("draw_offscreen");
    let draw_surface = PassId("draw_surface");
    let capture_scene = PassId("capture_scene");
    let draw_hud = PassId("draw_hud");
    let mut graph = RenderGraph::<&str>::new();
    let offscreen = graph.import("offscreen");
    let surface_scene = graph.transient("surface", "hdr");
    let surface_hud = graph.next_version(surface_scene);
    let atlas = graph.import("atlas");
    graph.add_pass(draw_hud, (), &[surface_scene], &[surface_hud], &[]);
    graph.add_pass(draw_surface, (), &[offscreen], &[surface_scene], &[]);
    graph.add_pass(draw_offscreen, (), &[atlas], &[offscreen], &[]);
    graph.add_pass(capture_scene, (), &[surface_scene], &[], &[]);

    let compiled = graph.compile().unwrap();
    assert_eq!(
        pass_order(&compiled),
        [draw_offscreen, draw_surface, capture_scene, draw_hud]
    );
    assert_eq!(compiled.slot_descriptors(), &["hdr"]);
    assert!(graph.same_root(surface_scene, surface_hud));
    assert!(!graph.same_root(surface_scene, offscreen));
    assert_eq!(compiled.slot(surface_scene), Some(0));
    assert_eq!(compiled.slot(surface_hud), Some(0));
}

#[test]
fn shares_slots_by_descriptor_after_last_use() {
    let write_first = PassId("write_first");
    let write_overlapping = PassId("write_overlapping");
    let last_read = PassId("last_read");
    let write_later = PassId("write_later");
    let mut graph = RenderGraph::<&str>::new();
    let reused = graph.transient("reused", "rgba8");
    let first = graph.transient("first", "rgba8");
    let overlapping = graph.transient("overlapping", "rgba8");
    let last_pass_output = graph.transient("last_pass_output", "rgba8");
    let different = graph.transient("different", "rgba16");
    let unused = graph.transient("unused", "rgba8");
    graph.add_pass(write_overlapping, (), &[first], &[overlapping], &[]);
    let last = graph.add_pass(
        last_read,
        (),
        &[first, overlapping],
        &[last_pass_output],
        &[],
    );
    graph.add_pass(write_later, (), &[], &[reused, different], &[last]);
    graph.add_pass(write_first, (), &[], &[first], &[]);

    let compiled = graph.compile().unwrap();
    assert_eq!(compiled.slot(first), Some(0));
    assert_eq!(compiled.slot(overlapping), Some(1));
    assert_eq!(compiled.slot(last_pass_output), Some(2));
    assert_eq!(compiled.slot(reused), Some(0));
    assert!(!graph.same_root(first, reused));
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
    let mut other = RenderGraph::<()>::new();
    let missing = [other.import("missing")];
    for (reads, writes) in [(&missing[..], &[][..]), (&[][..], &missing[..])] {
        let mut graph = RenderGraph::<()>::new();
        graph.add_pass(pass, (), reads, writes, &[]);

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
    let mut other = RenderGraph::<()>::new();
    other.add_pass(PassId("other0"), (), &[], &[], &[]);
    let after = other.add_pass(PassId("other1"), (), &[], &[], &[]);
    let mut graph = RenderGraph::<()>::new();
    graph.add_pass(pass, (), &[], &[], &[after]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::UndeclaredPass { pass, after }
    );
}

#[test]
fn rejects_a_transient_read_without_a_producer() {
    let pass = PassId("pass");
    let mut graph = RenderGraph::<()>::new();
    let resource = graph.transient("transient", ());
    graph.add_pass(pass, (), &[resource], &[], &[]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::MissingProducer { pass, resource }
    );
}

#[test]
fn rejects_multiple_writers_of_an_imported_version() {
    let first = PassId("scene");
    let second = PassId("hud");
    let mut graph = RenderGraph::<()>::new();
    let resource = graph.import("surface");
    let first_index = graph.add_pass(first, (), &[], &[resource], &[]);
    graph.add_pass(second, (), &[], &[resource], &[first_index]);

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
fn repeated_labels_preserve_distinct_view_instances_and_order() {
    let overlay = PassId("overlay");
    let render = PassId("render");
    let mut graph = RenderGraph::<(), usize>::new();
    let scene = graph.transient("color", ());
    let first_draw = graph.next_version(scene);
    let first_overlay = graph.next_version(first_draw);
    let second_draw = graph.next_version(first_overlay);
    let second_overlay = graph.next_version(second_draw);
    graph.add_pass(render, 2, &[], &[second_draw], &[]);
    graph.add_pass(overlay, 3, &[second_draw], &[second_overlay], &[]);
    graph.add_pass(overlay, 1, &[first_draw], &[first_overlay], &[]);
    graph.add_pass(render, 0, &[], &[first_draw], &[]);
    let compiled = graph.compile().unwrap();
    assert_eq!(pass_order(&compiled), [render, overlay, render, overlay]);
    assert!(compiled.passes().iter().map(|pass| pass.node).eq(0..4));
    assert_eq!(compiled.slot_descriptors(), &[()]);
}

#[test]
fn rejects_branched_versions_that_would_overwrite_the_same_attachment() {
    let mut graph = RenderGraph::<()>::new();
    let root = graph.import("color");
    graph.next_version(root);
    graph.next_version(root);
    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::BranchedVersion(root)
    );
}

#[test]
fn reports_the_dependency_cycle_without_downstream_passes() {
    let scene = PassId("scene");
    let post = PassId("post");
    let downstream = PassId("downstream");
    let mut graph = RenderGraph::<()>::new();
    let color = graph.transient("color", ());
    let post_index = graph.add_pass(post, (), &[color], &[], &[]);
    graph.add_pass(downstream, (), &[], &[], &[post_index]);
    graph.add_pass(scene, (), &[], &[color], &[post_index]);

    assert_eq!(
        graph.compile().unwrap_err(),
        GraphError::Cycle {
            passes: vec![post, scene, post],
        }
    );
}

#[test]
fn live_diamond_retains_transitive_producers_but_not_order_only_branches() {
    let mut graph = RenderGraph::<()>::new();
    let [root, left, right, dead, leaf, merged] =
        ["root", "left", "right", "dead", "leaf", "merged"].map(|label| graph.transient(label, ()));
    let order_only = graph.add_pure_pass(PassId("leaf"), (), &[dead], &[leaf], &[]);
    graph.add_pass(PassId("anchor"), (), &[merged], &[], &[order_only]);
    graph.add_pure_pass(PassId("merge"), (), &[left, right], &[merged], &[]);
    graph.add_pure_pass(PassId("left"), (), &[root], &[left], &[]);
    graph.add_pure_pass(PassId("right"), (), &[root], &[right], &[]);
    graph.add_pure_pass(PassId("dead"), (), &[root], &[dead], &[]);
    graph.add_pure_pass(PassId("root"), (), &[], &[root], &[]);
    let plan = graph.compile().unwrap();
    assert_eq!(
        pass_order(&plan),
        ["root", "left", "right", "merge", "anchor"].map(PassId)
    );
    assert_eq!(plan.culled_passes(), [PassId("dead"), PassId("leaf")]);
    assert_eq!((plan.slot(dead), plan.slot(leaf)), (None, None));
}

#[test]
fn outputs_pin_slots_and_imported_writes_escape() {
    let mut graph = RenderGraph::<()>::new();
    let old = graph.transient("export", ());
    let output = graph.next_version(old);
    let scratch = graph.transient("scratch", ());
    let imported = graph.import("target");
    graph.mark_output(output).unwrap();
    graph.add_pure_pass(PassId("overwritten"), (), &[], &[old], &[]);
    graph.add_pure_pass(PassId("export"), (), &[], &[output], &[]);
    graph.add_pass(PassId("side effect"), (), &[], &[scratch], &[]);
    graph.add_pure_pass(PassId("present"), (), &[], &[imported], &[]);
    let plan = graph.compile().unwrap();
    assert_eq!(
        pass_order(&plan),
        ["export", "side effect", "present"].map(PassId)
    );
    assert_eq!(plan.culled_passes(), [PassId("overwritten")]);
    assert_ne!(plan.slot(output), plan.slot(scratch));
}

#[test]
fn unused_passes_run_by_default_and_pure_graph_can_be_empty() {
    for pure in [false, true] {
        let mut graph = RenderGraph::<()>::new();
        let resource = graph.transient("unused", ());
        let add = if pure {
            RenderGraph::add_pure_pass
        } else {
            RenderGraph::add_pass
        };
        add(&mut graph, PassId("a"), (), &[], &[resource], &[]);
        add(&mut graph, PassId("b"), (), &[resource], &[], &[]);
        let plan = graph.compile().unwrap();
        assert_eq!(plan.culled_passes().len(), if pure { 2 } else { 0 });
        assert_eq!(plan.passes().is_empty(), pure);
        assert_eq!(plan.slot(resource).is_none(), pure);
    }
}

#[test]
fn culled_readers_do_not_extend_liveness() {
    let mut graph = RenderGraph::<()>::new();
    let written = graph.transient("written", ());
    let dead = graph.transient("dead", ());
    graph.add_pass(PassId("anchor"), (), &[], &[written], &[]);
    graph.add_pure_pass(PassId("dead"), (), &[written], &[dead], &[]);
    let plan = graph.compile().unwrap();
    assert!(plan.write_is_discardable(written));
    assert!(!plan.write_is_discardable(dead));
}

#[test]
fn diamond_preserves_direct_edges_and_parallel_branches() {
    let mut graph = RenderGraph::<()>::new();
    let seed = graph.import("seed");
    let b = graph.transient("b", ());
    let c = graph.transient("c", ());
    graph.add_pass(PassId("D"), (), &[c, b], &[], &[]);
    let a = graph.add_pass(PassId("A"), (), &[], &[seed], &[]);
    graph.add_pass(PassId("B"), (), &[seed], &[b], &[a, a]);
    graph.add_pass(PassId("C"), (), &[seed], &[c], &[]);
    let compiled = graph.compile().unwrap();
    assert_eq!(pass_order(&compiled), ["A", "B", "C", "D"].map(PassId));
    assert_eq!(
        compiled.scheduling_layers(),
        &[vec![0], vec![1, 2], vec![3]]
    );
    for (step, expected) in [vec![], vec![0], vec![0], vec![1, 2]].iter().enumerate() {
        assert_eq!(compiled.pass_predecessors(step), expected);
    }
}

#[test]
fn cascade_layers_cross_serial_view_boundaries_without_reordering_passes() {
    let mut graph = RenderGraph::<(), usize>::new();
    for view in 0..3 {
        let setup = graph.add_pass(PassId("setup"), view, &[], &[], &[]);
        let cascades = [0, 1].map(|_| graph.add_pass(PassId("shadow"), view, &[], &[], &[setup]));
        graph.add_pass(PassId("shade"), view, &[], &[], &cascades);
    }
    let compiled = graph.compile().unwrap();
    assert_eq!(
        compiled.scheduling_layers(),
        &[vec![0, 4, 8], vec![1, 2, 5, 6, 9, 10], vec![3, 7, 11]]
    );
    for (step, pass) in compiled.passes().iter().enumerate() {
        assert_eq!(pass.node, step / 4);
    }
}

#[test]
fn culling_drops_dead_edges_and_remaps_surviving_forward_references() {
    let mut graph = RenderGraph::<()>::new();
    let value = graph.transient("live", ());
    let dead = graph.add_pure_pass(PassId("dead"), (), &[], &[], &[]);
    graph.add_pass(PassId("consumer"), (), &[value], &[], &[dead]);
    graph.add_pure_pass(PassId("producer"), (), &[], &[value], &[]);
    let compiled = graph.compile().unwrap();
    assert_eq!(compiled.culled_passes(), &[PassId("dead")]);
    assert!(compiled.pass_predecessors(0).is_empty());
    assert_eq!(compiled.pass_predecessors(1), &[0]);
    assert_eq!(compiled.scheduling_layers(), &[vec![0], vec![1]]);
}

#[test]
fn aliased_slots_wait_for_all_readers_and_delay_dependent_work() {
    let mut graph = RenderGraph::<()>::new();
    let first = graph.transient("first", ());
    let second = graph.transient("second", ());
    graph.add_pass(PassId("write"), (), &[], &[first], &[]);
    graph.add_pass(PassId("read"), (), &[first, first], &[], &[]);
    graph.add_pass(PassId("read"), (), &[first], &[], &[]);
    let reuse = graph.add_pass(PassId("reuse"), (), &[], &[second], &[]);
    graph.add_pass(PassId("finish"), (), &[], &[], &[reuse]);
    let compiled = graph.compile().unwrap();
    assert_eq!(compiled.slot(first), Some(0));
    assert_eq!(compiled.slot(second), Some(0));
    assert!(compiled.pass_predecessors(3).is_empty());
    assert_eq!(
        compiled.scheduling_layers(),
        &[vec![0], vec![1], vec![2], vec![3], vec![4]]
    );
    let exclusive = graph.compile_with_reuse(|_| false).unwrap();
    assert_eq!(
        exclusive.scheduling_layers(),
        &[vec![0, 3], vec![1, 4], vec![2]]
    );
}

#[test]
fn culled_version_writer_preserves_write_and_read_hazards() {
    let mut graph = RenderGraph::<()>::new();
    let v0 = graph.transient("attachment", ());
    let v1 = graph.next_version(v0);
    let v2 = graph.next_version(v1);
    graph.add_pass(PassId("P0"), (), &[], &[v0], &[]);
    graph.add_pass(PassId("P1"), (), &[v0], &[], &[]);
    graph.add_pure_pass(PassId("P2"), (), &[], &[v1], &[]);
    graph.add_pass(PassId("P3"), (), &[], &[v2], &[]);
    let plan = graph.compile().unwrap();
    assert_eq!(plan.culled_passes(), &[PassId("P2")]);
    assert_eq!(pass_order(&plan), ["P0", "P1", "P3"].map(PassId));
    assert_eq!(plan.pass_predecessors(2), &[0, 1]);
}
