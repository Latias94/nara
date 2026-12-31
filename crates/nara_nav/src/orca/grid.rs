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

struct Motion {
    cost: Option<u64>,
    speed: f64,
    preferred: Vec2,
    priority: u8,
}

/// Reusable ORCA buffers. All agents in a step see the same frozen peer state.
#[derive(Default)]
pub struct GridCrowd2d {
    origin: DVec2,
    scene: PreparedAvoidScene,
    walls: Vec<WallSegment>,
    peers: Vec<AvoidNeighbor>,
    outcomes: Vec<AvoidOutcome>,
    motion: Vec<Motion>,
    indices: Vec<usize>,
    scratch: AvoidScratch,
    max_agents: usize,
}

impl GridCrowd2d {
    /// Walls are in world coordinates. Supply passive bodies and agents relative
    /// to origin. Rebuild when the frame, walls or passive bodies change.
    pub fn prepare(
        &mut self,
        walls: &[GridWallSegment],
        origin: DVec2,
        passive: &[PassiveObstacle],
        max_agents: usize,
    ) -> Result<(), AvoidError> {
        if !origin.is_finite() {
            return Err(AvoidError::InvalidInput);
        }
        self.walls.clear();
        for &wall in walls {
            self.walls.push(grid_wall_to_avoid(wall, origin)?);
        }
        self.scene.rebuild(passive, &self.walls)?;
        self.origin = origin;
        self.max_agents = max_agents;
        self.scene
            .reserve_scratch(&mut self.scratch, max_agents.saturating_sub(1));
        self.peers.clear();
        self.peers.reserve(max_agents);
        self.outcomes.clear();
        self.outcomes.reserve(max_agents);
        self.motion.clear();
        self.motion.reserve(max_agents);
        self.indices.clear();
        self.indices.reserve(max_agents);
        Ok(())
    }

    /// Integrate a simultaneous step without allocating. Goal occupants yield to
    /// approaching agents. Infeasible solves apply the speed-limited recovery
    /// velocity. Invalid inputs (including different layouts) leave agents intact.
    pub fn step(
        &mut self,
        grid: &GridNav2d,
        flow: &FlowField2d,
        agents: &mut [AvoidAgentInput],
        dt: f32,
    ) -> Result<&[AvoidOutcome], AvoidError> {
        if !dt.is_finite() || dt <= 0. || !flow.matches_grid(grid) {
            return Err(AvoidError::InvalidInput);
        }
        if agents.len() > self.max_agents {
            return Err(AvoidError::ScratchTooSmall);
        }
        self.outcomes.clear();
        self.motion.clear();
        self.indices.clear();
        self.indices.extend(0..agents.len());
        // Validate identity globally, including peers excluded by the broad phase.
        self.indices.sort_unstable_by_key(|&i| agents[i].agent.id);
        if self
            .indices
            .windows(2)
            .any(|w| agents[w[0]].agent.id == agents[w[1]].agent.id)
        {
            return Err(AvoidError::InvalidInput);
        }
        let mut min_cost = u64::MAX;
        let mut max_speed = 0_f64;
        let mut max_radius = 0_f64;
        for input in agents.iter() {
            let a = input.agent;
            let world = self.origin + DVec2::from(a.position);
            let cost = grid
                .projection()
                .world_to_cell(world)
                .and_then(|c| flow.as_hodox_flow_field().integration_cost(c));
            let active = cost.filter(|&c| c > 0 && input.speed_limit > 0.);
            let preferred = if let Some(c) = active {
                min_cost = min_cost.min(c);
                flow.sample_blended(grid, world) * input.speed_limit
            } else {
                Vec2::ZERO
            };
            let speed = f64::from(a.max_speed).max(DVec2::from(a.velocity).length());
            max_speed = max_speed.max(speed);
            max_radius = max_radius.max(a.radius.into());
            self.motion.push(Motion {
                cost: active,
                speed,
                preferred,
                priority: 0,
            });
        }
        for motion in &mut self.motion {
            if let Some(cost) = motion.cost {
                motion.priority = 255 - ((cost - min_cost) / 10).min(254) as u8;
            }
        }
        // Sort once along X, then test disc reach before Hodox sorts each
        // neighborhood. The owner's horizon also bounds reciprocal horizons.
        let x = |i: usize| f64::from(agents[i].agent.position.x);
        self.indices
            .sort_unstable_by(|&i, &j| x(i).total_cmp(&x(j)));
        for (i, &input) in agents.iter().enumerate() {
            let a = input.agent;
            let motion = &self.motion[i];
            let request = input
                .priority(motion.priority)
                .preferred_velocity(motion.preferred);
            let horizon = f64::from(a.horizon);
            let reach = f64::from(a.radius) + horizon * motion.speed;
            let window = reach + (max_radius + horizon * max_speed);
            let start = self.indices.partition_point(|&j| x(j) - x(i) < -window);
            self.peers.clear();
            for &j in &self.indices[start..] {
                if x(j) - x(i) > window {
                    break;
                }
                if i == j {
                    continue;
                }
                let b = agents[j].agent;
                let limit = reach + (f64::from(b.radius) + horizon * self.motion[j].speed);
                if (DVec2::from(a.position) - DVec2::from(b.position)).length_squared()
                    <= limit * limit
                {
                    self.peers.push(b.priority(self.motion[j].priority));
                }
            }
            self.outcomes.push(self.scene.solve_orca_agent(
                &request,
                &self.peers,
                dt,
                &mut self.scratch,
            )?);
        }
        for (i, input) in agents.iter_mut().enumerate() {
            input.preferred_velocity = self.motion[i].preferred;
            input.agent.priority = self.motion[i].priority;
            input.agent.velocity = match self.outcomes[i] {
                AvoidOutcome::Feasible(v) => v,
                AvoidOutcome::Infeasible { fallback, .. } => {
                    let speed = DVec2::from(fallback).length();
                    if speed > f64::from(input.speed_limit) {
                        fallback * (f64::from(input.speed_limit) / speed) as f32
                    } else {
                        fallback
                    }
                }
            };
            input.agent.position += input.agent.velocity * dt;
        }
        Ok(&self.outcomes)
    }
}
