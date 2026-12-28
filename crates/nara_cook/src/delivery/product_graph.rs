use nara_asset::AssetProductRef;
use std::collections::BTreeMap;

/// Iterative 3-color DFS over the edges selected by the admission policy.
/// References outside this graph are leaves. Checkpoints can cancel between edges.
/// Returns the first deterministic cycle path (`A -> ... -> A`) if any cycle exists.
pub(crate) fn find_product_cycle<E>(
    graph: &BTreeMap<AssetProductRef, Vec<AssetProductRef>>,
    mut checkpoint: impl FnMut() -> Result<(), E>,
) -> Result<Option<Vec<AssetProductRef>>, E> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Visit {
        Visiting(usize),
        Visited,
    }
    let mut state: BTreeMap<AssetProductRef, Visit> = BTreeMap::new();
    let mut stack = Vec::new();
    for &start in graph.keys() {
        checkpoint()?;
        if state.contains_key(&start) {
            continue;
        }
        state.insert(start, Visit::Visiting(0));
        stack.push((start, 0usize));
        while let Some((node, next_index)) = stack.last_mut() {
            checkpoint()?;
            let neighbors = graph.get(node).map(Vec::as_slice).unwrap_or(&[]);
            if *next_index < neighbors.len() {
                let target = neighbors[*next_index];
                *next_index += 1;
                match state.get(&target) {
                    Some(Visit::Visited) => {}
                    Some(&Visit::Visiting(start_pos)) => {
                        let mut cycle: Vec<_> =
                            stack[start_pos..].iter().map(|&(node, _)| node).collect();
                        cycle.push(target);
                        return Ok(Some(cycle));
                    }
                    None => {
                        if graph.contains_key(&target) {
                            state.insert(target, Visit::Visiting(stack.len()));
                            stack.push((target, 0));
                        }
                    }
                }
            } else {
                let (finished, _) = stack.pop().expect("non-empty DFS stack");
                state.insert(finished, Visit::Visited);
            }
        }
    }
    Ok(None)
}

#[test]
fn deep_graph_reports_only_the_cycle_and_honors_cancellation() {
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let mut nodes: Vec<_> = (0..16_384)
        .map(|i| AssetProductRef::named(id, &format!("node{i}")).unwrap())
        .collect();
    nodes.sort_unstable();
    let mut graph: BTreeMap<_, _> = nodes
        .windows(2)
        .map(|pair| (pair[0], vec![pair[1]]))
        .collect();
    let end = nodes.len() - 1;
    graph.insert(nodes[end], vec![nodes[end - 1]]);
    let mut remaining = 100usize;
    assert_eq!(
        find_product_cycle(&graph, || {
            remaining = remaining.checked_sub(1).ok_or("cancelled")?;
            Ok(())
        }),
        Err("cancelled")
    );
    assert_eq!(
        find_product_cycle(&graph, || Ok::<_, ()>(()))
            .unwrap()
            .unwrap(),
        [nodes[end - 1], nodes[end], nodes[end - 1]]
    );
}
