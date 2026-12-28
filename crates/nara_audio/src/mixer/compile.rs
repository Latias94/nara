use super::graph::*;
use crate::{
    AudioMixSource, BusEffectConfig,
    dsp::finite_range,
    mix_asset::{check_count, insert_name, validate},
};
use AudioGraphError as Error;
use std::collections::{BTreeMap, BTreeSet};
impl AudioMixGraph {
    pub fn compile(source: &AudioMixSource) -> Result<Self, Error> {
        check_count("auxes", source.auxes.len() + source.reverb_sends.len(), 8)?;
        check_count(
            "sends",
            source.sends.len()
                + source
                    .buses
                    .iter()
                    .map(|b| b.send_levels.len())
                    .sum::<usize>(),
            256,
        )?;
        check_count(
            "sidechains",
            source.sidechains.len() + source.buses.iter().filter(|b| b.ducking.is_some()).count(),
            128,
        )?;
        check_count("groups", source.groups.len(), 128)?;
        validate(source)?;
        let mut s = source.clone();
        s.buses.sort_by(|a, b| a.name.cmp(&b.name));
        s.reverb_sends.sort_by(|a, b| a.name.cmp(&b.name));
        s.auxes.sort_by(|a, b| a.name.cmp(&b.name));
        s.groups.sort_by(|a, b| a.name.cmp(&b.name));
        s.sends.sort_by(|a, b| {
            (&a.source, &a.target_aux, a.tap).cmp(&(&b.source, &b.target_aux, b.tap))
        });
        s.sidechains
            .sort_by(|a, b| (&a.detector, &a.target).cmp(&(&b.detector, &b.target)));
        if let Some(music) = &mut s.music {
            music.canonicalize()?;
        }
        let mut dry = BTreeSet::from(["voice", "sfx", "bgm"]);
        for bus in &s.buses {
            dry.insert(&bus.name);
            if bus.voice_limit == Some(0) {
                return Err(Error::InvalidParameter("voice limit"));
            }
        }
        let aux: BTreeSet<_> = s.auxes.iter().map(|a| a.name.as_str()).collect();
        let nodes: BTreeSet<_> = dry.union(&aux).copied().chain(["master"]).collect();
        for send in &s.reverb_sends {
            if nodes.contains(send.name.as_str()) {
                return Err(Error::DuplicateName {
                    kind: "node",
                    name: send.name.clone(),
                });
            }
        }
        let mut group_names = BTreeSet::new();
        let mut assigned = BTreeSet::new();
        for group in &mut s.groups {
            insert_name(&mut group_names, "group", &group.name)?;
            group.buses.sort();
            if group.voice_limit == 0
                || group.buses.is_empty()
                || group
                    .buses
                    .iter()
                    .any(|b| !dry.contains(b.as_str()) || !assigned.insert(b.as_str()))
            {
                return Err(Error::InvalidParameter("group membership or limit"));
            }
        }
        let ids: BTreeMap<_, _> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let mut edges = vec![];
        let mut seen = BTreeSet::new();
        let mut detectors = vec![0; ids.len()];
        let mut add =
            |from: &str, to: &str, kind: GraphEdgeKind, index: usize| -> Result<(), Error> {
                let invalid = || Error::InvalidRoute {
                    from: from.into(),
                    target: to.into(),
                };
                let (&a, &b) = (
                    ids.get(from).ok_or_else(invalid)?,
                    ids.get(to).ok_or_else(invalid)?,
                );
                let ok = match kind {
                    GraphEdgeKind::Dry => to == "master" || dry.contains(to),
                    GraphEdgeKind::Return => to == "master" || aux.contains(to),
                    GraphEdgeKind::Send(_) => dry.contains(from) && aux.contains(to),
                    GraphEdgeKind::Sidechain => {
                        detectors[b] += 1;
                        check_count("sidechains per target", detectors[b], 4)?;
                        from != "master" && to != "master"
                    }
                };
                if !ok || !seen.insert((a, b, kind)) {
                    return Err(invalid());
                }
                edges.push(Edge {
                    from: a,
                    to: b,
                    kind,
                    index,
                });
                Ok(())
            };
        for &name in &dry {
            let parent = s
                .buses
                .iter()
                .find(|b| b.name == name)
                .map_or("master", |b| b.parent.as_str());
            add(name, parent, GraphEdgeKind::Dry, 0)?;
        }
        for a in &s.auxes {
            add(&a.name, &a.output, GraphEdgeKind::Return, 0)?;
        }
        for (i, send) in s.sends.iter().enumerate() {
            finite_range("send gain", send.gain, 0.0..=2.0)?;
            add(
                &send.source,
                &send.target_aux,
                GraphEdgeKind::Send(send.tap),
                i,
            )?;
        }
        for (i, sc) in s.sidechains.iter().enumerate() {
            finite_range("threshold_db", sc.threshold_db, -160.0..=48.0)?;
            finite_range("reduction_db", sc.reduction_db, 0.0..=160.0)?;
            finite_range("attack_ms", sc.attack_ms, 0.0..=60_000.)?;
            finite_range("release_ms", sc.release_ms, 0.0..=60_000.)?;
            add(&sc.detector, &sc.target, GraphEdgeKind::Sidechain, i)?;
        }
        for (i, bus) in s.buses.iter().enumerate() {
            if let Some(d) = &bus.ducking {
                add(
                    &d.trigger,
                    &bus.name,
                    GraphEdgeKind::Sidechain,
                    s.sidechains.len() + i,
                )?;
            }
        }
        let names: Vec<_> = nodes.into_iter().map(str::to_owned).collect();
        edges.sort_by_key(|e| (e.from, e.to, e.kind));
        // Path-gain sends also depend on each ancestor fader's current block.
        let mut schedule = edges.clone();
        for send in edges
            .iter()
            .filter(|e| e.kind == GraphEdgeKind::Send(crate::SendTapPoint::PostPathGain))
        {
            let mut from = send.from;
            for _ in 0..names.len() {
                let Some(parent) = edges
                    .iter()
                    .find(|e| e.from == from && e.kind == GraphEdgeKind::Dry)
                else {
                    break;
                };
                from = parent.to;
                if names[from] == "master" {
                    break;
                }
                schedule.push(Edge {
                    from,
                    ..send.clone()
                });
            }
        }
        let order = sort(&names, &schedule)?;
        let graph = Self {
            source: s,
            names,
            edges,
            order,
        };
        for snapshot in graph.source.snapshots.values() {
            for (name, bus) in &snapshot.buses {
                if !bus.send_levels.is_empty() && graph.source.auxes.iter().any(|a| a.name == *name)
                {
                    return Err(Error::InvalidParameter("aux send override"));
                }
                for (&index, effect) in &bus.effects {
                    if effect.cutoff_hz.is_some()
                        && !matches!(
                            graph.effects(name)[index as usize],
                            BusEffectConfig::Filter { .. }
                        )
                    {
                        return Err(Error::InvalidParameter("snapshot cutoff on non-filter"));
                    }
                }
            }
        }
        Ok(graph)
    }
}
// Keep the actual DFS stack of edges. A residual indegree set also contains downstream nodes.
fn sort(names: &[String], edges: &[Edge]) -> Result<Vec<usize>, Error> {
    let mut order = vec![];
    let mut mark = vec![0; names.len()];
    let mut stack = Vec::<&Edge>::new();
    fn visit<'a>(
        n: usize,
        names: &[String],
        edges: &'a [Edge],
        mark: &mut [u8],
        stack: &mut Vec<&'a Edge>,
        order: &mut Vec<usize>,
    ) -> Result<(), Error> {
        mark[n] = 1;
        for edge in edges.iter().filter(|e| e.from == n) {
            stack.push(edge);
            match mark[edge.to] {
                0 => visit(edge.to, names, edges, mark, stack, order)?,
                1 => {
                    let path = stack
                        .iter()
                        .skip_while(|e| e.from != edge.to)
                        .map(|e| GraphEdgeDescription {
                            source: names[e.from].clone(),
                            target: names[e.to].clone(),
                            kind: e.kind,
                        })
                        .collect();
                    return Err(Error::Cycle { path });
                }
                _ => {}
            }
            stack.pop();
        }
        mark[n] = 2;
        order.push(n);
        Ok(())
    }
    for n in 0..names.len() {
        if mark[n] == 0 {
            visit(n, names, edges, &mut mark, &mut stack, &mut order)?;
        }
    }
    order.reverse();
    let mut depth = vec![0; names.len()];
    for &i in &order {
        for e in edges.iter().filter(|e| e.from == i) {
            depth[e.to] = depth[e.to].max(depth[i] + 1);
            check_count("routing depth", depth[e.to], 16)?;
        }
    }
    Ok(order)
}
