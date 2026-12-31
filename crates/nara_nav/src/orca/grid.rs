//! A frozen wall and passive scene shared by every solve in a grid crowd.
use crate::{FlowField2d, GridNav2d};
use hodox_avoid::{
    AvoidAgentInput, AvoidError, AvoidNeighbor, AvoidOutcome, AvoidScratch, PassiveObstacle,
    PreparedAvoidScene, WallClearanceConvention, WallSegment, verim::Vec2,
};
use hodox_grid::{GridWallClearance, GridWallSegment, verim::DVec2};

/// Rebase before narrowing to the solver frame. A physical wall consumes one
/// radius, whereas a pre-eroded wall already describes allowed center positions.
pub fn grid_wall_to_avoid(wall: GridWallSegment, origin: DVec2) -> Result<WallSegment, AvoidError> {
    let clearance = match wall.clearance {
        GridWallClearance::SolidBoundary => WallClearanceConvention::SolidBoundary,
        GridWallClearance::ErodedAgentCenter => WallClearanceConvention::ErodedAgentCenter,
    };
    Ok(WallSegment::new(
        wall.try_rebase_f32(origin)
            .ok_or(AvoidError::InvalidInput)?,
        clearance,
    ))
}

/// Reusable ORCA work buffers for a crowd in the grid's world frame. Rebuild
/// the scene when walls or passive bodies move. Each step uses one frozen peer
/// snapshot and does not allocate within the prepared agent capacity.
#[derive(Default)]
pub struct GridCrowd2d {
    scene: PreparedAvoidScene,
    walls: Vec<WallSegment>,
    peers: Vec<AvoidNeighbor>,
    outcomes: Vec<AvoidOutcome>,
    preferred: Vec<Vec2>,
    scratch: AvoidScratch,
}

impl GridCrowd2d {
    pub fn prepare(
        &mut self,
        walls: &[GridWallSegment],
        passive: &[PassiveObstacle],
        max_agents: usize,
    ) -> Result<(), AvoidError> {
        self.walls.clear();
        for &wall in walls {
            self.walls.push(grid_wall_to_avoid(wall, DVec2::ZERO)?);
        }
        self.scene.rebuild(passive, &self.walls)?;
        self.scene
            .reserve_scratch(&mut self.scratch, max_agents.saturating_sub(1));
        self.peers.clear();
        self.peers.reserve(max_agents);
        self.outcomes.clear();
        self.outcomes.reserve(max_agents);
        self.preferred.clear();
        self.preferred.reserve(max_agents);
        Ok(())
    }

    /// Update positions and velocities simultaneously. Flow replaces preferred
    /// velocity and priority. Closer agents yield less. Infeasible agents stay
    /// put instead of applying an unverified fallback. Errors leave inputs intact.
    pub fn step(
        &mut self,
        grid: &GridNav2d,
        flow: &FlowField2d,
        agents: &mut [AvoidAgentInput],
        dt: f32,
    ) -> Result<&[AvoidOutcome], AvoidError> {
        if !dt.is_finite() || dt <= 0. {
            return Err(AvoidError::InvalidInput);
        }
        let count = agents.len();
        if count > self.peers.capacity()
            || count > self.outcomes.capacity()
            || count > self.preferred.capacity()
        {
            return Err(AvoidError::ScratchTooSmall);
        }
        self.peers.clear();
        self.outcomes.clear();
        self.preferred.clear();
        for input in agents.iter() {
            let p = input.agent.position;
            let cost = grid
                .world_to_cell(glam::Vec2::new(p.x, p.y))
                .and_then(|c| flow.integration_cost(c));
            let priority = cost.map_or(0, |c| (2550 / (10 + u64::from(c))) as u8);
            self.peers.push(input.agent.priority(priority));
        }
        for (i, &input) in agents.iter().enumerate() {
            let p = input.agent.position;
            let d = flow.sample_blended_world_direction(grid, glam::Vec2::new(p.x, p.y));
            let request = input
                .priority(self.peers[i].priority)
                .preferred_velocity(Vec2::new(d.x, d.y) * input.speed_limit);
            self.peers.swap(i, count - 1);
            let outcome = self.scene.solve_orca_agent(
                &request,
                &self.peers[..count - 1],
                dt,
                &mut self.scratch,
            )?;
            self.peers.swap(i, count - 1);
            self.preferred.push(request.preferred_velocity);
            self.outcomes.push(outcome);
        }
        for (i, input) in agents.iter_mut().enumerate() {
            let peer = self.peers[i];
            let result = &self.outcomes[i];
            input.preferred_velocity = self.preferred[i];
            input.agent.priority = peer.priority;
            input.agent.velocity = match *result {
                AvoidOutcome::Feasible(v) => v,
                AvoidOutcome::Infeasible { .. } => Vec2::ZERO,
            };
            input.agent.position += input.agent.velocity * dt;
        }
        Ok(&self.outcomes)
    }
}
