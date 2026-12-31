//! Signed queries operate on the single committed graph across resident seams.
use super::{
    GlobalGridCell, GridPathOptions, PartitionedGridNav2d, PartitionedGridPath2d, queries,
};
use crate::grid2d::search::{self, Search, filter};
use glam::Vec2;
use hodox_grid::{self as h, ChunkedGrid, GridError, GridScratch};

impl PartitionedGridNav2d {
    fn search_grid(&self, options: GridPathOptions) -> &ChunkedGrid {
        search::search_grid(&self.unified, &self.cardinal, options)
    }
    pub fn find_path_astar_with_rule(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        rule: &dyn h::GridRule,
    ) -> Option<PartitionedGridPath2d> {
        Search::Rule(rule).path(self.search_grid(options), start, goal, options)
    }
    pub fn find_path_astar_with_rule_into(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        rule: &dyn h::GridRule,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<h::PathStats>, GridError> {
        Search::Rule(rule).path_into(
            self.search_grid(options),
            start,
            goal,
            options,
            scratch,
            out,
        )
    }
    pub fn find_path_astar(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        Search::Astar.path(self.search_grid(options), start, goal, options)
    }
    pub fn find_path_jps(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        Search::Jps.path(self.search_grid(options), start, goal, options)
    }
    /// Reuse caller-owned storage, returning ScratchTooSmall without resizing it.
    pub fn find_path_astar_into(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<h::PathStats>, GridError> {
        Search::Astar.path_into(
            self.search_grid(options),
            start,
            goal,
            options,
            scratch,
            out,
        )
    }
    /// Reuse caller-owned storage, returning ScratchTooSmall without resizing it.
    pub fn find_path_jps_into(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<h::PathStats>, GridError> {
        Search::Jps.path_into(
            self.search_grid(options),
            start,
            goal,
            options,
            scratch,
            out,
        )
    }
    pub fn find_world_path(
        &self,
        start_world: Vec2,
        goal_world: Vec2,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        self.find_path_astar(
            self.world_to_global_cell(start_world)?,
            self.world_to_global_cell(goal_world)?,
            options,
        )
    }
    pub fn build_flow_field(&self, goals: &[GlobalGridCell], area_mask: u32) -> h::GridFlowField {
        let mut scratch = GridScratch::with_capacity(
            self.chunks.len() * (self.chunk_width * self.chunk_height) as usize,
        );
        self.build_flow_field_with_rule(goals, &h::AreaMaskRule(filter(area_mask)), &mut scratch)
            .expect("one node per resident cell")
    }
    pub fn build_flow_field_with_rule(
        &self,
        goals: &[GlobalGridCell],
        rule: &dyn h::GridRule,
        scratch: &mut GridScratch,
    ) -> Result<h::GridFlowField, GridError> {
        h::compute_flow_field(
            &self.unified,
            goals,
            None,
            u64::MAX,
            rule,
            Default::default(),
            scratch,
        )
    }
    pub fn build_flow_field_with_rule_into(
        &self,
        goals: &[GlobalGridCell],
        rule: &dyn h::GridRule,
        scratch: &mut GridScratch,
        out: &mut h::GridFlowField,
    ) -> Result<(), GridError> {
        h::compute_flow_field_into(
            &self.unified,
            goals,
            None,
            u64::MAX,
            rule,
            Default::default(),
            scratch,
            out,
        )
    }
    pub fn sample_blended_world_direction(
        &self,
        field: &h::GridFlowField,
        world: Vec2,
        area_mask: u32,
    ) -> Vec2 {
        let d = h::sample_flow_direction(
            field,
            &self.unified,
            self.projection,
            h::verim::DVec2::new(world.x.into(), world.y.into()),
            area_mask,
        );
        Vec2::new(d.x, d.y)
    }
    pub fn compute_reachable(
        &self,
        origin: GlobalGridCell,
        max_cost: u64,
        area_mask: u32,
        scratch: &mut GridScratch,
    ) -> Result<h::ReachableRange, GridError> {
        self.compute_reachable_with_rule(
            origin,
            max_cost,
            &h::AreaMaskRule(filter(area_mask)),
            scratch,
        )
    }
    pub fn compute_reachable_with_rule(
        &self,
        origin: GlobalGridCell,
        max_cost: u64,
        rule: &dyn h::GridRule,
        scratch: &mut GridScratch,
    ) -> Result<h::ReachableRange, GridError> {
        h::compute_reachable(
            &self.unified,
            origin,
            max_cost,
            rule,
            Default::default(),
            scratch,
        )
    }
    pub fn compute_reachable_with_rule_into(
        &self,
        origin: GlobalGridCell,
        max_cost: u64,
        rule: &dyn h::GridRule,
        scratch: &mut GridScratch,
        out: &mut h::ReachableRange,
    ) -> Result<(), GridError> {
        h::compute_reachable_into(
            &self.unified,
            origin,
            max_cost,
            rule,
            Default::default(),
            scratch,
            out,
        )
    }
    fn resident(&self, cell: GlobalGridCell) -> bool {
        self.split_global_cell(cell)
            .is_some_and(|(coord, _)| self.chunks.contains_key(&coord))
    }
    pub fn has_line_of_sight(&self, from: GlobalGridCell, to: GlobalGridCell) -> bool {
        self.resident(from) && self.resident(to) && queries::sight(&self.unified, from, to)
    }
    /// Trace through the first opaque cell, including missing intermediate pages.
    pub fn raycast_into(
        &self,
        from: GlobalGridCell,
        to: GlobalGridCell,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<GlobalGridCell>, GridError> {
        if !self.resident(from) || !self.resident(to) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        queries::raycast(&self.unified, from, to, out)
    }
    pub fn compute_fov_into(
        &self,
        origin: GlobalGridCell,
        max_range: u32,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<(), GridError> {
        queries::buffered(out, |scratch, out| {
            self.compute_fov_with_scratch_into(origin, max_range, scratch, out)
        })
    }
    pub fn compute_fov_with_scratch_into(
        &self,
        origin: GlobalGridCell,
        max_range: u32,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<(), GridError> {
        self.compute_fov_with_options_into(origin, max_range, Default::default(), scratch, out)
    }
    pub fn compute_fov_with_options_into(
        &self,
        origin: GlobalGridCell,
        max_range: u32,
        options: h::FovOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<(), GridError> {
        if !self.resident(origin) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        h::compute_fov_into(&self.unified, origin, max_range, options, scratch, out)?;
        out.retain(|&c| self.resident(c));
        Ok(())
    }
    /// Choose the clearance convention of the supplied terrain explicitly.
    /// Whole chunks own walls on their walkable side, so adjacent chunk queries
    /// can be concatenated. Partial queries include either side of a shared edge.
    /// Mixed or manually edited chunks do not imply a common erosion distance.
    pub fn extract_wall_segments_into(
        &self,
        min: GlobalGridCell,
        max: GlobalGridCell,
        clearance: h::GridWallClearance,
        out: &mut Vec<h::GridWallSegment>,
    ) -> Result<(), GridError> {
        queries::buffered(out, |scratch, out| {
            self.extract_wall_segments_with_scratch_into(min, max, clearance, scratch, out)
        })
    }
    pub fn extract_wall_segments_with_scratch_into(
        &self,
        min: GlobalGridCell,
        max: GlobalGridCell,
        clearance: h::GridWallClearance,
        scratch: &mut GridScratch,
        out: &mut Vec<h::GridWallSegment>,
    ) -> Result<(), GridError> {
        let aligned = |a: i32, b: i32, side: u32| {
            a.rem_euclid(side as i32) == 0 && b.rem_euclid(side as i32) == side as i32 - 1
        };
        let whole_chunks =
            aligned(min.x, max.x, self.chunk_width) && aligned(min.y, max.y, self.chunk_height);
        queries::walls(
            &self.unified,
            self.projection(),
            (min, max),
            whole_chunks,
            clearance,
            scratch,
            out,
        )
    }
}
