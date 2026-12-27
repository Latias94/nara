use crate::*;
use krisix::prelude::*;
use krisix_spatial::prelude::*;

pub struct SpatialAiWorld {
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
            |a, t| view.eqs_scores.get(&(a, t)).copied(),
            &mut self.wakes,
        )?;
        self.wakes[..n].sort_by_key(|w| (w.agent, w.tag));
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
