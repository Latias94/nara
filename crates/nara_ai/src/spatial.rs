use crate::*;
use krisix::prelude::*;
use krisix_spatial::prelude::*;

use std::{collections::BTreeMap, num::NonZeroU16};
pub(crate) type Portals = BTreeMap<(CellKey, CellKey), NonZeroU16>;
#[derive(Default, Clone)]
pub(crate) struct Navigation {
    pub portals: Portals,
    pub source: u8,
    pub next: u64,
}
pub struct SpatialAiWorld {
    pub(crate) navigation: Navigation,
    pub grid: ChunkedGridField<'static>,
    pub flow: FlowField<'static>,
    pub graph: TacticalGraphField<'static>,
    pub eqs: EqsPool<'static>,
    pub grid_budget: u32,
    pub flow_budget: u32,
    pub edge_budget: u32,
    pub query_budget: u32,
    wakes: Vec<ExtensionMandatoryItem>,
}
impl SpatialAiWorld {
    pub fn new(
        grid: ChunkedGridField<'static>,
        flow: FlowField<'static>,
        graph: TacticalGraphField<'static>,
        eqs: EqsPool<'static>,
    ) -> Self {
        let wakes = vec![
            ExtensionMandatoryItem {
                agent: AgentId(0),
                tag: 0
            };
            eqs.capacity()
        ];
        Self {
            navigation: Navigation {
                portals: flow.portals().map(|p| ((p.from, p.to), p.cost)).collect(),
                ..Default::default()
            },
            grid,
            flow,
            graph,
            eqs,
            wakes,
            grid_budget: u32::MAX,
            flow_budget: 4096,
            edge_budget: u32::MAX,
            query_budget: 1024,
        }
    }
    /// Sequence to consume next from the selected navigation publication ring.
    pub fn nav_pub_next_seq(&self) -> u64 {
        self.navigation.next
    }
    pub fn portals(&self) -> &BTreeMap<(CellKey, CellKey), NonZeroU16> {
        &self.navigation.portals
    }
    pub fn publish_front(&mut self, tick: Tick) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        let g = self.grid.prepare_commit(tick)?;
        let f = self.flow.prepare_commit(tick)?;
        let graph = self.graph.prepare_commit(tick)?;
        self.grid.publish_commit(g);
        self.flow.publish_commit(f);
        self.graph.publish_commit(graph);
        Ok(())
    }
    pub fn set_cost(&mut self, cell: CellKey, cost: u8) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        let current = self
            .flow
            .traversal_cost(cell)
            .ok_or(SpatialError::InvalidField)?;
        if cost != current && self.flow.topology_revision().0 == u64::MAX {
            return Err(SpatialError::RevisionOverflow.into());
        }
        // Grid preflights bounds, revision and all shared layers before its first
        // write. Flow terrain is inline and needs only the two checks above.
        self.grid.set_wall(cell, cost == 0)?;
        self.flow.set_traversal_cost(cell, cost)?;
        Ok(())
    }
    /// A stale search front cannot authorize even the first step through a live wall.
    pub fn sample_flow(&self, cell: CellKey) -> Option<FlowSample> {
        let sample = self.flow.sample_flow(cell)?;
        let open = |c| self.flow.is_open(c) && self.grid.is_open(c);
        if sample.topology_revision != self.flow.topology_revision() || !open(cell) {
            return None;
        }
        match sample.next {
            FlowNext::Portal(to) if !open(to) => return None,
            FlowNext::Step(dir) => {
                let (floor, y, x) = self.flow.cell_to_local(cell)?;
                let (dx, dy) = dir.delta();
                let neighbor = |dx: i32, dy: i32| {
                    self.flow.local_to_cell(
                        floor,
                        y.checked_add_signed(dy as isize)?,
                        x.checked_add_signed(dx as isize)?,
                    )
                };
                if !open(neighbor(dx, dy)?)
                    || dx != 0 && dy != 0 && (!open(neighbor(dx, 0)?) || !open(neighbor(0, dy)?))
                {
                    return None;
                }
            }
            _ => {}
        }
        Some(sample)
    }
    pub(crate) fn advance(
        &mut self,
        tick: Tick,
        view: &AiReadView,
        k: &mut Kernel<'_, '_>,
    ) -> Result<(), AiError> {
        self.publish_front(tick)?;
        let (_, n) = self.eqs.step_queries(
            tick,
            self.query_budget,
            &self.graph,
            |ctx, target| view.eqs_scores.get(&(ctx.agent, target)).copied(),
            &mut self.wakes,
        )?;
        self.wakes[..n].sort_unstable_by_key(|w| (w.agent, w.tag));
        for &w in &self.wakes[..n] {
            k.push_extension_mandatory(w)?;
        }
        Ok(())
    }
    pub fn stage(&mut self, tick: Tick) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        self.grid
            .step_slice(tick, self.grid_budget, SimdMode::Auto)?;
        self.flow.step_slice(tick, self.flow_budget)?;
        self.graph.step_slice(tick, self.edge_budget)?;
        Ok(())
    }
    pub(crate) fn observe(&self, id: AgentId, v: &AiReadView) -> Option<AiSpatialEntry> {
        let &cell = v.cells.get(&id)?;
        let field = self.grid.sample(0, cell)?;
        let flow = match self.sample_flow(cell).map(|s| s.next) {
            Some(FlowNext::Step(dir)) => {
                let (x, y) = dir.delta();
                [x as f32, y as f32]
            }
            Some(FlowNext::Portal(to)) => {
                let (_, y, x) = self.flow.cell_to_local(cell)?;
                let (_, v, u) = self.flow.cell_to_local(to)?;
                let (dx, dy) = ((u as i64 - x as i64) as f32, (v as i64 - y as i64) as f32);
                let distance = (dx * dx + dy * dy).sqrt();
                if distance > 0. {
                    [dx / distance, dy / distance]
                } else {
                    [0., if to.floor > cell.floor { 1. } else { -1. }]
                }
            }
            _ => [0.; 2],
        };
        let eqs_candidates = v
            .queries
            .get(&id)
            .and_then(|&q| {
                self.eqs
                    .ready_results_for_stamp(q, self.graph.source_stamp())
            })
            .map_or(0, |r| r.len() as u32);
        Some(AiSpatialEntry {
            field_revision: field.revision.0,
            influence: field.value.get(),
            flow,
            eqs_candidates,
        })
    }
}
impl AiRuntime {
    pub fn attach_spatial(&mut self, world: SpatialAiWorld) -> Result<(), AiError> {
        if self.spatial.is_some() {
            return Err(AiError::InvalidConfiguration);
        }
        self.spatial = Some(world);
        self.published = None;
        Ok(())
    }
    pub fn spatial(&self) -> Option<&SpatialAiWorld> {
        self.spatial.as_ref()
    }
    /// Publish F+1 before allowing host edits.
    pub fn edit_spatial(&mut self, tick: Tick) -> Result<SpatialEdit<'_>, AiError> {
        self.published = None;
        self.drain_retired()?;
        let s = self.spatial.as_mut().ok_or(AiError::InvalidConfiguration)?;
        s.publish_front(tick)?;
        Ok(SpatialEdit(s))
    }
}

/// Host edits cannot swap the upstream pools referenced by outstanding leases.
pub struct SpatialEdit<'a>(&'a mut SpatialAiWorld);
impl std::ops::Deref for SpatialEdit<'_> {
    type Target = SpatialAiWorld;
    fn deref(&self) -> &Self::Target {
        self.0
    }
}
impl SpatialEdit<'_> {
    #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
    pub(crate) fn consumed(&mut self, source: u8, next: u64) {
        self.0.navigation.source = source;
        self.0.navigation.next = next;
    }
    pub fn upsert_portal(
        &mut self,
        from: CellKey,
        to: CellKey,
        cost: NonZeroU16,
    ) -> Result<(), AiError> {
        let mut next = self.navigation.portals.clone();
        next.insert((from, to), cost);
        self.replace_portals(next)
    }
    pub fn remove_portal(&mut self, from: CellKey, to: CellKey) -> Result<(), AiError> {
        let mut next = self.navigation.portals.clone();
        next.remove(&(from, to));
        self.replace_portals(next)
    }
    /// Replace all directed links in key order. Preflight every failure condition
    /// before clearing the live field, including revision exhaustion.
    pub fn replace_portals(
        &mut self,
        portals: BTreeMap<(CellKey, CellKey), NonZeroU16>,
    ) -> Result<(), AiError> {
        if portals == self.navigation.portals {
            return Ok(());
        }
        let flow = &mut self.0.flow;
        if portals.len() > usize::from(flow.config().max_portals) {
            return Err(SpatialError::CapacityExceeded.into());
        }
        if portals.keys().any(|&(a, b)| {
            a == b || flow.cell_to_local(a).is_none() || flow.cell_to_local(b).is_none()
        }) {
            return Err(SpatialError::InvalidField.into());
        }
        let edits = portals.len() as u64 + u64::from(flow.portals().len() != 0);
        flow.topology_revision()
            .0
            .checked_add(edits)
            .ok_or(SpatialError::RevisionOverflow)?;
        flow.clear_portals()?;
        for (&(from, to), &cost) in &portals {
            flow.add_portal(FlowPortal { from, to, cost })?;
        }
        self.0.navigation.portals = portals;
        Ok(())
    }
    pub fn set_cost(&mut self, cell: CellKey, cost: u8) -> Result<(), AiError> {
        self.0.set_cost(cell, cost)
    }
    pub fn set_goal(&mut self, cell: CellKey) -> Result<(), AiError> {
        Ok(self.0.flow.set_goal(cell)?)
    }
    pub fn submit_query(&mut self, request: EqsRequest, tick: Tick) -> Result<EqsQueryId, AiError> {
        Ok(self
            .0
            .eqs
            .submit(request, self.0.graph.source_stamp(), tick)?)
    }
    pub fn set_budgets(&mut self, grid: u32, flow: u32, edge: u32, query: u32) {
        self.0.grid_budget = grid;
        self.0.flow_budget = flow;
        self.0.edge_budget = edge;
        self.0.query_budget = query;
    }
}
